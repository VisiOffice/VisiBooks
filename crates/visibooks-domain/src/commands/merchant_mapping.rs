use super::{CommandSpec, RiskTier};
use crate::permissions::Permission;

pub const COMMANDS: &[CommandSpec] = &[
    CommandSpec {
        name: "merchant_mapping.list",
        summary: "List the company's merchant memory mappings ordered by use_count descending, then last_used_at descending.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: super::NO_INPUT,
    },
    CommandSpec {
        name: "merchant_mapping.get",
        summary: "Fetch one merchant mapping by id.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "merchant_mapping.create",
        summary: "Create a merchant memory mapping for a normalized_merchant_name with optional contact_id and default_account_id.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Prepare,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["normalized_merchant_name"],"properties":{"normalized_merchant_name":{"type":"string","minLength":1,"maxLength":255},"contact_id":{"type":["string","null"],"format":"uuid"},"default_account_id":{"type":["string","null"],"format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "merchant_mapping.update",
        summary: "Update normalized_merchant_name, contact_id, or default_account_id on an existing merchant mapping.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Prepare,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid"},"normalized_merchant_name":{"type":"string","minLength":1,"maxLength":255},"contact_id":{"type":["string","null"],"format":"uuid"},"default_account_id":{"type":["string","null"],"format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "merchant_mapping.delete",
        summary: "Delete a merchant memory mapping by id.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Prepare,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "bank_transaction.suggest",
        summary: "Suggest up to 5 contact/account pairings for an imported bank transaction from exact merchant memory mappings, active categorization rules with a contact, and fuzzy mappings, with the top auto_prefill decision.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid"}}}"#,
    },
];
