use crate::commands::{CommandSpec, RiskTier};
use crate::permissions::Permission;

pub const COMMANDS: &[CommandSpec] = &[
    CommandSpec {
        name: "digest.send_weekly_health",
        summary: "Build and send the weekly health digest email for this company through notifications::recipients and the email outbox.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","additionalProperties":false,"properties":{"skip_if_sent_within_days":{"type":"integer","minimum":1,"maximum":30,"description":"Optional idempotency window in days used by the scheduled weekly worker."}}}"#,
    },
    CommandSpec {
        name: "digest.send_daily",
        summary: "Build and send the daily or weekly books digest email across every company visible to one person.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","additionalProperties":false,"properties":{"person_id":{"type":"string","format":"uuid","description":"Target person ID (required for Actor::System; people may only send for themselves)."},"ignore_schedule":{"type":"boolean","description":"When true, send even if weekly frequency is triggered on a non-Monday."}}}"#,
    },
    CommandSpec {
        name: "digest.apply_reply_action",
        summary: "Book or ignore a digest line's imported transactions in this company with the replying person's permissions.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Post,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["action","transaction_ids"],"properties":{"action":{"type":"string","enum":["book","ignore"]},"transaction_ids":{"type":"array","minItems":1,"items":{"type":"string","format":"uuid"}},"account_id":{"type":"string","format":"uuid"},"always":{"type":"boolean"},"digest_email_id":{"type":"string","format":"uuid"}}}"#,
    },
];
