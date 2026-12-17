use super::{CommandSpec, RiskTier};
use crate::permissions::Permission;

pub const COMMANDS: &[CommandSpec] = &[CommandSpec {
    name: "search.query",
    summary: "Search across the company's ledger records (contacts, accounts, invoices, journal entries, bank transactions, segments, segment types, and periods) by case-insensitive substring (and dollar amount for bank transactions).",
    tier: RiskTier::Read,
    person_only: false,
    permission: Permission::Read,
    input_schema: r#"{"type":"object","additionalProperties":false,"required":["q"],"properties":{"q":{"type":"string","description":"Search query. Trimmed; queries shorter than 2 characters return empty results."},"limit_per_type":{"type":"integer","minimum":1,"maximum":20,"description":"Maximum results per record type (default 5, max 20)."}}}"#,
}];
