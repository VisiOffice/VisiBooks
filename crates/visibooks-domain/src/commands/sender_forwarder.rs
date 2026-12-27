use super::{CommandSpec, NO_INPUT, RiskTier};
use crate::permissions::Permission;

pub const COMMANDS: &[CommandSpec] = &[
    CommandSpec {
        name: "sender_forwarder.list",
        summary: "List the company's configured and auto-marked sender forwarder email addresses. Forwarders never resolve to a single vendor.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Admin,
        input_schema: NO_INPUT,
    },
    CommandSpec {
        name: "sender_forwarder.add",
        summary: "Mark an email address as a company forwarder so inbound documents from it never resolve to a single vendor.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["address"],"properties":{"address":{"type":"string","minLength":1,"maxLength":512,"description":"Email address or From header to mark as a forwarder."},"note":{"type":["string","null"],"maxLength":500,"description":"Optional note explaining who or what this forwarder is."}}}"#,
    },
    CommandSpec {
        name: "sender_forwarder.remove",
        summary: "Remove an email address from the company's sender forwarder list.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["address"],"properties":{"address":{"type":"string","minLength":1,"maxLength":512,"description":"Email address or From header to remove from the forwarder list."}}}"#,
    },
];
