use super::{CommandSpec, RiskTier};
use crate::permissions::Permission;

pub const COMMANDS: &[CommandSpec] = &[
    CommandSpec {
        name: "contact.list",
        summary: "List the company's contacts sorted by name, optionally filtered by type, archive status, or search query on name/email. Never returns tax_id.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","additionalProperties":false,"properties":{"type":{"type":"string","enum":["customer","vendor","both"]},"include_archived":{"type":"boolean","description":"Include archived contacts. Defaults to false."},"query":{"type":"string","description":"Case-insensitive substring search on contact name or email."}}}"#,
    },
    CommandSpec {
        name: "contact.get",
        summary: "Fetch one contact by id with masked tax_id (last 4 only) and a summary of posted journal lines tagged to the contact.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "contact.create",
        summary: "Create a customer, vendor, or dual-sided contact. Requires contact_type explicitly (no default).",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Prepare,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["name","contact_type"],"properties":{"name":{"type":"string","minLength":1,"maxLength":200},"contact_type":{"type":"string","enum":["customer","vendor","both"]},"email":{"type":["string","null"],"maxLength":254},"email_recipients":{"type":"array","items":{"type":"string","maxLength":254}},"phone":{"type":["string","null"],"maxLength":64},"billing_address":{"type":["object","null"]},"tax_id":{"type":["string","null"],"maxLength":64},"is_1099_eligible":{"type":"boolean"},"default_expense_account_id":{"type":["string","null"],"format":"uuid"},"source":{"type":["string","null"],"maxLength":200},"external_id":{"type":["string","null"],"maxLength":200}}}"#,
    },
    CommandSpec {
        name: "contact.update",
        summary: "Update fields on an existing contact. Use contact.archive / contact.unarchive to change archive status.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Prepare,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid"},"name":{"type":"string","minLength":1,"maxLength":200},"contact_type":{"type":"string","enum":["customer","vendor","both"]},"email":{"type":["string","null"],"maxLength":254},"email_recipients":{"type":"array","items":{"type":"string","maxLength":254}},"phone":{"type":["string","null"],"maxLength":64},"billing_address":{"type":["object","null"]},"tax_id":{"type":["string","null"],"maxLength":64},"is_1099_eligible":{"type":"boolean"},"default_expense_account_id":{"type":["string","null"],"format":"uuid"},"source":{"type":["string","null"],"maxLength":200},"external_id":{"type":["string","null"],"maxLength":200}}}"#,
    },
    CommandSpec {
        name: "contact.archive",
        summary: "Archive a contact so it is hidden from default lists and cannot be assigned to new journal entries.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Prepare,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "contact.unarchive",
        summary: "Restore an archived contact to active status.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Prepare,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "contact.delete",
        summary: "Permanently delete a contact that is not referenced by any journal entry, journal line, or recurring entry. Refuses with contact_in_use otherwise (archive it instead).",
        tier: RiskTier::Confirmed,
        person_only: true,
        permission: Permission::Prepare,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid"}}}"#,
    },
];
