use super::{CommandSpec, NO_INPUT, RiskTier};
use crate::permissions::Permission;

pub const COMMANDS: &[CommandSpec] = &[
    CommandSpec {
        name: "grant.list",
        summary: "People with access to this company and their roles.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Admin,
        input_schema: NO_INPUT,
    },
    CommandSpec {
        name: "grant.set",
        summary: "Grant a person a role on this company, or change their existing role.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["person_id","role"],"properties":{"person_id":{"type":"string","format":"uuid"},"role":{"type":"string","enum":["viewer","accountant","admin","owner"]}}}"#,
    },
    CommandSpec {
        name: "grant.remove",
        summary: "Remove a person's access to this company. Refuses removing the last owner.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["person_id"],"properties":{"person_id":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "agent_key.list",
        summary: "List this company's agent keys without returning key secrets.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","additionalProperties":false,"properties":{"include_revoked":{"type":"boolean"}}}"#,
    },
    CommandSpec {
        name: "agent_key.create",
        summary: "Create an agent API key for this company. The raw key is returned once.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["name","scopes"],"properties":{"name":{"type":"string","minLength":1,"maxLength":120},"scopes":{"type":"array","minItems":1,"items":{"type":"string","enum":["read","prepare","post"]}}}}"#,
    },
    CommandSpec {
        name: "agent_key.revoke",
        summary: "Revoke an agent API key for this company.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["key_id"],"properties":{"key_id":{"type":"string","format":"uuid"}}}"#,
    },
];
