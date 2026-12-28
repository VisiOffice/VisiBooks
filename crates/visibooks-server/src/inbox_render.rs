//! Rendering `.docx` attachments and HTML/text email bodies to PDF for the
//! email ingest webhook (#100).
//!
//! Thin adapter over the pure renderers in `visibooks_domain::inbox_render`
//! (#103), converting their result into the shape `inbox.ingest` stores.

use chrono::{DateTime, Utc};
use visibooks_domain::inbox_render as render;

/// PDF document rendered from a `.docx` attachment or HTML/text email body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderedDocument {
    pub pdf: Vec<u8>,
    pub filename: String,
    pub sha256_of_text: String,
    pub generated_from: String,
    pub source_text: String,
}

impl From<render::RenderedDocument> for RenderedDocument {
    fn from(doc: render::RenderedDocument) -> Self {
        Self {
            pdf: doc.pdf,
            filename: doc.filename,
            sha256_of_text: doc.sha256_of_text,
            generated_from: doc.generated_from.to_owned(),
            source_text: doc.text,
        }
    }
}

/// Reads a Word `.docx` attachment and renders its text to PDF.
///
/// `None` when the Word file cannot be read (`inbox.ingest` answers 422).
pub fn docx_document(
    bytes: &[u8],
    filename: Option<&str>,
    subject: Option<&str>,
    sender: Option<&str>,
    received_at: Option<DateTime<Utc>>,
) -> Option<RenderedDocument> {
    render::docx_document(bytes, filename, subject, sender, received_at)
        .ok()
        .map(RenderedDocument::from)
}

/// Renders an HTML and/or plain-text email body to PDF.
///
/// `None` when neither body has usable text (`inbox.ingest` answers 422).
pub fn email_body_document(
    html: Option<&str>,
    text: Option<&str>,
    subject: Option<&str>,
    sender: Option<&str>,
    received_at: Option<DateTime<Utc>>,
) -> Option<RenderedDocument> {
    render::email_body_document(html, text, subject, sender, received_at).map(RenderedDocument::from)
}

/// Converts an image attachment to a one-page Letter PDF (used for images
/// classified as bills before they are handed to Payvy). `None` when the image
/// cannot be decoded or exceeds the size limits; the caller keeps the original.
pub fn image_pdf(bytes: &[u8], content_type: &str) -> Option<Vec<u8>> {
    render::image_pdf(bytes, content_type).ok()
}
