use super::{CommandSpec, RiskTier};
use crate::permissions::Permission;

pub const COMMANDS: &[CommandSpec] = &[
    CommandSpec {
        name: "csv_import.preview",
        summary: "Upload and parse a CSV/TSV of journal lines, validate entries against company accounts and ledger start date, and report existing vs. to-be-created month periods.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Prepare,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["filename","content_base64"],"properties":{"filename":{"type":"string","minLength":1,"maxLength":255},"content_base64":{"type":"string","minLength":1,"description":"Base64-encoded UTF-8 CSV or TSV file (at most 10 MB decoded, 50,000 rows)."},"grouping_mode":{"type":"string","enum":["entry_id","sequential_balance","per_row_pairs","by_date"]}}}"#,
    },
    CommandSpec {
        name: "csv_import.confirm",
        summary: "Import selected valid entries from a stored CSV upload as draft journal entries. Idempotent; re-derives entries server-side from the stored file.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Prepare,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid"},"entry_indices":{"type":"array","items":{"type":"integer","minimum":0},"description":"0-based group indices from preview to import. Omit to import all valid entries."},"grouping_mode":{"type":"string","enum":["entry_id","sequential_balance","per_row_pairs","by_date"]}}}"#,
    },
    CommandSpec {
        name: "csv_import.cancel",
        summary: "Cancel a pending CSV upload so it can no longer be confirmed.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Prepare,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "csv_import.list",
        summary: "List CSV journal uploads newest first, optionally filtered by status.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","additionalProperties":false,"properties":{"status":{"type":"string","enum":["pending","imported","cancelled"]}}}"#,
    },
    CommandSpec {
        name: "csv_import.get",
        summary: "Fetch one CSV journal upload's metadata and the journal entries imported from it.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid"}}}"#,
    },
];
