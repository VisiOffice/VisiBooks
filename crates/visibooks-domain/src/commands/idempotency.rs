use super::{CommandSpec, RiskTier};
use crate::permissions::Permission;

pub const COMMANDS: &[CommandSpec] = &[CommandSpec {
    name: "idempotency.purge",
    summary: "Purge expired command-dispatcher idempotency receipts older than the retention window (default server retention setting) for this company without touching Payvy or HTTP receipts. Person-only.",
    tier: RiskTier::Routine,
    person_only: true,
    permission: Permission::Control,
    input_schema: r#"{"type":"object","additionalProperties":false,"properties":{"older_than_days":{"type":"integer","minimum":1,"maximum":3650,"description":"Delete command idempotency receipts strictly older than this many days (1-3650). Defaults to the server's configured retention window."}}}"#,
}];
