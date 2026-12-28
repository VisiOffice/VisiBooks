use super::{CommandSpec, NO_INPUT, RiskTier};
use crate::permissions::Permission;

pub const COMMANDS: &[CommandSpec] = &[
    CommandSpec {
        name: "automation.run",
        summary: "Run the ordered post-import automation pipeline over specified pending bank rows (only_ids) or the entire pending backlog: transfer matching (seam), printed-check auto-match (seam), active loan exact-tie payment scan, Stripe payout settlement (seam), active auto_apply categorization rules oldest first, eligible merchant mappings without re-learning, and AI batch categorization (seam). Attributes automated postings to the system actor, records the run, and appends an import_completed event when imported_count > 0.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Control,
        input_schema: r#"{"type":"object","additionalProperties":false,"properties":{"only_ids":{"type":["array","null"],"items":{"type":"string","format":"uuid"},"description":"Optional allow-list of pending bank transaction IDs (e.g. rows created by a single feed sync). Omit to sweep the full pending backlog."},"exclude_ids":{"type":["array","null"],"items":{"type":"string","format":"uuid"},"description":"Optional bank transaction IDs to skip during this run."},"imported_count":{"type":"integer","minimum":0,"description":"Number of rows newly created by the triggering import. When > 0, records an import_completed event for automation stats."}}}"#,
    },
    CommandSpec {
        name: "automation.autopilot",
        summary: "Run the nightly autopilot pass for one company: confirm unambiguous transfer pairs, settle unique clearing matches, then sweep the entire pending bank backlog through the post-import automation pipeline. Skips companies whose books are kept elsewhere, that have no ledger start date, or that have autopilot_enabled set to false. Attributes automated work to the system actor.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Control,
        input_schema: NO_INPUT,
    },
    CommandSpec {
        name: "automation.stats",
        summary: "Summarize import inbox automation coverage from import_completed events for the last 30 days and all time, plus current pending/total counts, one-decimal auto_handled_pct, last_inbox_zero_at, and last_import_at.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: NO_INPUT,
    },
];
