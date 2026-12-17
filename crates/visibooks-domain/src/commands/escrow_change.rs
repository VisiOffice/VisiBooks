use super::{CommandSpec, RiskTier};
use crate::permissions::Permission;

pub const COMMANDS: &[CommandSpec] = &[
    CommandSpec {
        name: "escrow_change.list",
        summary: "List escrow changes for a loan ordered by effective_date ascending.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["loan_id"],"properties":{"loan_id":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "escrow_change.get",
        summary: "Fetch one escrow change by id, including a presigned pdf_url when a PDF notice is attached.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "escrow_change.create",
        summary: "Record a monthly escrow amount change on a borrowed loan with an escrow account, effective on effective_date, with an optional PDF notice stored by SHA-256.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Prepare,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["loan_id","effective_date","monthly_escrow_minor"],"properties":{"loan_id":{"type":"string","format":"uuid"},"effective_date":{"type":"string","format":"date"},"monthly_escrow_minor":{"type":"integer","minimum":1,"description":"New monthly escrow amount in integer cents."},"notes":{"type":["string","null"],"maxLength":5000},"filename":{"type":["string","null"],"maxLength":255,"description":"Filename for an optional PDF escrow analysis notice (pair with content_base64)."},"content_base64":{"type":["string","null"],"description":"Standard base64-encoded PDF bytes (max 20 MB; pair with filename)."}}}"#,
    },
    CommandSpec {
        name: "escrow_change.delete",
        summary: "Permanently delete an escrow change. Refuses if any recorded loan payment relied on this escrow change. Person sign-off and confirmation required.",
        tier: RiskTier::Confirmed,
        person_only: true,
        permission: Permission::Post,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid"},"loan_id":{"type":["string","null"],"format":"uuid"}}}"#,
    },
];
