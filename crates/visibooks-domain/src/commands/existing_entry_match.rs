use super::{CommandSpec, RiskTier};
use crate::permissions::Permission;

pub const COMMANDS: &[CommandSpec] = &[
    CommandSpec {
        name: "bank_transaction.match_candidates",
        summary: "List up to 20 (max 100) posted journal entries eligible to match a pending imported bank/card transaction (within ±7 days, matching line on the feed's GL account on the right side for exact |amount|, not already claimed on that GL account), ordered closest date first with eligibility and reasons.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid","description":"Imported bank/card transaction ID."},"limit":{"type":"integer","minimum":1,"maximum":100,"default":20,"description":"Maximum candidate entries to return (default 20, max 100)."},"include_ineligible":{"type":"boolean","default":false,"description":"When true, also include ineligible entries on the feed's GL account along with their ineligibility reasons."}}}"#,
    },
    CommandSpec {
        name: "bank_transaction.match",
        summary: "Match a pending imported bank/card transaction to an existing posted journal entry under policy MATCH_EXISTING_ENTRY_V1 (no new entry is posted). Re-checks eligibility under row locks, records an immutable mutation decision, sets the row matched, and opens the active posting link.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Prepare,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id","journal_entry_id"],"properties":{"id":{"type":"string","format":"uuid","description":"Pending imported bank/card transaction ID."},"journal_entry_id":{"type":"string","format":"uuid","description":"Existing posted journal entry ID to match against."}}}"#,
    },
];
