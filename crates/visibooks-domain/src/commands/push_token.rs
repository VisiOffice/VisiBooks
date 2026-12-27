use super::{CommandSpec, NO_INPUT, RiskTier};
use crate::permissions::Permission;

pub const COMMANDS: &[CommandSpec] = &[
    CommandSpec {
        name: "push_token.list",
        summary: "List the signed-in person's registered mobile push tokens (signed-in person only; agent keys refused).",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: NO_INPUT,
    },
    CommandSpec {
        name: "push_token.register",
        summary: "Register or update an Expo mobile push token for the signed-in person (agent keys refused).",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["token"],"properties":{"token":{"type":"string","description":"Expo push token (ExponentPushToken[...] or ExpoPushToken[...])."},"platform":{"type":"string","enum":["ios","android","web"]},"device_name":{"type":"string","maxLength":120}}}"#,
    },
    CommandSpec {
        name: "push_token.remove",
        summary: "Remove one of the signed-in person's registered mobile push tokens by id or token (agent keys refused).",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","additionalProperties":false,"properties":{"id":{"type":"string","format":"uuid"},"token":{"type":"string"}}}"#,
    },
];
