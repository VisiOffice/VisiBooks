//! SEAM(#103): Rendering `.docx` attachments and HTML/text email bodies to PDF.
//!
//! Issue #103 is building the real renderers in parallel. Until it lands, both
//! entry points return `None`, causing `inbox.ingest` to refuse `.docx`
//! attachments and body-only messages with the issue's HTTP 422 errors.

use chrono::{DateTime, Utc};

/// PDF document rendered from a `.docx` attachment or HTML/text email body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderedDocument {
    pub pdf: Vec<u8>,
    pub filename: String,
    pub sha256_of_text: String,
    pub generated_from: String,
    pub source_text: String,
}

/// SEAM(#103): Read a Word `.docx` attachment and render it to PDF.
///
/// Expected return when implemented in #103:
/// `Some(RenderedDocument { pdf, filename, sha256_of_text, generated_from: "docx_attachment", source_text })`
/// or `None` if the Word file cannot be read.
pub fn docx_document(
    _bytes: &[u8],
    _subject: Option<&str>,
    _sender: Option<&str>,
    _received_at: Option<DateTime<Utc>>,
) -> Option<RenderedDocument> {
    // SEAM(#103): replaced by the real .docx reader/renderer from #103.
    None
}

/// SEAM(#103): Render an HTML and/or plain-text email body to PDF.
///
/// Expected return when implemented in #103:
/// `Some(RenderedDocument { pdf, filename, sha256_of_text, generated_from: "email_body", source_text })`
/// or `None` if neither HTML nor text body is usable.
pub fn email_body_document(
    _html: Option<&str>,
    _text: Option<&str>,
    _subject: Option<&str>,
    _sender: Option<&str>,
    _received_at: Option<DateTime<Utc>>,
) -> Option<RenderedDocument> {
    // SEAM(#103): replaced by the real email-body PDF renderer from #103.
    None
}
