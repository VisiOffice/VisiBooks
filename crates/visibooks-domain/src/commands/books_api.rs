use super::{CommandSpec, RiskTier};
use crate::permissions::Permission;

/// Machine-API commands backing the public v1 HTTP API (`/api/v1/books/...`)
/// for ledger-posting actions (`post_invoice`, `void_invoice`, `void_payment`)
/// that remain `person_only: true` on the human/MCP `invoice.*` and `payment.*`
/// commands. Hidden from MCP `tools/list` and `tools/call` (like `payvy.*`),
/// and gated by editor-role enforcement on the API key's creator.
pub const COMMANDS: &[CommandSpec] = &[
    CommandSpec {
        name: "books_api.post_invoice",
        summary: "Post a draft customer invoice via the public v1 API (requires post scope and editor role on the API key's creator).",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Post,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "books_api.void_invoice",
        summary: "Void a posted customer invoice via the public v1 API, reversing its journal entry and clearing balance due (requires post scope and editor role on the API key's creator).",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Post,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "books_api.void_payment",
        summary: "Void a customer payment via the public v1 API, voiding active applications and reversing any posted clearing journal entry (requires post scope and editor role on the API key's creator).",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Post,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid"}}}"#,
    },
];
