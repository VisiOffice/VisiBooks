use super::{CommandSpec, NO_INPUT, RiskTier};
use crate::permissions::Permission;

pub const COMMANDS: &[CommandSpec] = &[
    CommandSpec {
        name: "ledger_export.create",
        summary: "Generate a verified format-v2 ledger export ZIP archive from a single REPEATABLE READ snapshot, store it in blob storage, and return a signed download URL.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Admin,
        input_schema: NO_INPUT,
    },
    CommandSpec {
        name: "ledger_export.list",
        summary: "List previously generated ledger export archives for this company with fresh signed download URLs.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","additionalProperties":false,"properties":{"limit":{"type":"integer","minimum":1,"maximum":200}}}"#,
    },
];
