use super::{CommandSpec, RiskTier};
use crate::permissions::Permission;

pub const COMMANDS: &[CommandSpec] = &[
    CommandSpec {
        name: "period.list",
        summary: "List the company's accounting periods ordered by start_date.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","additionalProperties":false,"properties":{"status":{"type":"string","enum":["open","closed"]}}}"#,
    },
    CommandSpec {
        name: "period.get",
        summary: "Get one accounting period by id.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "period.create",
        summary: "Create a new open accounting period. Dates may not overlap any existing period.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Control,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["name","start_date","end_date"],"properties":{"name":{"type":"string","minLength":1,"maxLength":200},"start_date":{"type":"string","format":"date"},"end_date":{"type":"string","format":"date"}}}"#,
    },
    CommandSpec {
        name: "period.update",
        summary: "Update a period's name or dates. Date changes are refused on closed periods.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Control,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid"},"name":{"type":"string","minLength":1,"maxLength":200},"start_date":{"type":"string","format":"date"},"end_date":{"type":"string","format":"date"}}}"#,
    },
    CommandSpec {
        name: "period.delete",
        summary: "Delete an open accounting period that has no referencing ledger records.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Control,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "period.close",
        summary: "Close an open accounting period after all close gates pass, blocking further postings into it.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Control,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "period.reopen_impact",
        summary: "Inspect what reopening a closed period will affect: reconciliations to invalidate and later closed periods.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "period.reopen",
        summary: "Reopen a closed accounting period so entries can post into it again.",
        tier: RiskTier::Confirmed,
        person_only: true,
        permission: Permission::Control,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid"}}}"#,
    },
];
