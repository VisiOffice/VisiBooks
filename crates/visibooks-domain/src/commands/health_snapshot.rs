use super::{CommandSpec, RiskTier};
use crate::permissions::Permission;

pub const COMMANDS: &[CommandSpec] = &[
    CommandSpec {
        name: "health_snapshot.capture",
        summary: "Evaluate active exceptions as of a date (default today, refusing future dates), upsert exception sightings, and store or refresh the company's daily health snapshot (one per company per day).",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Prepare,
        input_schema: r#"{"type":"object","additionalProperties":false,"properties":{"as_of":{"type":"string","format":"date","description":"Snapshot date (YYYY-MM-DD). Defaults to today; refuses future dates."}}}"#,
    },
    CommandSpec {
        name: "health_snapshot.list",
        summary: "List daily health snapshots for this company over a recent lookback window (default 30 days).",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","additionalProperties":false,"properties":{"days":{"type":"integer","minimum":7,"maximum":90,"description":"Number of calendar days to include ending on as_of (7-90, default 30)."},"as_of":{"type":"string","format":"date","description":"Inclusive end date (YYYY-MM-DD). Defaults to today; refuses future dates."}}}"#,
    },
];
