use super::{CommandSpec, NO_INPUT, RiskTier};
use crate::permissions::Permission;

pub const COMMANDS: &[CommandSpec] = &[
    CommandSpec {
        name: "company.get",
        summary: "The company: name, fiscal year start, base currency and your access.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: NO_INPUT,
    },
    CommandSpec {
        name: "company.rename",
        summary: "Rename the company.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["name"],"properties":{"name":{"type":"string","minLength":1,"maxLength":200}}}"#,
    },
    CommandSpec {
        name: "event.list",
        summary: "The company's event log (audit trail), newest first. Page with before_id.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","additionalProperties":false,"properties":{"before_id":{"type":"integer","minimum":1},"limit":{"type":"integer","minimum":1,"maximum":200},"entity_id":{"type":"string","format":"uuid"}}}"#,
    },
];
