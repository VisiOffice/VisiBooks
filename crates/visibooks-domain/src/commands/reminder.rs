use super::{CommandSpec, RiskTier};
use crate::permissions::Permission;

pub const COMMANDS: &[CommandSpec] = &[CommandSpec {
    name: "reminder.process_due",
    summary: "Process all pending invoice reminders dated on or before as_of (default today) for this company as the system actor: suppresses reminders for void, non-posted, paid-in-full, or paused invoices; skips reminders with no valid unsuppressed recipients; respects the company daily email cap (leaving capped reminders pending for tomorrow); and queues deliverable reminders with the invoice PDF attached through email_outbox.",
    tier: RiskTier::Routine,
    person_only: false,
    permission: Permission::Control,
    input_schema: r#"{"type":"object","additionalProperties":false,"properties":{"as_of":{"type":"string","format":"date","description":"Process pending reminders scheduled on or before this date (YYYY-MM-DD). Defaults to today."}}}"#,
}];
