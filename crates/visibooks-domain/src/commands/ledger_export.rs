use super::{CommandSpec, RiskTier};
use crate::permissions::Permission;

pub const COMMANDS: &[CommandSpec] = &[
    CommandSpec {
        name: "ledger_export.create",
        summary: "Generate a verified ledger export (format-v2 ZIP archive by default, or deterministic single-file UTF-8 Beancount text with format='beancount') from a single REPEATABLE READ snapshot, store it in blob storage, and return a signed download URL.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","additionalProperties":false,"properties":{"format":{"type":"string","enum":["archive","beancount"],"description":"Export format: 'archive' (default format-v2 ZIP) or 'beancount' (deterministic single-file UTF-8 .beancount ledger)."}}}"#,
    },
    CommandSpec {
        name: "ledger_export.list",
        summary: "List previously generated ledger exports for this company with fresh signed download URLs.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","additionalProperties":false,"properties":{"limit":{"type":"integer","minimum":1,"maximum":200}}}"#,
    },
];
