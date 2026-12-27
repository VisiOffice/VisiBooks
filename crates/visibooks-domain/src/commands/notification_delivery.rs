use super::{CommandSpec, RiskTier};
use crate::permissions::Permission;

pub const COMMANDS: &[CommandSpec] = &[
    CommandSpec {
        name: "notification_delivery.list",
        summary: "List notification delivery log entries for this company within a recent time window, optionally filtered by notification type, channel, outcome, or person.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","additionalProperties":false,"properties":{"days":{"type":"integer","minimum":1,"maximum":365,"description":"Recent lookback window in days (default 30)."},"notification_type":{"type":"string","enum":["recon_invalidated","period_closed","period_reopened","weekly_health","payment_initiated","payment_failed","invoice_paid","invoice_overdue"]},"channel":{"type":"string","enum":["email","push"]},"outcome":{"type":"string","enum":["sent","skipped","failed"]},"person_id":{"type":"string","format":"uuid"},"limit":{"type":"integer","minimum":1,"maximum":500,"description":"Maximum rows to return (default 100)."}}}"#,
    },
    CommandSpec {
        name: "notification_delivery.process_push_queue",
        summary: "Process due pending mobile push deliveries in the crash-safe push queue for this company.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","additionalProperties":false,"properties":{"limit":{"type":"integer","minimum":1,"maximum":200,"description":"Maximum due pending push rows to process in one pass (default 50)."}}}"#,
    },
];
