use super::{CommandSpec, RiskTier};
use crate::permissions::Permission;

pub const COMMANDS: &[CommandSpec] = &[
    CommandSpec {
        name: "journal.list",
        summary: "List journal entries newest first, optionally filtered by status, date range, or account.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","additionalProperties":false,"properties":{"status":{"type":"string","enum":["draft","posted","reversed"]},"from":{"type":"string","format":"date"},"to":{"type":"string","format":"date"},"account_id":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "journal.get",
        summary: "Fetch one journal entry with its lines, provenance, and up to 50 related events.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "journal.create",
        summary: "Create a balanced draft journal entry. Status is always draft and source is always manual; auto-creates an open calendar-month period when period_id is omitted.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Prepare,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["entry_date","lines"],"properties":{"entry_date":{"type":"string","format":"date"},"period_id":{"type":"string","format":"uuid"},"memo":{"type":["string","null"]},"entry_type":{"type":"string","enum":["standard","adjusting"]},"contact_id":{"type":["string","null"],"format":"uuid"},"lines":{"type":"array","minItems":2,"items":{"type":"object","additionalProperties":false,"required":["account_id","side","amount"],"properties":{"account_id":{"type":"string","format":"uuid"},"side":{"type":"string","enum":["debit","credit"]},"amount":{"type":"integer","minimum":1,"description":"Positive amount in integer cents."},"memo":{"type":["string","null"]},"position":{"type":"integer"}}}}}}"#,
    },
    CommandSpec {
        name: "journal.update",
        summary: "Update a draft journal entry. Supports optimistic concurrency via expected_edit_version.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Prepare,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid"},"expected_edit_version":{"type":"string","minLength":1},"period_id":{"type":"string","format":"uuid"},"entry_date":{"type":"string","format":"date"},"memo":{"type":["string","null"]},"entry_type":{"type":"string","enum":["standard","adjusting"]},"lines":{"type":"array","minItems":2,"items":{"type":"object","additionalProperties":false,"required":["account_id","side","amount"],"properties":{"account_id":{"type":"string","format":"uuid"},"side":{"type":"string","enum":["debit","credit"]},"amount":{"type":"integer","minimum":1,"description":"Positive amount in integer cents."},"memo":{"type":["string","null"]},"position":{"type":"integer"}}}}}}"#,
    },
    CommandSpec {
        name: "journal.delete",
        summary: "Delete a draft journal entry. Supports optimistic concurrency via expected_edit_version.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Prepare,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid"},"expected_edit_version":{"type":"string","minLength":1}}}"#,
    },
    CommandSpec {
        name: "journal.post",
        summary: "Post a balanced draft journal entry to the ledger. Person sign-off required; supports expected_edit_version.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Post,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid"},"expected_edit_version":{"type":"string","minLength":1}}}"#,
    },
    CommandSpec {
        name: "journal.duplicate",
        summary: "Duplicate an existing journal entry into a new manual draft in the same period and date.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Prepare,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "journal.set_contact",
        summary: "Set or clear the contact_id on any journal entry, posted or not.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Post,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id","contact_id"],"properties":{"id":{"type":"string","format":"uuid"},"contact_id":{"type":["string","null"],"format":"uuid"}}}"#,
    },
];
