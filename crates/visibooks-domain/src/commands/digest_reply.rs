use crate::commands::{CommandSpec, RiskTier};
use crate::permissions::Permission;

pub const COMMANDS: &[CommandSpec] = &[CommandSpec {
    name: "digest_reply.receive",
    summary: "System command wrapper around digest_reply::receive for processing an inbound reply to a daily digest email.",
    tier: RiskTier::Routine,
    person_only: false,
    permission: Permission::Admin,
    input_schema: r#"{"type":"object","additionalProperties":false,"required":["reply_token","envelope_from"],"properties":{"reply_token":{"type":"string","minLength":1},"envelope_from":{"type":"string","minLength":1},"header_from":{"type":["string","null"]},"sender_auth":{"type":["string","null"]},"subject":{"type":["string","null"]},"auto_submitted":{"type":["string","null"]},"text_body":{"type":["string","null"]},"html_body":{"type":["string","null"]}}}"#,
}];
