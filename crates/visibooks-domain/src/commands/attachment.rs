use super::{CommandSpec, RiskTier};
use crate::permissions::Permission;

pub const COMMANDS: &[CommandSpec] = &[
    CommandSpec {
        name: "attachment.list",
        summary: "List attachments on a ledger record, newest first.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["record_type","record_id"],"properties":{"record_type":{"type":"string","enum":["journal_entry","imported_transaction"]},"record_id":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "attachment.get",
        summary: "Fetch one attachment and a 1-hour presigned download URL.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "attachment.create",
        summary: "Attach a PDF, PNG, JPEG, GIF, or WebP file (max 20 MB, content type sniffed from bytes) to a ledger record.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Prepare,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["record_type","record_id","filename","content_base64"],"properties":{"record_type":{"type":"string","enum":["journal_entry","imported_transaction"]},"record_id":{"type":"string","format":"uuid"},"filename":{"type":"string","minLength":1,"maxLength":255},"content_base64":{"type":"string","description":"Standard base64-encoded file bytes (decoded size 1 byte to 20 MB)."}}}"#,
    },
    CommandSpec {
        name: "attachment.delete",
        summary: "Delete an attachment row and remove its stored blob.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Prepare,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid"}}}"#,
    },
];
