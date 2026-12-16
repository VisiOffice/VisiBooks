use super::{CommandSpec, RiskTier};
use crate::permissions::Permission;

pub const COMMANDS: &[CommandSpec] = &[
    CommandSpec {
        name: "tax_rate.list",
        summary: "List the company's tax rates sorted by name, optionally filtered by side (sales or purchase). Hides archived rates by default.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","additionalProperties":false,"properties":{"side":{"type":"string","enum":["sales","purchase"],"description":"Filter to rates charged on sales (sales or both) or purchases (purchase or both)."},"include_archived":{"type":"boolean","description":"Include archived tax rates. Defaults to false."}}}"#,
    },
    CommandSpec {
        name: "tax_rate.get",
        summary: "Fetch one tax rate by id.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "tax_rate.create",
        summary: "Create a tax rate. rate_millipercent is in thousandths of a percent (1% = 1000, 8.25% = 8250, 8.875% = 8875). kind defaults to sales and recoverable defaults to false. At most one active default per side (kind=both claims both sides).",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Prepare,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["name","rate_millipercent"],"properties":{"name":{"type":"string","minLength":1,"maxLength":200},"rate_millipercent":{"type":"integer","minimum":0,"description":"Rate in thousandths of a percent (1% = 1000, 8.25% = 8250, 8.875% = 8875)."},"kind":{"type":"string","enum":["sales","purchase","both"],"description":"Which side(s) this rate is charged on. Defaults to sales."},"recoverable":{"type":"boolean","description":"Whether input tax is recoverable (VAT/GST). Only allowed on purchase or both, and requires reclaimable_account_id. Defaults to false."},"collected_account_id":{"type":["string","null"],"format":"uuid"},"reclaimable_account_id":{"type":["string","null"],"format":"uuid"},"is_default":{"type":"boolean","description":"Mark as the company default for its side(s). Defaults to false."},"source":{"type":["string","null"],"maxLength":200},"external_id":{"type":["string","null"],"maxLength":200}}}"#,
    },
    CommandSpec {
        name: "tax_rate.update",
        summary: "Update fields on an existing tax rate. Use tax_rate.archive / tax_rate.unarchive to change archive status.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Prepare,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid"},"name":{"type":"string","minLength":1,"maxLength":200},"rate_millipercent":{"type":"integer","minimum":0,"description":"Rate in thousandths of a percent (1% = 1000, 8.25% = 8250, 8.875% = 8875)."},"kind":{"type":"string","enum":["sales","purchase","both"]},"recoverable":{"type":"boolean"},"collected_account_id":{"type":["string","null"],"format":"uuid"},"reclaimable_account_id":{"type":["string","null"],"format":"uuid"},"is_default":{"type":"boolean"},"source":{"type":["string","null"],"maxLength":200},"external_id":{"type":["string","null"],"maxLength":200}}}"#,
    },
    CommandSpec {
        name: "tax_rate.archive",
        summary: "Archive a tax rate so it is hidden from default lists. Clears is_default if set.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Prepare,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "tax_rate.unarchive",
        summary: "Restore an archived tax rate to active status.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Prepare,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid"}}}"#,
    },
];
