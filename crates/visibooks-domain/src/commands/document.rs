use super::{CommandSpec, RiskTier};
use crate::permissions::Permission;

pub const COMMANDS: &[CommandSpec] = &[CommandSpec {
    name: "document.classify",
    summary: "Run the deterministic inbox document classifier (deterministic_v2) on envelope metadata and optional first-page text to classify a document as bill, receipt, or unknown with scores and signals.",
    tier: RiskTier::Read,
    person_only: false,
    permission: Permission::Read,
    input_schema: r#"{"type":"object","additionalProperties":false,"properties":{"filename":{"type":["string","null"],"description":"Attachment or uploaded file name."},"content_type":{"type":["string","null"],"description":"MIME content type (e.g. application/pdf, image/png)."},"subject":{"type":["string","null"],"description":"Optional email subject line."},"sender":{"type":["string","null"],"description":"Optional email From header or sender address."},"body_text":{"type":["string","null"],"description":"Optional email body text."},"first_page_text":{"type":["string","null"],"description":"Optional extracted text of the document's first page."}}}"#,
}];
