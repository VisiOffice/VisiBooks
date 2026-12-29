use super::{CommandSpec, RiskTier};
use crate::permissions::Permission;

pub const COMMANDS: &[CommandSpec] = &[
    CommandSpec {
        name: "agent_run.list",
        summary: "List recorded agent, system, and revert runs for this company newest first, with per-run and company totals.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","additionalProperties":false,"properties":{"kind":{"type":"string","enum":["agent_session","agent_implicit","system","revert"],"description":"Filter by run kind."},"status":{"type":"string","enum":["active","reverted"],"description":"Filter by run revert status."},"since":{"type":"string","format":"date-time","description":"Only include runs with started_at >= since (RFC 3339 or YYYY-MM-DD)."},"limit":{"type":"integer","minimum":1,"maximum":200,"description":"Maximum runs to return (default 30, max 200)."}}}"#,
    },
    CommandSpec {
        name: "agent_run.get",
        summary: "Fetch one recorded run with everything it changed (entries, categorizations, transfer matches, links), counts, totals, events, and mutation decisions.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "agent_run.revert",
        summary: "Atomically reverse everything an agent or system run posted through existing reversal and unlink paths (never deletes rows). Person-only and confirmed: preview first, then commit with the single-use confirm_token. Refuses with blockers if anything the run touched was changed since. Reverting is itself recorded as a run.",
        tier: RiskTier::Confirmed,
        person_only: true,
        permission: Permission::Post,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid","description":"Run ID to revert."}}}"#,
    },
];
