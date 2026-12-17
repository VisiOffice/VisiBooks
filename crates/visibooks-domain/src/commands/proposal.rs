use super::{CommandSpec, RiskTier};
use crate::permissions::Permission;

pub const COMMANDS: &[CommandSpec] = &[
    CommandSpec {
        name: "proposal.create",
        summary: "Queue an agent proposal (journal_entry, reversal, closing_entry, categorization, automation, transfer_link, or invoice_post) for human review. Validates the payload and stores a computed preview; nothing posts or activates until approved by a person.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Prepare,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["kind","rationale","payload"],"properties":{"kind":{"type":"string","enum":["journal_entry","reversal","closing_entry","categorization","automation","transfer_link","invoice_post"]},"title":{"type":["string","null"],"description":"Optional short summary for review screens. Whitespace is collapsed and titles longer than 120 characters are trimmed, not rejected."},"rationale":{"type":"string","minLength":10,"maxLength":2000,"description":"Required explanation for the human reviewer (10-2000 characters after trimming)."},"payload":{"type":"object","description":"Kind-specific payload. For journal_entry: journal.create input (entry_type standard|adjusting). For reversal: {journal_entry_id}. For closing_entry: {close_date, entry_date?, memo?, splits: [{account_id|account_number, percent}]}. For categorization: {items: [{transaction_id, account_id|account_number, memo?, contact_id?}]} (1-200 pending bank transactions; preview/dry-run returns per-item results[] with ok: true + would_post or ok: false + code/error, while commit requires every item to pass). For automation: {name, description_pattern, rule_action?, category_account_id|category_account_number?, feed_account_id?, contact_id?, amount_match?, amount_value_cents?, amount_max_cents?}. For transfer_link: {left_transaction_id, right_transaction_id}. For invoice_post: {invoice_id}."}}}"#,
    },
    CommandSpec {
        name: "proposal.list",
        summary: "List agent proposals newest first, optionally filtered by status and capped.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","additionalProperties":false,"properties":{"status":{"type":"string","enum":["pending","approved","rejected","failed"]},"limit":{"type":"integer","minimum":1,"maximum":100}}}"#,
    },
    CommandSpec {
        name: "proposal.get",
        summary: "Fetch one agent proposal of any status by id.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "proposal.approve",
        summary: "Approve a pending proposal and execute its stored payload atomically as the approving person. Person sign-off with posting permission required.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Post,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "proposal.reject",
        summary: "Reject a pending proposal with an optional reason. Records the reviewer and posts nothing. Person sign-off with posting permission required.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Post,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid"},"reason":{"type":["string","null"],"maxLength":2000}}}"#,
    },
];
