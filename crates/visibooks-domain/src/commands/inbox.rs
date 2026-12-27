use super::{CommandSpec, RiskTier};
use crate::permissions::Permission;

pub const COMMANDS: &[CommandSpec] = &[CommandSpec {
    name: "inbox.ingest",
    summary: "System-only inbound email ingestion command invoked by POST /webhooks/books/email_ingest/{token}. Persists per-message Payvy routing decisions, filters own sending domains, validates and classifies attachments, and creates receipt documents or Payvy bill-review hand-offs.",
    tier: RiskTier::Routine,
    person_only: false,
    permission: Permission::Admin,
    input_schema: r#"{"type":"object","additionalProperties":false,"properties":{"route_only":{"type":"boolean"},"email_from":{"type":["string","null"]},"email_subject":{"type":["string","null"]},"email_received_at":{"type":["string","null"],"format":"date-time"},"email_headers":{"type":"object"},"filename":{"type":["string","null"]},"html_body":{"type":["string","null"]},"text_body":{"type":["string","null"]},"dropped_attachments":{"type":"array"},"file":{"type":["object","null"],"additionalProperties":false,"required":["content_base64"],"properties":{"filename":{"type":["string","null"]},"content_type":{"type":["string","null"]},"content_base64":{"type":"string"}}}}}"#,
}];
