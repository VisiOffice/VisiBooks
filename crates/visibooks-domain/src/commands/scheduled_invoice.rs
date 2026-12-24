use super::{CommandSpec, RiskTier};
use crate::permissions::Permission;

pub const COMMANDS: &[CommandSpec] = &[
    CommandSpec {
        name: "scheduled_invoice.list",
        summary: "List scheduled invoices ordered by scheduled_date, optionally filtered by billing_plan_id and status.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","additionalProperties":false,"properties":{"billing_plan_id":{"type":"string","format":"uuid"},"status":{"type":"string","enum":["pending","posted","skipped","skipped_while_paused","failed"]}}}"#,
    },
    CommandSpec {
        name: "scheduled_invoice.post",
        summary: "Post one pending scheduled invoice on an active billing plan: locks the row, creates and posts a one-line invoice through the standard invoice posting path (auto-sending if enabled on the plan), links the invoice, and emits scheduled_invoice_posted. If posting fails, rolls back the draft and marks the scheduled invoice failed with the reason. Person sign-off required.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Post,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid"},"billing_plan_id":{"type":"string","format":"uuid","description":"Optional plan ID guard; returns not_found if the scheduled invoice belongs to a different plan."}}}"#,
    },
    CommandSpec {
        name: "scheduled_invoice.skip",
        summary: "Mark a pending scheduled invoice as skipped. Refused if the scheduled invoice is not pending.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Prepare,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid"},"billing_plan_id":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "scheduled_invoice.delete",
        summary: "Permanently delete a pending scheduled invoice. Refused if the scheduled invoice is not pending. Person sign-off and confirmation required.",
        tier: RiskTier::Confirmed,
        person_only: true,
        permission: Permission::Prepare,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid"},"billing_plan_id":{"type":"string","format":"uuid"}}}"#,
    },
];
