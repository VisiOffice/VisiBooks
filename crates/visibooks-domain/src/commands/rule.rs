use super::{CommandSpec, RiskTier};
use crate::permissions::Permission;

pub const COMMANDS: &[CommandSpec] = &[
    CommandSpec {
        name: "rule.list",
        summary: "List categorization rules newest first, optionally filtered by active, auto_apply, rule_action, or feed_account_id.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","additionalProperties":false,"properties":{"active":{"type":"boolean"},"auto_apply":{"type":"boolean"},"rule_action":{"type":"string","enum":["categorize","ignore"]},"feed_account_id":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "rule.get",
        summary: "Fetch one categorization rule by ID along with its immutable content-addressed rule versions (newest first).",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "rule.create",
        summary: "Create a categorization rule (categorize or ignore) and capture immutable rule version 1. Person sign-off required.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Post,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["name","description_pattern"],"properties":{"name":{"type":"string","minLength":1,"maxLength":120},"description_pattern":{"type":"string","minLength":1,"maxLength":120,"description":"Case-insensitive literal substring to match against transaction description."},"rule_action":{"type":"string","enum":["categorize","ignore"],"default":"categorize"},"amount_match":{"type":"string","enum":["any","equals","between"],"default":"any"},"amount_value_cents":{"type":["integer","null"],"minimum":0,"description":"Required for equals; inclusive lower bound for between (compared against |amount_cents|)."},"amount_max_cents":{"type":["integer","null"],"minimum":0,"description":"Inclusive upper bound for between (compared against |amount_cents|)."},"category_account_id":{"type":["string","null"],"format":"uuid","description":"Required when rule_action is categorize; must be null/omitted when rule_action is ignore."},"feed_account_id":{"type":["string","null"],"format":"uuid"},"contact_id":{"type":["string","null"],"format":"uuid"},"segments":{"type":"array","items":{"type":"object","additionalProperties":false,"required":["segment_type_id","segment_id"],"properties":{"segment_type_id":{"type":"string","format":"uuid"},"segment_id":{"type":"string","format":"uuid"}}}},"active":{"type":"boolean","default":true},"auto_apply":{"type":"boolean","default":false}}}"#,
    },
    CommandSpec {
        name: "rule.update",
        summary: "Update a categorization rule. Captures a new immutable rule version only when the canonical definition digest changes. Person sign-off required.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Post,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid"},"name":{"type":"string","minLength":1,"maxLength":120},"description_pattern":{"type":"string","minLength":1,"maxLength":120},"rule_action":{"type":"string","enum":["categorize","ignore"]},"amount_match":{"type":"string","enum":["any","equals","between"]},"amount_value_cents":{"type":["integer","null"],"minimum":0},"amount_max_cents":{"type":["integer","null"],"minimum":0},"category_account_id":{"type":["string","null"],"format":"uuid"},"feed_account_id":{"type":["string","null"],"format":"uuid"},"contact_id":{"type":["string","null"],"format":"uuid"},"segments":{"type":"array","items":{"type":"object","additionalProperties":false,"required":["segment_type_id","segment_id"],"properties":{"segment_type_id":{"type":"string","format":"uuid"},"segment_id":{"type":"string","format":"uuid"}}}},"active":{"type":"boolean"},"auto_apply":{"type":"boolean"}}}"#,
    },
    CommandSpec {
        name: "rule.deactivate",
        summary: "Deactivate a categorization rule (sets active=false and auto_apply=false) while preserving history and versions. Person sign-off required.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Post,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "rule.preview",
        summary: "Preview pending imported bank transactions matching a categorization rule: returns total count and up to 50 newest matching pending rows.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "rule.apply",
        summary: "Apply a categorization rule oldest-first to matching pending bank transactions, recording rule-version lineage per row and incrementing applied_count. Person sign-off required.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Post,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid"},"exclude_ids":{"type":"array","items":{"type":"string","format":"uuid"},"description":"Optional pending transaction IDs to skip (e.g. rows held for transfers or loans)."},"only_ids":{"type":"array","items":{"type":"string","format":"uuid"},"description":"Optional allow-list of pending transaction IDs to consider."}}}"#,
    },
];
