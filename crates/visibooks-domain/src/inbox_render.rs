//! Pure-Rust inbox document rendering: email bodies, Word (`.docx`) files, and
//! images to US Letter PDFs (#103).
//!
//! Every function here is pure — no filesystem I/O, no system binaries
//! (no LibreOffice, no libvips), no clock (`received_at` is an input), and no
//! database access — so email ingest (#100) and extraction/OCR (#105) can call
//! them directly and test them deterministically.
//!
//! Summary of capabilities:
//! - [`email_body_text`] & [`email_body_document`]: extracts normalized plain
//!   text from HTML (stripping `script`/`style`/`noscript`/`svg`, converting
//!   `<br>` to newlines, padding block elements with newlines, unescaping HTML
//!   entities) or plain text, collapses blank lines, caps at 50,000 characters,
//!   hashes the normalized text with SHA-256 (for content-addressed dedupe),
//!   and renders a Letter PDF with a bold title, grey sender/received line, and
//!   multi-page wrapped body text.
//! - [`docx_text`] & [`docx_document`]: reads `word/document.xml` directly from
//!   the `.docx` zip archive with uncompressed-size limits against zip bombs,
//!   scrubs invalid UTF-8 bytes, turns manual line breaks into paragraph breaks,
//!   formats multi-cell table rows as `cell1 | cell2` while keeping paragraphs
//!   in single-cell rows on separate lines, and renders the extracted text with
//!   the email-body PDF renderer (`generated_from = "docx_attachment"`).
//! - [`image_pdf`]: validates supported image formats (JPEG, PNG, WebP, GIF;
//!   refuses HEIC/HEIF with a stable code), guards against decompression bombs,
//!   applies EXIF auto-orientation, flattens alpha onto white, scales the
//!   longest edge down to at most 2,400 px, encodes as JPEG quality 85, and
//!   centers the image on a single US Letter PDF page with an 18 pt margin (no
//!   text layer, so extraction falls through to OCR).

use std::io::{Cursor, Read};

use chrono::{DateTime, SecondsFormat, Utc};
use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use image::metadata::Orientation;
use image::{DynamicImage, ExtendedColorType, ImageDecoder, ImageFormat, ImageReader, Limits, RgbImage};
use pdf_writer::{Content, Filter, Finish, Name, Pdf, Rect, Ref, Str};
use sha2::{Digest, Sha256};

/// Maximum characters preserved in normalized email/DOCX text.
pub const MAX_TEXT_LENGTH: usize = 50_000;

/// Maximum characters kept in the sanitized filename stem (before `.pdf`).
pub const MAX_FILENAME_BASE_LEN: usize = 80;

/// Most characters of a title (email subject) drawn in a rendered PDF. The
/// subject comes from the sender and is otherwise unbounded, so a huge subject
/// could produce thousands of title pages; the body has its own cap.
pub const MAX_TITLE_CHARS: usize = 300;

/// Most characters of the sender / received-at metadata line.
pub const MAX_META_CHARS: usize = 500;

/// Default PDF title when an email has no subject.
pub const DEFAULT_EMAIL_TITLE: &str = "Forwarded receipt";

/// Default PDF title when a `.docx` has neither an email subject nor a filename stem.
pub const DEFAULT_DOCX_TITLE: &str = "Word invoice";

/// Default PDF filename stem when no valid ASCII characters remain after sanitization.
pub const DEFAULT_FILENAME_BASE: &str = "email-receipt";

/// `generated_from` marker for PDFs rendered from an email body.
pub const GENERATED_FROM_EMAIL_BODY: &str = "email_body";

/// `generated_from` marker for PDFs rendered from a `.docx` attachment.
pub const GENERATED_FROM_DOCX_ATTACHMENT: &str = "docx_attachment";

/// MIME type for Office Open XML Word documents (`.docx`).
pub const DOCX_CONTENT_TYPE: &str = "application/vnd.openxmlformats-officedocument.wordprocessingml.document";

/// MIME types accepted by [`image_pdf`].
pub const IMAGE_PDF_CONTENT_TYPES: &[&str] = &["image/png", "image/jpeg", "image/gif", "image/webp"];

/// Maximum pixel length of the longest image edge after resizing.
pub const IMAGE_MAX_EDGE_PX: u32 = 2_400;

/// JPEG encoding quality (1..=100) for images embedded into PDF.
pub const IMAGE_JPEG_QUALITY: u8 = 85;

/// Page margin in PDF points for [`image_pdf`] (18 pt = 0.25 in).
pub const IMAGE_PDF_MARGIN_PT: f32 = 18.0;

/// Maximum uncompressed size of `word/document.xml` allowed from a `.docx` zip
/// archive (16 MiB) to defend against zip bombs.
pub const MAX_DOCX_XML_BYTES: u64 = 16 * 1024 * 1024;

/// Maximum total pixel count (`width * height`) allowed for [`image_pdf`]
/// (50 megapixels) to defend against decompression bombs.
pub const MAX_IMAGE_PIXELS: u64 = 50_000_000;

/// Maximum single-axis dimension allowed for [`image_pdf`] (30,000 px).
pub const MAX_IMAGE_DIMENSION: u32 = 30_000;

/// Maximum memory allocation allowed inside the image decoder (512 MiB).
pub const MAX_IMAGE_DECODE_ALLOC_BYTES: u64 = 512 * 1024 * 1024;

/// Maximum nested `<w:tr>` depth tracked while parsing DOCX tables.
const MAX_DOCX_TABLE_DEPTH: usize = 32;

// US Letter geometry in PDF points (72 pt = 1 inch).
const PAGE_WIDTH: f32 = 612.0;
const PAGE_HEIGHT: f32 = 792.0;
const TEXT_PDF_MARGIN: f32 = 40.0;
const TEXT_CONTENT_WIDTH: f32 = PAGE_WIDTH - 2.0 * TEXT_PDF_MARGIN; // 532.0 pt

const FONT_REGULAR: Name<'static> = Name(b"F1");
const FONT_BOLD: Name<'static> = Name(b"F2");
const IMAGE_XOBJECT: Name<'static> = Name(b"Im0");

/// Rendered PDF document alongside its normalized source text and dedupe hash.
///
/// Returned by [`email_body_document`] and [`docx_document`]. Extraction (#105)
/// and classification (#102) use `text` directly rather than re-reading the PDF,
/// while `pdf` is stored as the previewable blob and `sha256_of_text` is used
/// for content-addressed deduplication.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderedDocument {
    pub pdf: Vec<u8>,
    pub text: String,
    pub filename: String,
    pub sha256_of_text: String,
    pub generated_from: &'static str,
}

/// Specific reason a `.docx` archive could not be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DocxErrorKind {
    InvalidArchive,
    MissingDocumentXml,
    ArchiveTooLarge,
    EmptyDocument,
}

/// Error returned when a `.docx` file cannot be read or produces no text.
///
/// Always carries the stable error code `docx_unreadable` and the user-facing
/// message `"Could not read the Word document"`.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("Could not read the Word document")]
pub struct DocxError {
    pub kind: DocxErrorKind,
}

impl DocxError {
    /// Stable refusal code for unreadable Word documents.
    pub const CODE: &'static str = "docx_unreadable";

    pub const fn new(kind: DocxErrorKind) -> Self {
        Self { kind }
    }

    pub const fn code(&self) -> &'static str {
        Self::CODE
    }
}

/// Errors produced by [`image_pdf`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ImageError {
    #[error("Image file is empty")]
    Empty,
    #[error("HEIC/HEIF images are not supported; convert to JPEG or PNG")]
    HeicUnsupported,
    #[error("Unsupported image content type: {0}")]
    UnsupportedContentType(String),
    #[error("Image exceeds safety limits: {0}")]
    TooLarge(String),
    #[error("Could not decode image: {0}")]
    DecodeFailed(String),
    #[error("Could not encode image to JPEG: {0}")]
    EncodeFailed(String),
}

impl ImageError {
    /// Stable error code for refused rules.
    pub const fn code(&self) -> &'static str {
        match self {
            ImageError::Empty => "empty_image",
            ImageError::HeicUnsupported => "heic_unsupported",
            ImageError::UnsupportedContentType(_) => "unsupported_image_type",
            ImageError::TooLarge(_) => "image_too_large",
            ImageError::DecodeFailed(_) => "image_unreadable",
            ImageError::EncodeFailed(_) => "image_encode_failed",
        }
    }
}

/// Returns `true` when `content_type` (ignoring optional MIME parameters and
/// case) is one of the image types accepted by [`image_pdf`].
pub fn is_supported_image_content_type(content_type: &str) -> bool {
    let media = normalize_media_type(content_type);
    IMAGE_PDF_CONTENT_TYPES.contains(&media.as_str())
}

fn normalize_media_type(content_type: &str) -> String {
    content_type.split(';').next().unwrap_or("").trim().to_ascii_lowercase()
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    hex::encode(digest)
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

// ── Email body text extraction ───────────────────────────────────────────────

/// Extracts and normalizes plain text from an email's HTML or plain-text body.
///
/// When `html` is non-blank, parses HTML (removing `script`, `style`,
/// `noscript`, and `svg` subtrees; converting `<br>` to `\n`; padding block
/// elements `p`, `div`, `section`, `article`, `header`, `footer`, `tr`, `li`,
/// and `h1`–`h6` with `\n`; unescaping HTML entities). Otherwise falls back to
/// `text`.
///
/// Line endings are normalized, each line is stripped, runs of multiple blank
/// lines are collapsed to a single blank line, leading/trailing blank lines are
/// removed, and the output is capped at [`MAX_TEXT_LENGTH`] (50,000)
/// characters. Returns `None` if nothing remains.
pub fn email_body_text(html: Option<&str>, text: Option<&str>) -> Option<String> {
    let raw = if let Some(h) = html.filter(|s| !s.trim().is_empty()) {
        extract_text_from_html(h)
    } else {
        text.unwrap_or("").to_owned()
    };

    let collapsed = collapse_lines(&raw);
    if collapsed.is_empty() { None } else { Some(collapsed) }
}

fn is_ignored_html_tag(tag: &str) -> bool {
    matches!(tag, "script" | "style" | "noscript" | "svg")
}

fn is_block_html_tag(tag: &str) -> bool {
    matches!(
        tag,
        "p" | "div"
            | "section"
            | "article"
            | "header"
            | "footer"
            | "tr"
            | "li"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
    )
}

/// Scans an HTML tag starting at `bytes[start] == b'<'` and returns the index
/// right after the closing `'>'` (or `bytes.len()` if unclosed), respecting
/// single- and double-quoted attribute values.
fn scan_tag_end(bytes: &[u8], start: usize) -> usize {
    let mut i = start + 1;
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        let b = bytes[i];
        match quote {
            Some(q) => {
                if b == q {
                    quote = None;
                }
            }
            None => match b {
                b'"' | b'\'' => quote = Some(b),
                b'>' => return i + 1,
                _ => {}
            },
        }
        i += 1;
    }
    bytes.len()
}

/// Extracts `(is_closing, is_self_closing, lowercase_tag_name)` from a raw tag
/// slice `<...>`.
fn parse_html_tag(tag_slice: &str) -> (bool, bool, String) {
    let inner = tag_slice.strip_prefix('<').unwrap_or(tag_slice);
    let inner = inner.strip_suffix('>').unwrap_or(inner).trim();
    let (is_closing, rest) = match inner.strip_prefix('/') {
        Some(after) => (true, after.trim_start()),
        None => (false, inner),
    };
    let is_self_closing = !is_closing && rest.ends_with('/');
    let name_len = rest
        .bytes()
        .take_while(|b| b.is_ascii_alphanumeric() || *b == b'-' || *b == b':' || *b == b'_')
        .count();
    let name = rest[..name_len].to_ascii_lowercase();
    (is_closing, is_self_closing, name)
}

/// Tolerant, single-pass, panic-free HTML-to-text extractor.
fn extract_text_from_html(html: &str) -> String {
    let bytes = html.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len.min(64 * 1024));
    let mut text_chunk = String::new();
    let mut i = 0;

    // When inside `script`, `style`, `noscript`, or `svg`, holds `(tag_name, depth)`.
    let mut skip_tag: Option<(&'static str, usize)> = None;

    let flush_text = |chunk: &mut String, out: &mut String| {
        if !chunk.is_empty() {
            out.push_str(&html_escape::decode_html_entities(chunk));
            chunk.clear();
        }
    };

    while i < len {
        if let Some((ignored, depth)) = skip_tag {
            // Find next '<' quickly.
            let Some(rel) = bytes[i..].iter().position(|&b| b == b'<') else {
                break;
            };
            let lt = i + rel;

            // Inside `svg`, comments can contain `</svg>`; skip comments cleanly.
            if ignored == "svg" && bytes[lt..].starts_with(b"<!--") {
                if let Some(end_rel) = find_subsequence(&bytes[lt + 4..], b"-->") {
                    i = lt + 4 + end_rel + 3;
                } else {
                    break;
                }
                continue;
            }

            if lt + 1 < len && (bytes[lt + 1] == b'/' || (ignored == "svg" && bytes[lt + 1].is_ascii_alphabetic())) {
                let end = scan_tag_end(bytes, lt);
                let (is_closing, is_self_closing, name) = parse_html_tag(&html[lt..end]);
                if name == ignored {
                    if is_closing {
                        if depth <= 1 {
                            skip_tag = None;
                        } else {
                            skip_tag = Some((ignored, depth - 1));
                        }
                    } else if ignored == "svg" && !is_self_closing {
                        skip_tag = Some((ignored, depth.saturating_add(1)));
                    }
                }
                i = end;
            } else {
                i = lt + 1;
            }
            continue;
        }

        // Normal mode: copy literal text until next '<'.
        let Some(rel) = bytes[i..].iter().position(|&b| b == b'<') else {
            text_chunk.push_str(&html[i..]);
            break;
        };
        if rel > 0 {
            text_chunk.push_str(&html[i..i + rel]);
            i += rel;
        }

        // Now `bytes[i] == b'<'`.
        if i + 1 >= len {
            text_chunk.push('<');
            break;
        }

        let next = bytes[i + 1];

        // Comment `<!-- ... -->`
        if bytes[i..].starts_with(b"<!--") {
            flush_text(&mut text_chunk, &mut out);
            if let Some(end_rel) = find_subsequence(&bytes[i + 4..], b"-->") {
                i = i + 4 + end_rel + 3;
            } else {
                break;
            }
            continue;
        }

        // CDATA `<![CDATA[ ... ]]>`
        if bytes[i..].starts_with(b"<![CDATA[") {
            flush_text(&mut text_chunk, &mut out);
            if let Some(end_rel) = find_subsequence(&bytes[i + 9..], b"]]>") {
                out.push_str(&html[i + 9..i + 9 + end_rel]);
                i = i + 9 + end_rel + 3;
            } else {
                out.push_str(&html[i + 9..]);
                break;
            }
            continue;
        }

        // Declaration `<!...>` or processing instruction `<?...>`
        if next == b'!' || next == b'?' {
            flush_text(&mut text_chunk, &mut out);
            let end = scan_tag_end(bytes, i);
            i = end;
            continue;
        }

        // Not a tag opener (e.g., `"a < 5"` or `"<3"`): emit literal `'<'`.
        if !(next.is_ascii_alphabetic() || next == b'/') {
            text_chunk.push('<');
            i += 1;
            continue;
        }

        // Real tag `<tag ...>` or `</tag>`
        let end = scan_tag_end(bytes, i);
        let (is_closing, is_self_closing, name) = parse_html_tag(&html[i..end]);
        if name.is_empty() {
            text_chunk.push('<');
            i += 1;
            continue;
        }

        flush_text(&mut text_chunk, &mut out);

        if !is_closing && !is_self_closing && is_ignored_html_tag(&name) {
            let static_name: &'static str = match name.as_str() {
                "script" => "script",
                "style" => "style",
                "noscript" => "noscript",
                "svg" => "svg",
                _ => unreachable!(),
            };
            skip_tag = Some((static_name, 1));
        } else if name == "br" {
            if !is_closing {
                out.push('\n');
            }
        } else if is_block_html_tag(&name) {
            out.push('\n');
        }

        i = end;
    }

    flush_text(&mut text_chunk, &mut out);
    out
}

fn find_subsequence(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// Normalizes CRLF/CR to LF, trims each line, collapses runs of blank lines to
/// a single blank line, trims leading/trailing blank lines, and caps at
/// [`MAX_TEXT_LENGTH`] characters.
fn collapse_lines(raw: &str) -> String {
    let normalized = raw.replace("\r\n", "\n").replace('\r', "\n");
    let mut out = String::with_capacity(normalized.len().min(MAX_TEXT_LENGTH));
    let mut pending_blank = false;
    let mut has_content = false;

    for line in normalized.split('\n') {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            if has_content {
                pending_blank = true;
            }
        } else {
            if has_content {
                out.push('\n');
                if pending_blank {
                    out.push('\n');
                }
            }
            out.push_str(trimmed);
            has_content = true;
            pending_blank = false;
        }
    }

    truncate_chars(&out, MAX_TEXT_LENGTH)
}

/// Sanitizes an optional subject into a safe `.pdf` filename (at most 80 ASCII
/// characters before `.pdf`, falling back to `email-receipt.pdf`).
pub fn build_pdf_filename(subject: Option<&str>) -> String {
    let base = subject
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_FILENAME_BASE);
    let sanitized: String = base
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ' ' | '-'))
        .collect();
    let trimmed = sanitized.trim();
    let chosen = if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        DEFAULT_FILENAME_BASE
    } else {
        trimmed
    };
    let capped = truncate_chars(chosen, MAX_FILENAME_BASE_LEN);
    let capped_trimmed = capped.trim_end();
    let final_base = if capped_trimmed.is_empty() || capped_trimmed == "." || capped_trimmed == ".." {
        DEFAULT_FILENAME_BASE
    } else {
        capped_trimmed
    };
    format!("{final_base}.pdf")
}

// ── Text-to-PDF rendering (WinAnsiEncoding + Helvetica) ──────────────────────

/// Normalizes typographic characters (smart quotes, dashes, ellipsis, Unicode
/// spaces) and replaces any character outside Windows-1252 (`WinAnsiEncoding`)
/// with `'?'` so PDF rendering never fails or panics on arbitrary Unicode.
pub fn pdf_safe_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '\u{00A0}' | '\u{2007}' | '\u{2009}' | '\u{202F}' | '\t' => out.push(' '),
            '\u{2018}' | '\u{2019}' => out.push('\''),
            '\u{201C}' | '\u{201D}' => out.push('"'),
            '\u{2013}' | '\u{2014}' | '\u{2212}' => out.push('-'),
            '\u{2026}' => out.push_str("..."),
            '\n' => out.push('\n'),
            '\r' => {}
            c if c.is_control() => {}
            c if unicode_to_win1252(c).is_some() => out.push(c),
            _ => out.push('?'),
        }
    }
    out
}

/// Maps a Unicode scalar value to its Windows-1252 (`WinAnsiEncoding`) byte.
fn unicode_to_win1252(ch: char) -> Option<u8> {
    match ch {
        '\u{0020}'..='\u{007E}' => Some(ch as u8),
        '\u{00A0}'..='\u{00FF}' => Some(ch as u8),
        '\u{20AC}' => Some(0x80), // €
        '\u{201A}' => Some(0x82), // ‚
        '\u{0192}' => Some(0x83), // ƒ
        '\u{201E}' => Some(0x84), // „
        '\u{2026}' => Some(0x85), // …
        '\u{2020}' => Some(0x86), // †
        '\u{2021}' => Some(0x87), // ‡
        '\u{02C6}' => Some(0x88), // ˆ
        '\u{2030}' => Some(0x89), // ‰
        '\u{0160}' => Some(0x8A), // Š
        '\u{2039}' => Some(0x8B), // ‹
        '\u{0152}' => Some(0x8C), // Œ
        '\u{017D}' => Some(0x8E), // Ž
        '\u{2018}' => Some(0x91), // ‘
        '\u{2019}' => Some(0x92), // ’
        '\u{201C}' => Some(0x93), // “
        '\u{201D}' => Some(0x94), // ”
        '\u{2022}' => Some(0x95), // •
        '\u{2013}' => Some(0x96), // –
        '\u{2014}' => Some(0x97), // —
        '\u{02DC}' => Some(0x98), // ˜
        '\u{2122}' => Some(0x99), // ™
        '\u{0161}' => Some(0x9A), // š
        '\u{203A}' => Some(0x9B), // ›
        '\u{0153}' => Some(0x9C), // œ
        '\u{017E}' => Some(0x9E), // ž
        '\u{0178}' => Some(0x9F), // Ÿ
        _ => None,
    }
}

fn encode_win_ansi_line(s: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\u{00A0}' | '\u{2007}' | '\u{2009}' | '\u{202F}' | '\t' => out.push(b' '),
            '\u{2018}' | '\u{2019}' => out.push(b'\''),
            '\u{201C}' | '\u{201D}' => out.push(b'"'),
            '\u{2013}' | '\u{2014}' | '\u{2212}' => out.push(b'-'),
            '\u{2026}' => out.extend_from_slice(b"..."),
            '\r' | '\n' => {}
            c if c.is_control() => {}
            c => out.push(unicode_to_win1252(c).unwrap_or(b'?')),
        }
    }
    out
}

/// Approximate Helvetica glyph width in 1/1000 em units for accurate wrapping.
fn char_width_em(b: u8, bold: bool) -> f32 {
    let base: f32 = match b {
        b' ' | b'!' | b'i' | b'l' | b'|' | b'.' | b',' | b':' | b';' | b'\'' | 0xB7 => 278.0,
        b'I' | b'j' | b'f' | b't' | b'r' | b'(' | b')' | b'[' | b']' | b'/' | b'-' => 333.0,
        b'"' => 355.0,
        b's' | b'c' | b'v' | b'x' | b'z' | b'k' => 500.0,
        b'0'..=b'9' | b'$' | b'a' | b'b' | b'd' | b'e' | b'g' | b'h' | b'n' | b'o' | b'p' | b'q' | b'u' | b'y' => 556.0,
        b'J' | b'L' | b'F' | b'T' | b'Z' | b'#' | b'+' | b'=' => 584.0,
        b'A' | b'B' | b'E' | b'K' | b'P' | b'S' | b'V' | b'X' | b'Y' | b'&' => 667.0,
        b'C' | b'D' | b'H' | b'N' | b'R' | b'U' | b'w' => 722.0,
        b'G' | b'O' | b'Q' => 778.0,
        b'M' | b'm' => 833.0,
        b'W' | b'%' => 944.0,
        b'@' => 1015.0,
        _ => 556.0,
    };
    if bold { base * 1.05 } else { base }
}

fn measure_text_pt(text: &str, font_size: f32, bold: bool) -> f32 {
    let bytes = encode_win_ansi_line(text);
    let em_sum: f32 = bytes.into_iter().map(|b| char_width_em(b, bold)).sum();
    (em_sum / 1000.0) * font_size
}

fn wrap_text(text: &str, font_size: f32, bold: bool, max_width_pt: f32) -> Vec<String> {
    let mut result = Vec::new();
    for raw_line in text.split('\n') {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            result.push(String::new());
            continue;
        }
        if measure_text_pt(trimmed, font_size, bold) <= max_width_pt {
            result.push(trimmed.to_owned());
            continue;
        }
        let mut current = String::new();
        for word in trimmed.split_whitespace() {
            let candidate = if current.is_empty() {
                word.to_owned()
            } else {
                format!("{current} {word}")
            };
            if measure_text_pt(&candidate, font_size, bold) <= max_width_pt {
                current = candidate;
            } else {
                if !current.is_empty() {
                    result.push(std::mem::take(&mut current));
                }
                if measure_text_pt(word, font_size, bold) <= max_width_pt {
                    current = word.to_owned();
                } else {
                    let mut chunk = String::new();
                    for ch in word.chars() {
                        let mut next = chunk.clone();
                        next.push(ch);
                        if !chunk.is_empty() && measure_text_pt(&next, font_size, bold) > max_width_pt {
                            result.push(chunk);
                            chunk = ch.to_string();
                        } else {
                            chunk = next;
                        }
                    }
                    current = chunk;
                }
            }
        }
        if !current.is_empty() {
            result.push(current);
        }
    }
    result
}

struct TextPageBuilder {
    pages: Vec<Content>,
    y: f32,
}

impl TextPageBuilder {
    fn new() -> Self {
        Self {
            pages: vec![Content::new()],
            y: PAGE_HEIGHT - TEXT_PDF_MARGIN,
        }
    }

    fn new_page(&mut self) {
        self.pages.push(Content::new());
        self.y = PAGE_HEIGHT - TEXT_PDF_MARGIN;
    }

    fn ensure_space(&mut self, needed_pt: f32) {
        if self.y - needed_pt < TEXT_PDF_MARGIN {
            self.new_page();
        }
    }

    fn draw_line(&mut self, text: &str, size: f32, bold: bool, gray: f32, line_height: f32) {
        self.ensure_space(line_height);
        if !text.is_empty() {
            let encoded = encode_win_ansi_line(text);
            let font = if bold { FONT_BOLD } else { FONT_REGULAR };
            let baseline = self.y - size;
            let c = self.pages.last_mut().expect("at least one page");
            c.save_state();
            c.set_fill_gray(gray);
            c.begin_text();
            c.set_font(font, size);
            c.next_line(TEXT_PDF_MARGIN, baseline);
            c.show(Str(&encoded));
            c.end_text();
            c.restore_state();
        }
        self.y -= line_height;
    }

    fn move_down(&mut self, pts: f32) {
        self.y -= pts;
    }

    fn finish_pdf(self) -> Vec<u8> {
        let mut pdf = Pdf::new();
        let catalog_id = Ref::new(1);
        let page_tree_id = Ref::new(2);
        let font_regular_id = Ref::new(3);
        let font_bold_id = Ref::new(4);

        let mut page_ids = Vec::with_capacity(self.pages.len());
        let mut content_ids = Vec::with_capacity(self.pages.len());
        let mut next_id = 5;
        for _ in 0..self.pages.len() {
            page_ids.push(Ref::new(next_id));
            next_id += 1;
            content_ids.push(Ref::new(next_id));
            next_id += 1;
        }

        pdf.catalog(catalog_id).pages(page_tree_id);
        pdf.pages(page_tree_id)
            .kids(page_ids.iter().copied())
            .count(page_ids.len() as i32);

        pdf.type1_font(font_regular_id)
            .base_font(Name(b"Helvetica"))
            .encoding_predefined(Name(b"WinAnsiEncoding"));
        pdf.type1_font(font_bold_id)
            .base_font(Name(b"Helvetica-Bold"))
            .encoding_predefined(Name(b"WinAnsiEncoding"));

        for ((page_id, content_id), content) in page_ids.into_iter().zip(content_ids).zip(self.pages) {
            let mut page = pdf.page(page_id);
            page.media_box(Rect::new(0.0, 0.0, PAGE_WIDTH, PAGE_HEIGHT));
            page.parent(page_tree_id);
            page.contents(content_id);
            let mut resources = page.resources();
            let mut fonts = resources.fonts();
            fonts.pair(FONT_REGULAR, font_regular_id);
            fonts.pair(FONT_BOLD, font_bold_id);
            fonts.finish();
            resources.finish();
            page.finish();

            pdf.stream(content_id, &content.finish());
        }

        pdf.finish()
    }
}

/// Renders an email body or Word document's text into a US Letter PDF.
///
/// Layout matches the legacy Rails Prawn document:
/// - 40 pt margins on US Letter (612 x 792 pt), Helvetica font
/// - Bold 16 pt title (`title` or `"Forwarded receipt"`)
/// - Optional grey (`#666666`) 9 pt metadata line joining `sender` and
///   `received_at` (RFC 3339 UTC) with `"  |  "`
/// - 10 pt body text (12 pt line height) wrapped across as many pages as needed
/// - Typographic characters normalized and transcoded to `WinAnsiEncoding` so
///   any Unicode input renders safely without panicking
pub fn render_text_pdf(
    title: Option<&str>,
    sender: Option<&str>,
    received_at: Option<DateTime<Utc>>,
    text: &str,
) -> Vec<u8> {
    let mut doc = TextPageBuilder::new();

    let display_title = title
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_EMAIL_TITLE);
    let safe_title = pdf_safe_text(&truncate_chars(display_title, MAX_TITLE_CHARS));
    for line in wrap_text(&safe_title, 16.0, true, TEXT_CONTENT_WIDTH) {
        doc.draw_line(&line, 16.0, true, 0.0, 20.0);
    }

    doc.move_down(6.0);

    let mut meta_parts: Vec<String> = Vec::with_capacity(2);
    if let Some(s) = sender.map(str::trim).filter(|s| !s.is_empty()) {
        meta_parts.push(s.to_owned());
    }
    if let Some(dt) = received_at {
        meta_parts.push(dt.to_rfc3339_opts(SecondsFormat::Secs, true));
    }
    if !meta_parts.is_empty() {
        let meta_line = pdf_safe_text(&truncate_chars(&meta_parts.join("  |  "), MAX_META_CHARS));
        for line in wrap_text(&meta_line, 9.0, false, TEXT_CONTENT_WIDTH) {
            doc.draw_line(&line, 9.0, false, 0.4, 11.5);
        }
    }

    doc.move_down(14.0);

    let safe_body = pdf_safe_text(text);
    for line in wrap_text(&safe_body, 10.0, false, TEXT_CONTENT_WIDTH) {
        doc.draw_line(&line, 10.0, false, 0.0, 12.0);
    }

    doc.finish_pdf()
}

/// Builds a [`RenderedDocument`] from an email's HTML or plain-text body.
///
/// Returns `None` when the normalized body text is empty. `sha256_of_text` is
/// computed from the normalized UTF-8 text (not the PDF bytes) so the same body
/// deduplicates even when envelope headers or markup wrappers differ.
pub fn email_body_document(
    html: Option<&str>,
    text: Option<&str>,
    subject: Option<&str>,
    sender: Option<&str>,
    received_at: Option<DateTime<Utc>>,
) -> Option<RenderedDocument> {
    let normalized = email_body_text(html, text)?;
    let pdf = render_text_pdf(subject, sender, received_at, &normalized);
    let sha256_of_text = sha256_hex(normalized.as_bytes());
    let filename = build_pdf_filename(subject);
    Some(RenderedDocument {
        pdf,
        text: normalized,
        filename,
        sha256_of_text,
        generated_from: GENERATED_FROM_EMAIL_BODY,
    })
}

// ── Word (.docx) extraction and rendering ────────────────────────────────────

/// Extracts normalized plain text directly from a `.docx` zip archive's
/// `word/document.xml` (no office suite required).
///
/// Rules matching legacy Rails `Books::DocxDocument`:
/// - Uncompressed `word/document.xml` is capped at [`MAX_DOCX_XML_BYTES`]
///   (16 MiB) both by header check and streaming byte cap (defends against zip
///   bombs even with forged headers).
/// - Invalid UTF-8 bytes are scrubbed to U+FFFD rather than failing.
/// - `<w:tab/>` becomes a space; `<w:br/>` is treated as a paragraph break.
/// - Table rows (`<w:tr>`) with 2+ non-empty cells become a single line with
///   each cell's paragraphs joined by spaces and cells joined by `" | "`.
/// - Single-cell table rows keep their paragraphs on separate lines.
/// - Empty rows and blank lines are dropped; output is capped at
///   [`MAX_TEXT_LENGTH`] (50,000) characters.
/// - Invalid archives, missing `word/document.xml`, oversized XML, or empty
///   extracted text return `Err(DocxError)` with code `"docx_unreadable"`.
pub fn docx_text(bytes: &[u8]) -> Result<String, DocxError> {
    let xml = read_docx_document_xml(bytes)?;
    let extracted = extract_text_from_docx_xml(&xml);
    if extracted.is_empty() {
        return Err(DocxError::new(DocxErrorKind::EmptyDocument));
    }
    Ok(extracted)
}

/// Extracts text from a `.docx` archive and renders it to a Letter PDF via the
/// email-body renderer (`generated_from = "docx_attachment"`).
///
/// The PDF title and filename stem come from `subject`, else the filename stem
/// of `filename` (e.g. `"july-invoice.docx"` -> `"july-invoice"`), else
/// `"Word invoice"`. Extraction (#105) should read `RenderedDocument::text`.
pub fn docx_document(
    bytes: &[u8],
    filename: Option<&str>,
    subject: Option<&str>,
    sender: Option<&str>,
    received_at: Option<DateTime<Utc>>,
) -> Result<RenderedDocument, DocxError> {
    let text = docx_text(bytes)?;
    let effective_subject = subject
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| filename.and_then(filename_stem))
        .unwrap_or_else(|| DEFAULT_DOCX_TITLE.to_owned());

    let pdf = render_text_pdf(Some(&effective_subject), sender, received_at, &text);
    let sha256_of_text = sha256_hex(text.as_bytes());
    let pdf_filename = build_pdf_filename(Some(&effective_subject));

    Ok(RenderedDocument {
        pdf,
        text,
        filename: pdf_filename,
        sha256_of_text,
        generated_from: GENERATED_FROM_DOCX_ATTACHMENT,
    })
}

fn filename_stem(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    // Take the basename after any `/` or `\`, then drop the last `.ext`.
    let base = trimmed.rsplit(['/', '\\']).next().unwrap_or(trimmed).trim();
    if base.is_empty() {
        return None;
    }
    let stem = match base.rfind('.') {
        Some(idx) if idx > 0 => &base[..idx],
        _ => base,
    };
    let stem = stem.trim();
    if stem.is_empty() { None } else { Some(stem.to_owned()) }
}

fn read_docx_document_xml(bytes: &[u8]) -> Result<String, DocxError> {
    let cursor = Cursor::new(bytes);
    let mut archive = zip::ZipArchive::new(cursor).map_err(|_| DocxError::new(DocxErrorKind::InvalidArchive))?;

    let entry = archive
        .by_name("word/document.xml")
        .map_err(|_| DocxError::new(DocxErrorKind::MissingDocumentXml))?;

    // Fast reject when the zip header declares an oversized XML entry.
    if entry.size() > MAX_DOCX_XML_BYTES {
        return Err(DocxError::new(DocxErrorKind::ArchiveTooLarge));
    }

    // Also enforce a hard streaming cap so a forged zip header cannot trigger
    // unbounded decompression or allocation.
    let cap_hint = (entry.size() as usize).min(1024 * 1024);
    let mut buf = Vec::with_capacity(cap_hint);
    entry
        .take(MAX_DOCX_XML_BYTES + 1)
        .read_to_end(&mut buf)
        .map_err(|_| DocxError::new(DocxErrorKind::InvalidArchive))?;

    if buf.len() as u64 > MAX_DOCX_XML_BYTES {
        return Err(DocxError::new(DocxErrorKind::ArchiveTooLarge));
    }

    // Scrub invalid UTF-8 sequences to U+FFFD rather than failing (matching
    // Ruby's `force_encoding(Encoding::UTF_8).scrub`).
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

#[derive(Default)]
struct DocxRowState {
    cells: Vec<Vec<String>>,
    current_cell: Option<Vec<String>>,
}

/// Linear-time OOXML text extractor matching Rails `Books::DocxDocument`.
fn extract_text_from_docx_xml(xml: &str) -> String {
    let bytes = xml.as_bytes();
    let len = bytes.len();
    let mut i = 0;

    let mut output_lines: Vec<String> = Vec::new();
    let mut row_stack: Vec<DocxRowState> = Vec::new();
    let mut para_buf = String::new();

    let collapse_ws = |s: &str| -> String {
        let mut out = String::with_capacity(s.len());
        let mut prev_ws = false;
        for ch in s.chars() {
            if ch.is_whitespace() {
                if !out.is_empty() {
                    prev_ws = true;
                }
            } else {
                if prev_ws {
                    out.push(' ');
                    prev_ws = false;
                }
                out.push(ch);
            }
        }
        out
    };

    let flush_para = |para_buf: &mut String, row_stack: &mut [DocxRowState], output_lines: &mut Vec<String>| {
        if para_buf.is_empty() {
            return;
        }
        let cleaned = collapse_ws(para_buf);
        para_buf.clear();
        if cleaned.is_empty() {
            return;
        }
        if let Some(row) = row_stack.last_mut() {
            if let Some(cell) = row.current_cell.as_mut() {
                cell.push(cleaned);
            }
        } else {
            output_lines.push(cleaned);
        }
    };

    let finish_row = |row: DocxRowState, row_stack: &mut [DocxRowState], output_lines: &mut Vec<String>| {
        let mut cells = row.cells;
        if let Some(cell) = row.current_cell
            && !cell.is_empty()
        {
            cells.push(cell);
        }
        let produced: Vec<String> = match cells.len() {
            0 => Vec::new(),
            1 => cells.into_iter().next().unwrap_or_default(),
            _ => {
                let joined = cells
                    .into_iter()
                    .map(|paragraphs| paragraphs.join(" "))
                    .collect::<Vec<_>>()
                    .join(" | ");
                vec![joined]
            }
        };
        if produced.is_empty() {
            return;
        }
        if let Some(parent_row) = row_stack.last_mut() {
            if let Some(parent_cell) = parent_row.current_cell.as_mut() {
                parent_cell.extend(produced);
            } else {
                parent_row.cells.push(produced);
            }
        } else {
            output_lines.extend(produced);
        }
    };

    while i < len {
        let Some(rel) = bytes[i..].iter().position(|&b| b == b'<') else {
            let decoded = html_escape::decode_html_entities(&xml[i..]);
            para_buf.push_str(&decoded);
            break;
        };

        if rel > 0 {
            let decoded = html_escape::decode_html_entities(&xml[i..i + rel]);
            para_buf.push_str(&decoded);
            i += rel;
        }

        if i + 1 >= len {
            break;
        }

        // XML comment `<!-- ... -->`
        if bytes[i..].starts_with(b"<!--") {
            if let Some(end_rel) = find_subsequence(&bytes[i + 4..], b"-->") {
                i = i + 4 + end_rel + 3;
            } else {
                break;
            }
            continue;
        }

        // CDATA `<![CDATA[ ... ]]>`
        if bytes[i..].starts_with(b"<![CDATA[") {
            if let Some(end_rel) = find_subsequence(&bytes[i + 9..], b"]]>") {
                para_buf.push_str(&xml[i + 9..i + 9 + end_rel]);
                i = i + 9 + end_rel + 3;
            } else {
                para_buf.push_str(&xml[i + 9..]);
                break;
            }
            continue;
        }

        // Processing instruction `<?...?>` or declaration `<!...>`
        if bytes[i + 1] == b'?' || bytes[i + 1] == b'!' {
            i = scan_tag_end(bytes, i);
            continue;
        }

        let end = scan_tag_end(bytes, i);
        let tag_slice = &xml[i..end];
        let (is_closing, is_self_closing, raw_name) = parse_xml_tag(tag_slice);
        i = end;

        match (raw_name, is_closing, is_self_closing) {
            ("w:tab", false, _) => {
                para_buf.push(' ');
            }
            ("w:br", false, true) | ("w:br", true, false) => {
                flush_para(&mut para_buf, &mut row_stack, &mut output_lines);
            }
            ("w:p", true, false) => {
                flush_para(&mut para_buf, &mut row_stack, &mut output_lines);
            }
            ("w:tr", false, false) => {
                flush_para(&mut para_buf, &mut row_stack, &mut output_lines);
                if row_stack.len() < MAX_DOCX_TABLE_DEPTH {
                    row_stack.push(DocxRowState::default());
                }
            }
            ("w:tr", true, false) => {
                flush_para(&mut para_buf, &mut row_stack, &mut output_lines);
                if let Some(row) = row_stack.pop() {
                    finish_row(row, &mut row_stack, &mut output_lines);
                }
            }
            ("w:tc", false, false) => {
                if let Some(row) = row_stack.last_mut() {
                    if let Some(prev_cell) = row.current_cell.take()
                        && !prev_cell.is_empty()
                    {
                        row.cells.push(prev_cell);
                    }
                    para_buf.clear();
                    row.current_cell = Some(Vec::new());
                }
            }
            ("w:tc", true, false) => {
                flush_para(&mut para_buf, &mut row_stack, &mut output_lines);
                if let Some(row) = row_stack.last_mut()
                    && let Some(cell) = row.current_cell.take()
                    && !cell.is_empty()
                {
                    row.cells.push(cell);
                }
            }
            _ => {}
        }
    }

    // Defensively flush any trailing text or unclosed rows from malformed XML.
    flush_para(&mut para_buf, &mut row_stack, &mut output_lines);
    while let Some(row) = row_stack.pop() {
        finish_row(row, &mut row_stack, &mut output_lines);
    }

    let joined = output_lines.join("\n");
    truncate_chars(&joined, MAX_TEXT_LENGTH)
}

/// Parses an XML tag `<w:tr ...>` preserving exact case (`w:tr` vs `w:trPr`).
fn parse_xml_tag(tag_slice: &str) -> (bool, bool, &str) {
    let inner = tag_slice.strip_prefix('<').unwrap_or(tag_slice);
    let inner = inner.strip_suffix('>').unwrap_or(inner).trim();
    let (is_closing, rest) = match inner.strip_prefix('/') {
        Some(after) => (true, after.trim_start()),
        None => (false, inner),
    };
    let is_self_closing = !is_closing && rest.ends_with('/');
    let name_len = rest
        .bytes()
        .take_while(|b| !b.is_ascii_whitespace() && *b != b'/' && *b != b'>')
        .count();
    (is_closing, is_self_closing, &rest[..name_len])
}

// ── Image-to-PDF rendering ───────────────────────────────────────────────────

/// Wraps a photographed or scanned image into a single US Letter PDF page.
///
/// Steps matching legacy Rails `Books::ImagePdf`:
/// 1. Validates `content_type` (`image/jpeg`, `image/png`, `image/webp`,
///    `image/gif`; refuses `image/heic`/`image/heif` with `heic_unsupported`).
/// 2. Checks image dimensions and decoder limits against decompression bombs
///    (`<= 50 MP`, `<= 30,000 px` per side, `<= 512 MiB` decode allocation).
/// 3. Reads EXIF orientation and auto-rotates the decoded pixels.
/// 4. Flattens any alpha channel onto a solid white (`#FFFFFF`) background.
/// 5. Scales down so the longest edge is at most 2,400 px (preserving aspect
///    ratio; smaller images are never upscaled).
/// 6. Re-encodes as baseline JPEG at quality 85 (stripped of EXIF metadata).
/// 7. Centers the image on one US Letter (612 x 792 pt) page with an 18 pt
///    margin and no text layer (so extraction falls through to OCR).
pub fn image_pdf(bytes: &[u8], content_type: &str) -> Result<Vec<u8>, ImageError> {
    if bytes.is_empty() {
        return Err(ImageError::Empty);
    }

    let media = normalize_media_type(content_type);
    let format = match media.as_str() {
        "image/jpeg" => ImageFormat::Jpeg,
        "image/png" => ImageFormat::Png,
        "image/webp" => ImageFormat::WebP,
        "image/gif" => ImageFormat::Gif,
        "image/heic" | "image/heif" | "image/heic-sequence" | "image/heif-sequence" => {
            return Err(ImageError::HeicUnsupported);
        }
        _ => return Err(ImageError::UnsupportedContentType(content_type.to_owned())),
    };

    let mut reader = ImageReader::with_format(Cursor::new(bytes), format);
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_IMAGE_DIMENSION);
    limits.max_image_height = Some(MAX_IMAGE_DIMENSION);
    limits.max_alloc = Some(MAX_IMAGE_DECODE_ALLOC_BYTES);
    reader.limits(limits);

    let mut decoder = reader.into_decoder().map_err(map_image_decode_err)?;
    let (raw_w, raw_h) = decoder.dimensions();
    if raw_w == 0 || raw_h == 0 {
        return Err(ImageError::DecodeFailed("image has zero dimensions".into()));
    }
    let pixel_count = u64::from(raw_w).saturating_mul(u64::from(raw_h));
    if raw_w > MAX_IMAGE_DIMENSION || raw_h > MAX_IMAGE_DIMENSION || pixel_count > MAX_IMAGE_PIXELS {
        return Err(ImageError::TooLarge(format!(
            "{raw_w}x{raw_h} ({pixel_count} pixels exceeds limit of {MAX_IMAGE_PIXELS})"
        )));
    }

    let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    let mut img = DynamicImage::from_decoder(decoder).map_err(map_image_decode_err)?;
    img.apply_orientation(orientation);

    let rgb = flatten_onto_white(img);
    let resized = resize_to_max_edge(rgb, IMAGE_MAX_EDGE_PX);

    let mut jpeg_bytes = Vec::new();
    let mut encoder = JpegEncoder::new_with_quality(&mut jpeg_bytes, IMAGE_JPEG_QUALITY);
    encoder
        .encode(
            resized.as_raw(),
            resized.width(),
            resized.height(),
            ExtendedColorType::Rgb8,
        )
        .map_err(|e| ImageError::EncodeFailed(e.to_string()))?;

    Ok(build_single_image_pdf(&jpeg_bytes, resized.width(), resized.height()))
}

fn map_image_decode_err(err: image::ImageError) -> ImageError {
    match err {
        image::ImageError::Limits(limit) => ImageError::TooLarge(limit.to_string()),
        other => ImageError::DecodeFailed(other.to_string()),
    }
}

/// Composites any alpha-bearing image over solid white (`RGB(255, 255, 255)`)
/// using integer arithmetic; opaque images convert directly to `RgbImage`.
fn flatten_onto_white(img: DynamicImage) -> RgbImage {
    if !img.color().has_alpha() {
        return img.into_rgb8();
    }
    let rgba = img.into_rgba8();
    let (w, h) = rgba.dimensions();
    let mut out = RgbImage::new(w, h);
    for (dst, src) in out.pixels_mut().zip(rgba.pixels()) {
        let [r, g, b, a] = src.0;
        if a == 255 {
            dst.0 = [r, g, b];
        } else if a == 0 {
            dst.0 = [255, 255, 255];
        } else {
            let alpha = u16::from(a);
            let inv = 255 - alpha;
            let blend = |c: u8| -> u8 { ((u16::from(c) * alpha + 255 * inv + 127) / 255) as u8 };
            dst.0 = [blend(r), blend(g), blend(b)];
        }
    }
    out
}

fn resize_to_max_edge(rgb: RgbImage, max_edge: u32) -> RgbImage {
    let (w, h) = rgb.dimensions();
    let longest = w.max(h);
    if longest <= max_edge {
        return rgb;
    }
    let scale = f64::from(max_edge) / f64::from(longest);
    let new_w = ((f64::from(w) * scale).round() as u32).max(1);
    let new_h = ((f64::from(h) * scale).round() as u32).max(1);
    image::imageops::resize(&rgb, new_w, new_h, FilterType::CatmullRom)
}

/// Computes `(x, y, draw_w, draw_h)` in PDF points to center an image of
/// `(img_w, img_h)` pixels on a US Letter page inside [`IMAGE_PDF_MARGIN_PT`].
fn fit_image_on_letter_page(img_w: u32, img_h: u32) -> (f32, f32, f32, f32) {
    let avail_w = PAGE_WIDTH - 2.0 * IMAGE_PDF_MARGIN_PT; // 576.0 pt
    let avail_h = PAGE_HEIGHT - 2.0 * IMAGE_PDF_MARGIN_PT; // 756.0 pt
    let w = img_w.max(1) as f32;
    let h = img_h.max(1) as f32;
    let scale = (avail_w / w).min(avail_h / h);
    let draw_w = w * scale;
    let draw_h = h * scale;
    let x = (PAGE_WIDTH - draw_w) / 2.0;
    let y = (PAGE_HEIGHT - draw_h) / 2.0;
    (x, y, draw_w, draw_h)
}

fn build_single_image_pdf(jpeg_bytes: &[u8], img_w: u32, img_h: u32) -> Vec<u8> {
    let (x, y, draw_w, draw_h) = fit_image_on_letter_page(img_w, img_h);

    let mut content = Content::new();
    content.save_state();
    content.transform([draw_w, 0.0, 0.0, draw_h, x, y]);
    content.x_object(IMAGE_XOBJECT);
    content.restore_state();

    let mut pdf = Pdf::new();
    let catalog_id = Ref::new(1);
    let page_tree_id = Ref::new(2);
    let page_id = Ref::new(3);
    let content_id = Ref::new(4);
    let image_id = Ref::new(5);

    pdf.catalog(catalog_id).pages(page_tree_id);
    pdf.pages(page_tree_id).kids([page_id]).count(1);

    let mut image = pdf.image_xobject(image_id, jpeg_bytes);
    image.filter(Filter::DctDecode);
    image.width(img_w as i32);
    image.height(img_h as i32);
    image.color_space().device_rgb();
    image.bits_per_component(8);
    image.finish();

    let mut page = pdf.page(page_id);
    page.media_box(Rect::new(0.0, 0.0, PAGE_WIDTH, PAGE_HEIGHT));
    page.parent(page_tree_id);
    page.contents(content_id);
    let mut resources = page.resources();
    resources.x_objects().pair(IMAGE_XOBJECT, image_id);
    resources.finish();
    page.finish();

    pdf.stream(content_id, &content.finish());
    pdf.finish()
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use chrono::TimeZone;
    use image::{ImageFormat, Rgba, RgbaImage};
    use proptest::prelude::*;
    use zip::CompressionMethod;
    use zip::write::SimpleFileOptions;

    use super::*;

    fn ts(y: i32, m: u32, d: u32, hh: u32, mm: u32, ss: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(y, m, d, hh, mm, ss).unwrap()
    }

    fn parse_pdf(bytes: &[u8]) -> lopdf::Document {
        assert!(bytes.starts_with(b"%PDF-"), "PDF must start with %PDF- header");
        lopdf::Document::load_mem(bytes).expect("PDF must parse cleanly with lopdf")
    }

    fn extract_pdf_text(bytes: &[u8]) -> (usize, String) {
        let doc = parse_pdf(bytes);
        let pages: Vec<u32> = doc.get_pages().keys().copied().collect();
        assert!(!pages.is_empty(), "PDF must contain at least one page");
        let text = doc
            .extract_text(&pages)
            .expect("lopdf should extract text from text PDF");
        (pages.len(), text)
    }

    fn build_docx_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut cursor = Cursor::new(Vec::new());
        {
            let mut writer = zip::ZipWriter::new(&mut cursor);
            let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
            for (name, data) in entries {
                writer.start_file(*name, options).expect("start zip entry");
                writer.write_all(data).expect("write zip entry");
            }
            writer.finish().expect("finish zip");
        }
        cursor.into_inner()
    }

    fn docx_from_body_xml(body_xml: &str) -> Vec<u8> {
        let xml = format!(
            r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body>{body_xml}</w:body></w:document>"#
        );
        build_docx_zip(&[("word/document.xml", xml.as_bytes())])
    }

    fn para(text: &str) -> String {
        format!("<w:p><w:r><w:t>{text}</w:t></w:r></w:p>")
    }

    fn encode_image(img: &DynamicImage, fmt: ImageFormat) -> Vec<u8> {
        let mut out = Cursor::new(Vec::new());
        img.write_to(&mut out, fmt).expect("encode test image");
        out.into_inner()
    }

    /// Injects a valid big-endian EXIF APP1 segment setting Orientation (tag 0x0112)
    /// right after the JPEG SOI (`FF D8`) marker.
    fn inject_jpeg_exif_orientation(jpeg: &[u8], orientation: u8) -> Vec<u8> {
        assert!(jpeg.len() >= 2 && jpeg[0] == 0xFF && jpeg[1] == 0xD8);
        let mut app1 = Vec::with_capacity(36);
        app1.extend_from_slice(&[0xFF, 0xE1, 0x00, 0x22]); // APP1 marker + length 34
        app1.extend_from_slice(b"Exif\0\0");
        app1.extend_from_slice(b"MM"); // big-endian TIFF
        app1.extend_from_slice(&[0x00, 0x2A]); // TIFF magic 42
        app1.extend_from_slice(&[0x00, 0x00, 0x00, 0x08]); // IFD0 offset = 8
        app1.extend_from_slice(&[0x00, 0x01]); // 1 entry
        app1.extend_from_slice(&[0x01, 0x12]); // Tag: Orientation
        app1.extend_from_slice(&[0x00, 0x03]); // Type: SHORT
        app1.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]); // Count: 1
        app1.extend_from_slice(&[0x00, orientation, 0x00, 0x00]); // Value
        app1.extend_from_slice(&[0x00, 0x00, 0x00, 0x00]); // Next IFD = 0

        let mut out = Vec::with_capacity(jpeg.len() + app1.len());
        out.extend_from_slice(&jpeg[..2]);
        out.extend_from_slice(&app1);
        out.extend_from_slice(&jpeg[2..]);
        out
    }

    fn crc32_ieee(data: &[u8]) -> u32 {
        let mut crc: u32 = 0xFFFF_FFFF;
        for &b in data {
            crc ^= u32::from(b);
            for _ in 0..8 {
                if crc & 1 != 0 {
                    crc = (crc >> 1) ^ 0xEDB8_8320;
                } else {
                    crc >>= 1;
                }
            }
        }
        !crc
    }

    /// Builds a minimal PNG with an `IHDR` claiming `width x height` pixels and
    /// a tiny dummy `IDAT` chunk so the PNG header parses cleanly and hits our
    /// pixel/dimension decompression-bomb guard before allocating pixel memory.
    fn crafted_png_header(width: u32, height: u32) -> Vec<u8> {
        let mut png = Vec::new();
        png.extend_from_slice(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]);
        let mut ihdr = Vec::with_capacity(17);
        ihdr.extend_from_slice(b"IHDR");
        ihdr.extend_from_slice(&width.to_be_bytes());
        ihdr.extend_from_slice(&height.to_be_bytes());
        ihdr.extend_from_slice(&[8, 2, 0, 0, 0]); // 8-bit RGB
        png.extend_from_slice(&13u32.to_be_bytes());
        png.extend_from_slice(&ihdr);
        png.extend_from_slice(&crc32_ieee(&ihdr).to_be_bytes());
        // Minimal IDAT chunk so `PngDecoder::new` completes header parsing.
        let idat = b"IDAT\x78\x9c\x03\x00\x00\x00\x00\x01";
        png.extend_from_slice(&8u32.to_be_bytes());
        png.extend_from_slice(idat);
        png.extend_from_slice(&crc32_ieee(idat).to_be_bytes());
        // Empty IEND chunk
        png.extend_from_slice(&0u32.to_be_bytes());
        png.extend_from_slice(b"IEND");
        png.extend_from_slice(&crc32_ieee(b"IEND").to_be_bytes());
        png
    }

    /// Extracts the single embedded JPEG XObject `(width, height, jpeg_bytes)`
    /// from an `image_pdf` output via `lopdf`.
    fn inspect_image_pdf_xobject(pdf_bytes: &[u8]) -> (i64, i64, Vec<u8>) {
        let doc = parse_pdf(pdf_bytes);
        let pages = doc.get_pages();
        assert_eq!(pages.len(), 1, "image PDF must have exactly 1 page");

        // Verify US Letter MediaBox and no text layer.
        let page_id = *pages.values().next().unwrap();
        let page_dict = doc.get_dictionary(page_id).unwrap();
        let media_box = page_dict.get(b"MediaBox").unwrap().as_array().unwrap();
        assert_eq!(media_box.len(), 4);
        let page_text = doc.extract_text(&[1]).unwrap_or_default();
        assert!(page_text.trim().is_empty(), "image PDF must have no text layer");

        // Find the single Image XObject stream.
        let mut found = None;
        for object in doc.objects.values() {
            if let Ok(stream) = object.as_stream()
                && stream
                    .dict
                    .get(b"Subtype")
                    .ok()
                    .and_then(|o| o.as_name().ok())
                    .is_some_and(|n| n == b"Image")
            {
                let w = stream.dict.get(b"Width").unwrap().as_i64().unwrap();
                let h = stream.dict.get(b"Height").unwrap().as_i64().unwrap();
                let filter = stream.dict.get(b"Filter").unwrap().as_name().unwrap();
                assert_eq!(filter, b"DCTDecode");
                found = Some((w, h, stream.content.clone()));
            }
        }
        found.expect("image PDF must embed a DCTDecode Image XObject")
    }

    // ── Email body text extraction tests ─────────────────────────────────────

    #[test]
    fn email_body_text_strips_ignored_tags_pads_blocks_and_unescapes_entities() {
        let html = r#"<!DOCTYPE html>
        <html>
          <head>
            <style>.total { font-weight: bold; }</style>
            <script>var secret = "ignore me";</script>
          </head>
          <body>
            <!-- internal tracking comment -->
            <noscript>Enable JavaScript</noscript>
            <svg width="24" height="24"><svg><title>Logo</title><path d="M0 0"/></svg></svg>
            <svg/>
            <header><h1>Cedar Ridge Supply &amp; Hardware</h1></header>
            <section>
              <p>Order&nbsp;#4029 &mdash; Paid via Visa ending 4242</p>
              <div>Line 1<br>Line 2<br/>Line 3</div>
              <article>
                <ul>
                  <li>2x Lumber Pack &ndash; $84.50</li>
                  <li>Tax &hellip; $7.50</li>
                </ul>
                <table>
                  <tr><td>Total</td><td>: $92.00</td></tr>
                </table>
              </article>
            </section>
            <footer><a title="1 > 0">Receipt &lt;copy&gt;</a> &bull; Price < $100</footer>
          </body>
        </html>"#;

        let text = email_body_text(Some(html), Some("fallback ignored")).expect("should extract text");

        assert!(!text.contains("font-weight"), "{text}");
        assert!(!text.contains("ignore me"), "{text}");
        assert!(!text.contains("Enable JavaScript"), "{text}");
        assert!(!text.contains("Logo"), "{text}");
        assert!(!text.contains("internal tracking"), "{text}");
        assert!(!text.contains("1 > 0"), "{text}");

        assert!(text.contains("Cedar Ridge Supply & Hardware"), "{text}");
        assert!(
            text.contains("Order\u{00A0}#4029 \u{2014} Paid via Visa ending 4242"),
            "{text}"
        );
        assert!(text.contains("Line 1\nLine 2\nLine 3"), "{text}");
        assert!(text.contains("2x Lumber Pack \u{2013} $84.50"), "{text}");
        assert!(text.contains("Tax \u{2026} $7.50"), "{text}");
        assert!(text.contains("Total: $92.00"), "{text}");
        assert!(text.contains("Receipt <copy>"), "{text}");
        assert!(text.contains("Price < $100"), "{text}");
        assert!(!text.contains("\n\n\n"), "blank runs must be collapsed: {text:?}");
    }

    #[test]
    fn email_body_text_falls_back_to_plain_text_and_collapses_blanks() {
        let plain = "\r\n  \r\n  Northwind Haulage  \r\n\r\n\r\n\r\n  Invoice #9041  \r  Total: $410.00  \r\n\r\n";
        assert_eq!(
            email_body_text(None, Some(plain)),
            Some("Northwind Haulage\n\nInvoice #9041\nTotal: $410.00".into())
        );
        // Blank HTML falls back to plain text.
        assert_eq!(
            email_body_text(Some("   \n\t "), Some("Receipt $12.50")),
            Some("Receipt $12.50".into())
        );
        // Empty/whitespace or script-only HTML produces None.
        assert_eq!(email_body_text(None, None), None);
        assert_eq!(email_body_text(Some(""), Some("   \r\n  ")), None);
        assert_eq!(
            email_body_text(Some("<script>alert(1)</script><style>body{}</style>"), None),
            None
        );
    }

    #[test]
    fn email_body_text_caps_at_50000_characters_without_breaking_utf8() {
        // Multi-byte UTF-8 character 'é' repeated 60,000 times.
        let huge = "é".repeat(60_000);
        let out = email_body_text(None, Some(&huge)).expect("non-empty");
        assert_eq!(out.chars().count(), MAX_TEXT_LENGTH);
    }

    // ── Text PDF rendering & email_body_document tests ───────────────────────

    #[test]
    fn email_body_document_renders_letter_pdf_dedupes_on_text_hash_and_sanitizes_filename() {
        let received = ts(2026, 7, 15, 14, 30, 0);
        let html = "<div><h2>Payment Confirmation</h2><p>Metro Dumpster Co — $185.00</p></div>";
        let plain = "Payment Confirmation\n\nMetro Dumpster Co — $185.00";

        let from_html = email_body_document(
            Some(html),
            None,
            Some("Receipt: Metro Dumpster / #441?!"),
            Some("billing@metrodumpster.example.test"),
            Some(received),
        )
        .expect("rendered document");

        let from_plain = email_body_document(
            None,
            Some(plain),
            Some("Completely different subject"),
            Some("other@example.test"),
            None,
        )
        .expect("rendered document");

        assert_eq!(from_html.generated_from, "email_body");
        assert_eq!(from_html.filename, "Receipt Metro Dumpster  441.pdf");
        assert_eq!(from_html.sha256_of_text.len(), 64);
        assert_eq!(
            from_html.sha256_of_text, from_plain.sha256_of_text,
            "same normalized text must produce identical dedupe SHA-256"
        );
        assert_eq!(from_html.sha256_of_text, sha256_hex(from_html.text.as_bytes()));

        let (pages, extracted) = extract_pdf_text(&from_html.pdf);
        assert_eq!(pages, 1);
        assert!(extracted.contains("Receipt: Metro Dumpster / #441?!"), "{extracted}");
        assert!(
            extracted.contains("billing@metrodumpster.example.test  |  2026-07-15T14:30:00Z"),
            "{extracted}"
        );
        assert!(extracted.contains("Payment Confirmation"), "{extracted}");
        assert!(extracted.contains("Metro Dumpster Co - $185.00"), "{extracted}");
    }

    #[test]
    fn email_body_document_defaults_title_and_filename_and_caps_filename_at_80_chars() {
        let doc = email_body_document(None, Some("Paid $45.00"), None, None, None).unwrap();
        assert_eq!(doc.filename, "email-receipt.pdf");
        let (_, extracted) = extract_pdf_text(&doc.pdf);
        assert!(extracted.contains("Forwarded receipt"), "{extracted}");
        assert!(extracted.contains("Paid $45.00"), "{extracted}");

        // Punctuation-only subject falls back to email-receipt.pdf.
        assert_eq!(build_pdf_filename(Some("///:::***?")), "email-receipt.pdf");
        assert_eq!(build_pdf_filename(Some("..")), "email-receipt.pdf");

        // Long subject capped at 80 chars before .pdf.
        let long_subject = "A".repeat(120);
        let name = build_pdf_filename(Some(&long_subject));
        assert_eq!(name.len(), 84);
        assert!(name.ends_with(".pdf"));
    }

    #[test]
    fn render_text_pdf_paginates_long_bodies_and_handles_all_unicode() {
        let mut lines = Vec::new();
        for i in 1..=120 {
            lines.push(format!(
                "Line {i:03}: Cedar\u{202F}Ridge \u{201C}Supply\u{201D} \u{2014} 1\u{00A0}½ tons \u{2026} €42.50 🧾 日本語"
            ));
        }
        lines.push("https://example.test/".to_owned() + &"a".repeat(180));
        let body = lines.join("\n");

        let pdf = render_text_pdf(
            Some("Quarterly Statement \u{2013} Q3"),
            Some("ap@cedarridge.example.test"),
            Some(ts(2026, 9, 30, 9, 0, 0)),
            &body,
        );

        let (page_count, extracted) = extract_pdf_text(&pdf);
        assert!(page_count >= 2, "120 lines should paginate across >= 2 pages");
        assert!(extracted.contains("Quarterly Statement - Q3"), "{extracted}");
        assert!(extracted.contains("Line 001:"), "{extracted}");
        assert!(extracted.contains("Line 120:"), "{extracted}");
        assert!(extracted.contains("\"Supply\""), "{extracted}");
        assert!(extracted.contains("..."), "{extracted}");
    }

    // ── DOCX extraction & rendering tests (invented fixtures) ────────────────

    #[test]
    fn docx_document_reads_invented_invoice_table_renders_pdf_and_dedupes_on_text_hash() {
        let body_xml = format!(
            concat!(
                "{h1}{h2}",
                "<w:tbl>",
                "<w:tblPr><w:tblW w:w=\"9000\" w:type=\"dxa\"/></w:tblPr>",
                "<w:tr><w:trPr><w:tblHeader/></w:trPr>",
                "<w:tc><w:tcPr><w:tcW w:w=\"1800\"/></w:tcPr>{c_date}</w:tc>",
                "<w:tc>{c_desc}</w:tc>",
                "<w:tc>{c_amt}</w:tc>",
                "</w:tr>",
                "<w:tr>",
                "<w:tc>{r1_date}</w:tc>",
                "<w:tc>{r1_desc}</w:tc>",
                "<w:tc>{r1_amt}</w:tc>",
                "</w:tr>",
                "<w:tr>",
                "<w:tc>{r2_date}</w:tc>",
                "<w:tc>{r2_desc}</w:tc>",
                "<w:tc>{r2_amt}</w:tc>",
                "</w:tr>",
                "</w:tbl>",
                "{total}"
            ),
            h1 = para("INVOICE"),
            h2 = para("420 Pinecrest Ave, Portland, OR 97205"),
            c_date = para("Date"),
            c_desc = para("Service Location"),
            c_amt = para("Amount"),
            r1_date = para("2026-07-02"),
            r1_desc = para("810 Cedar Lane Roll-Off"),
            r1_amt = para("$175.00"),
            r2_date = para("2026-07-10"),
            r2_desc = para("905 Alder Way Haul"),
            r2_amt = para("$1,420.00"),
            total = para("TOTAL DUE: $1,595.00"),
        );
        let bytes = docx_from_body_xml(&body_xml);

        let doc = docx_document(
            &bytes,
            Some("invoice.docx"),
            Some("July invoice"),
            Some("billing@northwind.example.test"),
            Some(ts(2026, 7, 15, 10, 0, 0)),
        )
        .expect("readable docx");

        assert_eq!(
            doc.text,
            concat!(
                "INVOICE\n",
                "420 Pinecrest Ave, Portland, OR 97205\n",
                "Date | Service Location | Amount\n",
                "2026-07-02 | 810 Cedar Lane Roll-Off | $175.00\n",
                "2026-07-10 | 905 Alder Way Haul | $1,420.00\n",
                "TOTAL DUE: $1,595.00"
            )
        );
        assert_eq!(doc.generated_from, "docx_attachment");
        assert_eq!(doc.filename, "July invoice.pdf");

        let (pages, pdf_text) = extract_pdf_text(&doc.pdf);
        assert_eq!(pages, 1);
        assert!(pdf_text.contains("July invoice"), "{pdf_text}");
        assert!(pdf_text.contains("810 Cedar Lane Roll-Off | $175.00"), "{pdf_text}");
        assert!(pdf_text.contains("TOTAL DUE: $1,595.00"), "{pdf_text}");

        // Content-addressed: different filename and no subject yields same SHA-256.
        let other = docx_document(&bytes, Some("other-name.docx"), None, None, None).unwrap();
        assert_eq!(doc.sha256_of_text, other.sha256_of_text);
        assert_eq!(other.filename, "other-name.pdf");

        // No subject and no filename falls back to "Word invoice".
        let fallback = docx_document(&bytes, None, None, None, None).unwrap();
        assert_eq!(fallback.filename, "Word invoice.pdf");
        let (_, fb_text) = extract_pdf_text(&fallback.pdf);
        assert!(fb_text.contains("Word invoice"), "{fb_text}");
    }

    #[test]
    fn docx_document_handles_non_ascii_invalid_utf8_and_single_cell_tables() {
        // Invented non-ASCII invoice with vulgar fraction, accented characters,
        // single-cell address/header tables, and raw invalid UTF-8 bytes (0xFF, 0xFE)
        // that must be scrubbed cleanly.
        let xml_prefix = concat!(
            r#"<?xml version="1.0" encoding="UTF-8"?>"#,
            r#"<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body>"#,
            r#"<w:tbl><w:tr><w:tc>"#,
            r#"<w:p><w:r><w:t>NORTHWIND HAULING</w:t></w:r></w:p>"#,
            r#"<w:p><w:r><w:t>742 EVERGREEN BLVD</w:t></w:r></w:p>"#,
            r#"<w:p><w:r><w:t>TACOMA, WA 98402</w:t></w:r></w:p>"#,
            r#"</w:tc></w:tr></w:tbl>"#,
            r#"<w:tbl><w:tr><w:tc>"#,
            r#"<w:p><w:r><w:t>INVOICE NO: 9041</w:t></w:r></w:p>"#,
            r#"<w:p><w:r><w:t>SHIP TO:</w:t></w:r></w:p>"#,
            r#"</w:tc></w:tr></w:tbl>"#,
            r#"<w:tbl><w:tr>"#,
            r#"<w:tc><w:p><w:r><w:t>1 ½ tons — Atelier Luminé "#,
        );
        let xml_suffix = concat!(
            r#"</w:t></w:r></w:p></w:tc>"#,
            r#"<w:tc><w:p><w:r><w:t>$340.00</w:t></w:r></w:p></w:tc>"#,
            r#"</w:tr></w:tbl>"#,
            r#"</w:body></w:document>"#,
        );
        let mut raw_xml = Vec::new();
        raw_xml.extend_from_slice(xml_prefix.as_bytes());
        raw_xml.extend_from_slice(&[0xFF, 0xFE]); // invalid UTF-8 bytes
        raw_xml.extend_from_slice(xml_suffix.as_bytes());

        let bytes = build_docx_zip(&[("word/document.xml", &raw_xml)]);
        let doc = docx_document(&bytes, Some("northwind.docx"), None, None, None).expect("must scrub and render");

        let lines: Vec<&str> = doc.text.lines().collect();
        assert_eq!(lines[0], "NORTHWIND HAULING");
        assert_eq!(lines[1], "742 EVERGREEN BLVD");
        assert_eq!(lines[2], "TACOMA, WA 98402");
        assert_eq!(lines[3], "INVOICE NO: 9041");
        assert_eq!(lines[4], "SHIP TO:");
        assert!(lines[5].contains("1 ½ tons"), "{}", lines[5]);
        assert!(lines[5].contains("Atelier Luminé"), "{}", lines[5]);
        assert!(lines[5].contains('\u{FFFD}'), "invalid UTF-8 scrubbed to U+FFFD");
        assert!(lines[5].ends_with(" | $340.00"), "{}", lines[5]);

        // Must never fuse adjacent paragraphs of a single-cell table.
        assert!(!doc.text.contains("9041SHIP"));
        assert!(!doc.text.contains("HAULING742"));

        // Must still render a valid PDF without panicking.
        let (pages, pdf_text) = extract_pdf_text(&doc.pdf);
        assert_eq!(pages, 1);
        assert!(pdf_text.contains("NORTHWIND HAULING"), "{pdf_text}");
        assert!(pdf_text.contains("INVOICE NO: 9041"), "{pdf_text}");
    }

    #[test]
    fn docx_paragraph_and_line_breaks_inside_cells_match_rails_rules() {
        // 1. Multi-cell row joins paragraphs inside each cell with space and cells with " | ".
        let multi = docx_from_body_xml(&format!(
            "<w:tbl><w:tr><w:tc>{}</w:tc><w:tc>{}{}</w:tc><w:tc>{}</w:tc></w:tr></w:tbl>",
            para("07-15-26"),
            para("Order Q2026-0714 Cedar"),
            para("420 Pinecrest Ave"),
            para("$ 250.00"),
        ));
        assert_eq!(
            docx_text(&multi).unwrap(),
            "07-15-26 | Order Q2026-0714 Cedar 420 Pinecrest Ave | $ 250.00"
        );

        // 2. Lone-cell row keeps paragraphs as separate lines and ignores empty <w:p/>.
        let lone = docx_from_body_xml(&format!(
            "<w:tbl><w:tr><w:tc>{}{}<w:p/></w:tc></w:tr></w:tbl>",
            para("NORTHWIND SERVICES"),
            para("420 PINECREST AVE"),
        ));
        assert_eq!(docx_text(&lone).unwrap(), "NORTHWIND SERVICES\n420 PINECREST AVE");

        // 3. Manual line break <w:br/> treated as paragraph break.
        let manual_br = docx_from_body_xml(
            "<w:p><w:r><w:t>line one</w:t></w:r><w:r><w:br/></w:r><w:r><w:t>line two</w:t></w:r><w:r><w:br w:type=\"textWrapping\"/></w:r><w:r><w:t>line three</w:t></w:r></w:p>",
        );
        assert_eq!(docx_text(&manual_br).unwrap(), "line one\nline two\nline three");

        // 4. Empty rows are dropped.
        let empty_row = docx_from_body_xml(&format!(
            "<w:tbl><w:tr><w:tc><w:p/></w:tc><w:tc><w:p/></w:tc></w:tr><w:tr><w:tc>{}</w:tc></w:tr></w:tbl>",
            para("$2660.00"),
        ));
        assert_eq!(docx_text(&empty_row).unwrap(), "$2660.00");

        // 5. <w:tab/> becomes space and XML entities inside table cells are preserved (including < and >).
        let tabs_and_entities = docx_from_body_xml(
            "<w:p><w:r><w:t>Qty</w:t><w:tab/><w:t>5</w:t></w:r></w:p><w:tbl><w:tr><w:tc><w:p><w:r><w:t>Range &lt;10&gt; &amp; Up</w:t></w:r></w:p></w:tc><w:tc><w:p><w:r><w:t>$99.00</w:t></w:r></w:p></w:tc></w:tr></w:tbl>",
        );
        assert_eq!(
            docx_text(&tabs_and_entities).unwrap(),
            "Qty 5\nRange <10> & Up | $99.00"
        );
    }

    #[test]
    fn docx_rejects_non_zip_missing_xml_empty_and_zip_bomb_with_stable_code() {
        // Non-zip bytes
        let err = docx_text(b"this is not a zip archive").unwrap_err();
        assert_eq!(err.code(), "docx_unreadable");
        assert_eq!(err.to_string(), "Could not read the Word document");
        assert_eq!(err.kind, DocxErrorKind::InvalidArchive);

        // Zip missing word/document.xml
        let no_xml = build_docx_zip(&[("mimetype", b"x")]);
        let err = docx_text(&no_xml).unwrap_err();
        assert_eq!(err.code(), "docx_unreadable");
        assert_eq!(err.to_string(), "Could not read the Word document");
        assert_eq!(err.kind, DocxErrorKind::MissingDocumentXml);

        // Empty document XML
        let empty_doc = docx_from_body_xml("<w:p/>");
        let err = docx_text(&empty_doc).unwrap_err();
        assert_eq!(err.code(), "docx_unreadable");
        assert_eq!(err.kind, DocxErrorKind::EmptyDocument);

        // Zip bomb: 17 MiB of spaces compresses to ~17 KiB with deflate
        let bomb_payload = vec![b' '; (MAX_DOCX_XML_BYTES as usize) + 65_536];
        let bomb_zip = build_docx_zip(&[("word/document.xml", &bomb_payload)]);
        assert!(bomb_zip.len() < 100_000, "test zip bomb should compress tiny");
        let err = docx_text(&bomb_zip).unwrap_err();
        assert_eq!(err.code(), "docx_unreadable");
        assert_eq!(err.to_string(), "Could not read the Word document");
        assert_eq!(err.kind, DocxErrorKind::ArchiveTooLarge);
    }

    // ── Image-to-PDF tests ───────────────────────────────────────────────────

    #[test]
    fn image_pdf_wraps_jpeg_png_webp_and_gif_in_one_letter_page() {
        let img = DynamicImage::ImageRgb8(RgbImage::from_pixel(400, 600, image::Rgb([200, 200, 200])));

        for (fmt, ct) in [
            (ImageFormat::Jpeg, "image/jpeg"),
            (ImageFormat::Png, "image/png"),
            (ImageFormat::WebP, "image/webp"),
            (ImageFormat::Gif, "image/gif"),
        ] {
            let encoded = encode_image(&img, fmt);
            let pdf = image_pdf(&encoded, ct).unwrap_or_else(|e| panic!("failed for {ct}: {e}"));
            let (w, h, _) = inspect_image_pdf_xobject(&pdf);
            assert_eq!((w, h), (400, 600), "small {ct} must not be upscaled");
        }
    }

    #[test]
    fn image_pdf_downsizes_phone_photo_to_2400px_longest_edge() {
        let img = DynamicImage::ImageRgb8(RgbImage::from_pixel(3024, 4032, image::Rgb([200, 200, 200])));
        let jpeg = encode_image(&img, ImageFormat::Jpeg);

        let pdf = image_pdf(&jpeg, "image/jpeg").expect("phone photo to PDF");
        assert!(pdf.len() < 4 * 1024 * 1024, "PDF size must be well under 4 MB");

        let (w, h, _) = inspect_image_pdf_xobject(&pdf);
        assert_eq!(h, 2400, "longest edge should be scaled to 2400 px");
        assert_eq!(w, 1800, "aspect ratio 3:4 should be preserved");
    }

    #[test]
    fn image_pdf_flattens_transparent_png_onto_white() {
        let mut rgba = RgbaImage::new(60, 20);
        for y in 0..20 {
            for x in 0..20 {
                rgba.put_pixel(x, y, Rgba([0, 0, 0, 0])); // fully transparent -> white
            }
            for x in 20..40 {
                rgba.put_pixel(x, y, Rgba([0, 0, 0, 128])); // 50% black over white -> mid grey
            }
            for x in 40..60 {
                rgba.put_pixel(x, y, Rgba([220, 20, 20, 255])); // opaque red
            }
        }
        let png = encode_image(&DynamicImage::ImageRgba8(rgba), ImageFormat::Png);

        let pdf = image_pdf(&png, "image/png").expect("transparent PNG to PDF");
        let (w, h, embedded_jpeg) = inspect_image_pdf_xobject(&pdf);
        assert_eq!((w, h), (60, 20));

        let decoded = image::load_from_memory_with_format(&embedded_jpeg, ImageFormat::Jpeg)
            .expect("embedded stream must be valid JPEG")
            .into_rgb8();

        let white_px = decoded.get_pixel(10, 10).0;
        assert!(
            white_px[0] > 245 && white_px[1] > 245 && white_px[2] > 245,
            "transparent region must flatten to white, got {white_px:?}"
        );

        let grey_px = decoded.get_pixel(30, 10).0;
        assert!(
            (110..=145).contains(&grey_px[0]) && (110..=145).contains(&grey_px[1]) && (110..=145).contains(&grey_px[2]),
            "50% black over white must flatten to ~127 grey, got {grey_px:?}"
        );

        let red_px = decoded.get_pixel(50, 10).0;
        assert!(
            red_px[0] > 190 && red_px[1] < 50 && red_px[2] < 50,
            "opaque red must remain red, got {red_px:?}"
        );
    }

    #[test]
    fn image_pdf_auto_rotates_exif_orientation() {
        // Landscape 200x100 image: top half red, bottom half blue.
        let mut rgb = RgbImage::new(200, 100);
        for y in 0..100 {
            let color = if y < 50 {
                image::Rgb([220, 20, 20])
            } else {
                image::Rgb([20, 20, 220])
            };
            for x in 0..200 {
                rgb.put_pixel(x, y, color);
            }
        }
        let raw_jpeg = encode_image(&DynamicImage::ImageRgb8(rgb), ImageFormat::Jpeg);
        // EXIF Orientation 6 = Rotate 90° clockwise -> becomes 100x200 portrait,
        // with the former top half (red) now on the right side (x >= 50).
        let exif_jpeg = inject_jpeg_exif_orientation(&raw_jpeg, 6);

        let pdf = image_pdf(&exif_jpeg, "image/jpeg").expect("EXIF JPEG to PDF");
        let (w, h, embedded_jpeg) = inspect_image_pdf_xobject(&pdf);
        assert_eq!((w, h), (100, 200), "Orientation 6 must rotate 200x100 to 100x200");

        let decoded = image::load_from_memory_with_format(&embedded_jpeg, ImageFormat::Jpeg)
            .unwrap()
            .into_rgb8();
        let left_px = decoded.get_pixel(20, 100).0;
        let right_px = decoded.get_pixel(80, 100).0;
        assert!(
            left_px[2] > 180 && left_px[0] < 60,
            "left half should be blue after 90 CW rotation, got {left_px:?}"
        );
        assert!(
            right_px[0] > 180 && right_px[2] < 60,
            "right half should be red after 90 CW rotation, got {right_px:?}"
        );
    }

    #[test]
    fn image_pdf_checks_content_types_refuses_heic_and_blocks_decompression_bombs() {
        assert!(is_supported_image_content_type("image/jpeg"));
        assert!(is_supported_image_content_type("IMAGE/PNG; charset=binary"));
        assert!(is_supported_image_content_type("image/gif"));
        assert!(is_supported_image_content_type("image/webp"));
        assert!(!is_supported_image_content_type("application/pdf"));
        assert!(!is_supported_image_content_type("image/heic"));

        // HEIC/HEIF refused with stable code.
        let heic_err = image_pdf(b"fake-heic-bytes", "image/heic").unwrap_err();
        assert_eq!(heic_err, ImageError::HeicUnsupported);
        assert_eq!(heic_err.code(), "heic_unsupported");
        let heif_err = image_pdf(b"fake-heif-bytes", "image/heif").unwrap_err();
        assert_eq!(heif_err.code(), "heic_unsupported");

        // Unsupported MIME type refused.
        let pdf_err = image_pdf(b"%PDF-1.7", "application/pdf").unwrap_err();
        assert_eq!(pdf_err.code(), "unsupported_image_type");

        // Empty input refused.
        let empty_err = image_pdf(b"", "image/jpeg").unwrap_err();
        assert_eq!(empty_err, ImageError::Empty);
        assert_eq!(empty_err.code(), "empty_image");

        // Corrupt bytes refused.
        let corrupt_err = image_pdf(b"<html>not a png</html>", "image/png").unwrap_err();
        assert_eq!(corrupt_err.code(), "image_unreadable");

        // Decompression bomb (20,000 x 20,000 = 400 MP > 50 MP limit) rejected
        // immediately from IHDR without allocating pixel memory.
        let bomb_png = crafted_png_header(20_000, 20_000);
        let bomb_err = image_pdf(&bomb_png, "image/png").unwrap_err();
        assert_eq!(bomb_err.code(), "image_too_large");

        // Single-axis dimension bomb (35,000 x 10 > 30,000 px limit) rejected too.
        let wide_png = crafted_png_header(35_000, 10);
        let wide_err = image_pdf(&wide_png, "image/png").unwrap_err();
        assert_eq!(wide_err.code(), "image_too_large");
    }

    #[test]
    fn fit_image_on_letter_page_centers_within_18pt_margin() {
        let (x, y, w, h) = fit_image_on_letter_page(1800, 2400);
        assert!(x >= IMAGE_PDF_MARGIN_PT - 0.01);
        assert!(y >= IMAGE_PDF_MARGIN_PT - 0.01);
        assert!((x + w) <= PAGE_WIDTH - IMAGE_PDF_MARGIN_PT + 0.01);
        assert!((y + h) <= PAGE_HEIGHT - IMAGE_PDF_MARGIN_PT + 0.01);
        assert!(((x * 2.0 + w) - PAGE_WIDTH).abs() < 0.01);
        assert!(((y * 2.0 + h) - PAGE_HEIGHT).abs() < 0.01);

        // Landscape image also respects 18 pt margins and stays centered.
        let (lx, ly, lw, lh) = fit_image_on_letter_page(2400, 1200);
        assert!((lx - IMAGE_PDF_MARGIN_PT).abs() < 0.01);
        assert!((lw - (PAGE_WIDTH - 2.0 * IMAGE_PDF_MARGIN_PT)).abs() < 0.01);
        assert!(ly > IMAGE_PDF_MARGIN_PT);
        assert!(((ly * 2.0 + lh) - PAGE_HEIGHT).abs() < 0.01);
    }

    // ── Property / fuzz tests (panic freedom and invariants) ─────────────────

    proptest! {
        #[test]
        fn email_body_text_never_panics_on_malformed_html_and_obeys_invariants(
            html in prop::string::string_regex("[<>&\"'=/!a-zA-Z0-9 \t\r\n;:-]{0,400}").unwrap()
        ) {
            if let Some(out) = email_body_text(Some(&html), None) {
                prop_assert!(!out.is_empty());
                prop_assert!(out.chars().count() <= MAX_TEXT_LENGTH);
                prop_assert!(!out.contains('\r'));
                prop_assert!(!out.contains("\n\n\n"));
                prop_assert_eq!(out.trim(), out.as_str());
            }
        }

        #[test]
        fn render_text_pdf_never_panics_on_arbitrary_unicode(
            title in prop::option::of(".{0,80}"),
            sender in prop::option::of(".{0,80}"),
            body in ".{0,300}",
        ) {
            let pdf = render_text_pdf(
                title.as_deref(),
                sender.as_deref(),
                Some(ts(2026, 5, 1, 12, 0, 0)),
                &body,
            );
            prop_assert!(pdf.starts_with(b"%PDF-"));
            let parsed = lopdf::Document::load_mem(&pdf);
            prop_assert!(parsed.is_ok());
            prop_assert!(!parsed.unwrap().get_pages().is_empty());
        }

        #[test]
        fn docx_xml_parser_never_panics_on_malformed_xml(
            xml in prop::string::string_regex("[<>&\"'=/!?:a-zA-Z0-9 \t\r\n;wptrcb]{0,400}").unwrap()
        ) {
            let out = extract_text_from_docx_xml(&xml);
            prop_assert!(out.chars().count() <= MAX_TEXT_LENGTH);
        }

        #[test]
        fn build_pdf_filename_always_produces_valid_attachment_filename(
            subject in prop::option::of(".{0,200}")
        ) {
            let name = build_pdf_filename(subject.as_deref());
            prop_assert!(name.ends_with(".pdf"));
            prop_assert!(name.len() <= MAX_FILENAME_BASE_LEN + 4);
            prop_assert!(crate::attachment::validate_filename(&name).is_ok());
        }
    }

    #[test]
    fn huge_subject_and_sender_stay_on_one_title_page() {
        let subject = "Invoice ".repeat(200_000);
        let sender = "billing@northwind.example.test ".repeat(50_000);
        let pdf = render_text_pdf(Some(&subject), Some(&sender), None, "Total 12.00");
        let (pages, _) = extract_pdf_text(&pdf);
        assert_eq!(pages, 1, "title and sender line are capped");
    }
}
