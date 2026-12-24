use super::{CommandSpec, NO_INPUT, RiskTier};
use crate::permissions::Permission;

pub const COMMANDS: &[CommandSpec] = &[
    CommandSpec {
        name: "reminder_policy.list",
        summary: "List the company's invoice reminder policies newest first with step counts.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: NO_INPUT,
    },
    CommandSpec {
        name: "reminder_policy.get",
        summary: "Fetch one invoice reminder policy with its ordered steps.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "reminder_policy.create",
        summary: "Create an invoice reminder policy with optional nested steps. Enforces at most one default policy per company and unique step positions within the policy.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Prepare,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["name"],"properties":{"name":{"type":"string","minLength":1,"maxLength":200},"is_default":{"type":"boolean","description":"Whether this is the company's default reminder policy (at most one per company). Defaults to false."},"active":{"type":"boolean","description":"Whether this policy schedules reminders on posting. Defaults to true."},"steps":{"type":"array","maxItems":50,"items":{"type":"object","additionalProperties":false,"required":["position","offset_days","subject_template"],"properties":{"position":{"type":"integer","minimum":0},"offset_days":{"type":"integer","minimum":-3650,"maximum":3650,"description":"Days relative to invoice due date (negative = before due, 0 = due date, positive = overdue)."},"severity":{"type":"string","enum":["friendly","firm","urgent","final_notice"],"description":"Defaults to friendly."},"subject_template":{"type":"string","minLength":1,"maxLength":500},"body_template":{"type":["string","null"],"maxLength":10000}}}}}}"#,
    },
    CommandSpec {
        name: "reminder_policy.update",
        summary: "Update an invoice reminder policy and optionally replace or edit its steps (preserving step IDs when supplied so existing invoice reminders stay linked).",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Prepare,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid"},"name":{"type":"string","minLength":1,"maxLength":200},"is_default":{"type":"boolean"},"active":{"type":"boolean"},"steps":{"type":"array","maxItems":50,"items":{"type":"object","additionalProperties":false,"required":["position","offset_days","subject_template"],"properties":{"id":{"type":["string","null"],"format":"uuid","description":"Existing step ID to update in place; omit to create a new step."},"position":{"type":"integer","minimum":0},"offset_days":{"type":"integer","minimum":-3650,"maximum":3650},"severity":{"type":"string","enum":["friendly","firm","urgent","final_notice"]},"subject_template":{"type":"string","minLength":1,"maxLength":500},"body_template":{"type":["string","null"],"maxLength":10000}}}}}}"#,
    },
    CommandSpec {
        name: "reminder_policy.delete",
        summary: "Permanently delete a reminder policy and its steps. Refuses if the policy is assigned to any invoice or if any step has invoice reminders. Person sign-off and confirmation required.",
        tier: RiskTier::Confirmed,
        person_only: true,
        permission: Permission::Prepare,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid"}}}"#,
    },
];
