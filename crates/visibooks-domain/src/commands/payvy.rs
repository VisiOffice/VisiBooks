use super::{CommandSpec, RiskTier};
use crate::permissions::Permission;

pub const COMMANDS: &[CommandSpec] = &[
    CommandSpec {
        name: "payvy.post_bill",
        summary: "Idempotently record and post an approved Payvy vendor bill keyed by external_id.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Post,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["external_id","bill"],"properties":{"external_id":{"type":"string","minLength":1,"maxLength":200,"pattern":"^[A-Za-z0-9:_-]+$"},"bill":{"type":"object"}}}"#,
    },
    CommandSpec {
        name: "payvy.set_bill_document_link",
        summary: "Set or refresh the HTTPS evidence document URL on a posted Payvy bill without reposting.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Post,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["external_id","document_link"],"properties":{"external_id":{"type":"string","minLength":1,"maxLength":200,"pattern":"^[A-Za-z0-9:_-]+$"},"document_link":{"type":"string","maxLength":2048}}}"#,
    },
    CommandSpec {
        name: "payvy.void_bill",
        summary: "Idempotently void a Payvy-recorded bill by external_id or bill_id, reversing its posted journal entry.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Post,
        input_schema: r#"{"type":"object","additionalProperties":false,"properties":{"external_id":{"type":"string","minLength":1,"maxLength":200,"pattern":"^[A-Za-z0-9:_-]+$"},"bill_id":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "payvy.list_accounts",
        summary: "Page the company's accounts by id (limit <= 100) with required_segment_type_ids for the Payvy adapter cache.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","additionalProperties":false,"properties":{"limit":{"type":"integer","minimum":1,"maximum":100},"after":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "payvy.list_periods",
        summary: "Page the company's accounting periods by id (limit <= 100) alongside ledger_start_date for the Payvy adapter cache.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","additionalProperties":false,"properties":{"limit":{"type":"integer","minimum":1,"maximum":100},"after":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "payvy.list_contacts",
        summary: "Page the company's contacts by id (limit <= 100) with external_source, external_id, and archived status for the Payvy adapter cache.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","additionalProperties":false,"properties":{"contact_type":{"type":"string","enum":["customer","vendor","both"]},"email":{"type":"string"},"q":{"type":"string"},"limit":{"type":"integer","minimum":1,"maximum":100},"after":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "payvy.list_segments",
        summary: "Page the company's segments by id (limit <= 100) alongside segmentation_enabled for the Payvy adapter cache.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","additionalProperties":false,"properties":{"limit":{"type":"integer","minimum":1,"maximum":100},"after":{"type":"string","format":"uuid"}}}"#,
    },
    // SEAM(#96): Add payvy.post_vendor_payment, payvy.set_vendor_payment_bank_reference,
    // and payvy.void_vendor_payment here in #96.
];
