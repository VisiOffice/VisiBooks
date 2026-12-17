use super::{CommandSpec, RiskTier};
use crate::permissions::Permission;

pub const COMMANDS: &[CommandSpec] = &[
    CommandSpec {
        name: "receipt.list",
        summary: "List receipt documents newest first with optional status and document_type filters, plus 30-day inbox stats.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","additionalProperties":false,"properties":{"status":{"type":["string","null"],"enum":["received","extracting","needs_review","ready","attached","error",null]},"document_type":{"type":["string","null"],"enum":["receipt","unknown",null]}}}"#,
    },
    CommandSpec {
        name: "receipt.get",
        summary: "Fetch one receipt document's full details and a 1-hour presigned download URL.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "receipt.upload",
        summary: "Upload a receipt file (PDF, PNG, JPEG, GIF, or WebP, max 20 MB) under a content-hash key. Duplicate SHA-256 uploads in the same company return the existing record with existing: true.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Prepare,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["filename","content_base64"],"properties":{"filename":{"type":"string","minLength":1,"maxLength":255},"content_type":{"type":["string","null"],"enum":["application/pdf","image/png","image/jpeg","image/gif","image/webp",null],"description":"Optional declared MIME type; always verified against file magic bytes."},"content_base64":{"type":"string","description":"Standard base64-encoded file bytes (decoded size 1 byte to 20 MB)."}}}"#,
    },
    CommandSpec {
        name: "receipt.update",
        summary: "Update extracted fields, document_type, or contact_id on a receipt document and recompute its status.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Prepare,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid"},"document_type":{"type":"string","enum":["receipt","unknown"]},"extracted_merchant_name":{"type":["string","null"],"maxLength":255},"extracted_transaction_date":{"type":["string","null"],"format":"date"},"extracted_total_cents":{"type":["integer","null"]},"extracted_tax_cents":{"type":["integer","null"]},"extracted_currency":{"type":"string","minLength":3,"maxLength":3,"description":"3-letter ISO currency code (e.g. USD)."},"extracted_card_last4":{"type":["string","null"],"pattern":"^[0-9]{4}$"},"contact_id":{"type":["string","null"],"format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "receipt.delete",
        summary: "Permanently delete a receipt document row and remove its stored blob when no bill-review hand-off references it. Person sign-off and confirmation required.",
        tier: RiskTier::Confirmed,
        person_only: true,
        permission: Permission::Prepare,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "receipt.attach",
        summary: "Attach a receipt document to an imported bank/card transaction in the same company, adding the file as a transaction attachment exactly once (reusing any existing attachment with the same SHA-256) and marking the receipt attached.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Prepare,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id","imported_transaction_id"],"properties":{"id":{"type":"string","format":"uuid"},"imported_transaction_id":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "receipt.route_to_bill_review",
        summary: "Route an unattached PDF receipt out of the receipt inbox into bill review (Payvy hand-off, SEAM #130), recording a durable hand-off row before removing the receipt.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Prepare,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "receipt.list_handoffs",
        summary: "List recorded receipt-to-bill-review hand-offs for this company, newest first.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","additionalProperties":false,"properties":{}}"#,
    },
];
