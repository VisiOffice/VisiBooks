use super::{CommandSpec, NO_INPUT, RiskTier};
use crate::permissions::Permission;

pub const COMMANDS: &[CommandSpec] = &[
    CommandSpec {
        name: "ledger.check_invariants",
        summary: "Run ledger invariant checks to assert whether a company's books can be trusted. Returns evidence and fix hints for every failure; checks run independently so one error never hides the others.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: NO_INPUT,
    },
    CommandSpec {
        name: "ledger.lineage",
        summary: "Trace persisted accounting provenance for exactly one journal entry or journal line. Returns origin, authorization, actor, rule/version, lifecycle, evidence, and explicit missing fields. Never infers links.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","additionalProperties":false,"properties":{"journal_entry_id":{"type":"string","format":"uuid"},"journal_line_id":{"type":"string","format":"uuid"},"bank_transaction_id":{"type":"string","format":"uuid","description":"Reserved for bank transactions (not yet supported)."}}}"#,
    },
];
