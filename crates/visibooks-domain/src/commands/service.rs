use super::{CommandSpec, RiskTier};
use crate::permissions::Permission;

pub const COMMANDS: &[CommandSpec] = &[
    CommandSpec {
        name: "service.list",
        summary: "List the company's catalog services sorted by name (active by default), optionally including archived services or filtering by name.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","additionalProperties":false,"properties":{"include_archived":{"type":"boolean","description":"Include archived services. Defaults to false."},"query":{"type":"string","description":"Case-insensitive substring search on service name."}}}"#,
    },
    CommandSpec {
        name: "service.get",
        summary: "Fetch one catalog service by id.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "service.create",
        summary: "Create a catalog service with a company-unique name (case-insensitive) and optional default price, revenue account, and tax rate.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Prepare,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["name"],"properties":{"name":{"type":"string","minLength":1,"maxLength":200},"description":{"type":["string","null"],"maxLength":4000},"default_unit_price_cents":{"type":["integer","null"],"minimum":0,"description":"Default unit price in integer cents (>= 0)."},"revenue_account_id":{"type":["string","null"],"format":"uuid","description":"Must reference a revenue account in this company."},"default_tax_rate_id":{"type":["string","null"],"format":"uuid"},"source":{"type":["string","null"],"maxLength":200},"external_id":{"type":["string","null"],"maxLength":200}}}"#,
    },
    CommandSpec {
        name: "service.update",
        summary: "Update fields on an existing catalog service. Use service.archive / service.unarchive to change archive status.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Prepare,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid"},"name":{"type":"string","minLength":1,"maxLength":200},"description":{"type":["string","null"],"maxLength":4000},"default_unit_price_cents":{"type":["integer","null"],"minimum":0,"description":"Default unit price in integer cents (>= 0)."},"revenue_account_id":{"type":["string","null"],"format":"uuid","description":"Must reference a revenue account in this company."},"default_tax_rate_id":{"type":["string","null"],"format":"uuid"},"source":{"type":["string","null"],"maxLength":200},"external_id":{"type":["string","null"],"maxLength":200}}}"#,
    },
    CommandSpec {
        name: "service.archive",
        summary: "Archive a catalog service so it is hidden from default lists.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Prepare,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "service.unarchive",
        summary: "Restore an archived catalog service to active status.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Prepare,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid"}}}"#,
    },
];
