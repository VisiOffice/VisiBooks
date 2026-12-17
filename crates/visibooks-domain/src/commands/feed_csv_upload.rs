use super::{CommandSpec, RiskTier};
use crate::permissions::Permission;

pub const COMMANDS: &[CommandSpec] = &[
    CommandSpec {
        name: "feed_csv_upload.preview",
        summary: "Upload and parse a bank/card CSV/TSV/PSV export (up to 10 MB / 50,000 rows) into a feed account preview session, store the original file in blob storage by SHA-256, fingerprint rows, classify duplicates and cross-source warnings, and return stats plus the last 5 imported uploads' date ranges.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Prepare,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["feed_account_id","filename","content_base64"],"properties":{"feed_account_id":{"type":"string","format":"uuid"},"filename":{"type":"string","minLength":1,"maxLength":255},"content_base64":{"type":"string","minLength":1,"description":"Standard base64-encoded UTF-8 CSV/TSV/PSV file (at most 10 MB decoded, 50,000 rows)."}}}"#,
    },
    CommandSpec {
        name: "feed_csv_upload.confirm",
        summary: "Confirm a previewed bank CSV upload by re-reading the stored file, inserting selected non-duplicate rows into imported_transactions (optionally inverting signs), writing the normalized JSON artifact, and recording confirm digest idempotency.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Prepare,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id","row_indices"],"properties":{"id":{"type":"string","format":"uuid"},"row_indices":{"type":"array","minItems":1,"items":{"type":"integer","minimum":0},"description":"0-based indices into preview.rows to import."},"invert_signs":{"type":"boolean","description":"Optional. When true, negates every imported row's signed amount_cents."}}}"#,
    },
    CommandSpec {
        name: "feed_csv_upload.get",
        summary: "Fetch one bank feed CSV upload session's metadata along with 5-minute presigned download URLs for the original CSV and (when imported) normalized JSON artifact.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "feed_csv_upload.list",
        summary: "List bank feed CSV upload sessions newest first, optionally filtered by feed_account_id and/or status.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","additionalProperties":false,"properties":{"feed_account_id":{"type":"string","format":"uuid"},"status":{"type":"string","enum":["previewed","imported","cancelled"]},"limit":{"type":"integer","minimum":1,"maximum":200}}}"#,
    },
];
