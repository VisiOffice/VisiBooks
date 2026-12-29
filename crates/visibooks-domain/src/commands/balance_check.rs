use super::{CommandSpec, RiskTier};
use crate::permissions::Permission;

pub const COMMANDS: &[CommandSpec] = &[
    CommandSpec {
        name: "balance_check.record",
        summary: "Record a closing balance check from a statement, CSV upload, or feed sync for a mapped bank/card account without posting to the ledger.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Prepare,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["check_date","expected_cents"],"properties":{"account_id":{"type":"string","format":"uuid","description":"GL account UUID (provide account_id or feed_account_id)."},"feed_account_id":{"type":"string","format":"uuid","description":"Mapped feed account UUID (resolves account_id automatically)."},"check_date":{"type":"string","format":"date","description":"Statement or sync closing date (YYYY-MM-DD)."},"expected_cents":{"oneOf":[{"type":"integer"},{"type":"string"}],"description":"Expected closing balance in integer cents (or exact decimal string) using the account's normal-balance convention."},"source":{"type":"string","enum":["statement","feed_sync","csv_upload"],"description":"Origin of the balance check (default: statement)."},"source_id":{"type":"string","format":"uuid","description":"Optional UUID of the originating statement, upload, or sync record."},"note":{"type":"string","maxLength":1000,"description":"Optional note describing the statement or check."}}}"#,
    },
    CommandSpec {
        name: "balance_check.list",
        summary: "List recorded balance checks with live comparison against the posted ledger balance on each check_date.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","additionalProperties":false,"properties":{"account_id":{"type":"string","format":"uuid"},"from":{"type":"string","format":"date"},"to":{"type":"string","format":"date"},"mismatches_only":{"type":"boolean"}}}"#,
    },
    CommandSpec {
        name: "balance_check.get",
        summary: "Fetch a single recorded balance check with its live ledger comparison on check_date.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid"}}}"#,
    },
];
