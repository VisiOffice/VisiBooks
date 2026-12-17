use super::{CommandSpec, RiskTier};
use crate::permissions::Permission;

pub const COMMANDS: &[CommandSpec] = &[
    CommandSpec {
        name: "tax_document.list",
        summary: "List year-end tax documents for a tax year, newest first, optionally filtered by kind.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["year"],"properties":{"year":{"type":"integer","minimum":2001,"maximum":2099},"kind":{"type":["string","null"],"enum":["other","form_1099","form_1098","w9","w2",null]},"include_archived":{"type":"boolean","description":"Include documents archived to cold storage. Defaults to true."}}}"#,
    },
    CommandSpec {
        name: "tax_document.upload",
        summary: "Upload a year-end tax document (PDF, CSV, JPEG, or PNG, max 20 MB) stored under a company/year/SHA-256 key.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Prepare,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["year","filename","content_type","content_base64"],"properties":{"year":{"type":"integer","minimum":2001,"maximum":2099},"kind":{"type":"string","enum":["other","form_1099","form_1098","w9","w2"],"description":"Document kind; defaults to other."},"contact_id":{"type":["string","null"],"format":"uuid","description":"Optional link to a contact in this company."},"counterparty":{"type":["string","null"],"maxLength":255,"description":"Payer, recipient, or issuer name. Defaults to the linked contact's name when contact_id is provided and counterparty is omitted."},"description":{"type":["string","null"],"maxLength":2000},"filename":{"type":"string","minLength":1,"maxLength":255},"content_type":{"type":"string","enum":["application/pdf","text/csv","image/jpeg","image/png"]},"content_base64":{"type":"string","description":"Standard base64-encoded file bytes (decoded size 1 byte to 20 MB)."}}}"#,
    },
    CommandSpec {
        name: "tax_document.download",
        summary: "Return a tax document's metadata and a 1-hour presigned download URL.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "tax_document.delete",
        summary: "Permanently delete a tax document row and remove its stored file once no other document references it. Person sign-off and confirmation required.",
        tier: RiskTier::Confirmed,
        person_only: true,
        permission: Permission::Prepare,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid"}}}"#,
    },
];
