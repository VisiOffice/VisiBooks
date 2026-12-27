use super::{CommandSpec, NO_INPUT, RiskTier};
use crate::permissions::Permission;

pub const COMMANDS: &[CommandSpec] = &[
    CommandSpec {
        name: "notification_preference.get",
        summary: "Read the signed-in person's notification preferences, master email switch, and digest frequency for this company (signed-in person only; agent keys refused).",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: NO_INPUT,
    },
    CommandSpec {
        name: "notification_preference.update",
        summary: "Update the signed-in person's notification preferences, master email switch, and/or digest frequency for this company (signed-in person only; agent keys refused).",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","additionalProperties":false,"properties":{"email_enabled":{"type":"boolean","description":"Master email notifications switch for the signed-in person in this company."},"digest_frequency":{"type":"string","enum":["off","daily","weekly"],"description":"Digest email frequency (stored for scheduled digests)."},"preferences":{"type":"array","items":{"type":"object","additionalProperties":false,"required":["notification_type","channel","enabled"],"properties":{"notification_type":{"type":"string","enum":["recon_invalidated","period_closed","period_reopened","weekly_health","payment_initiated","payment_failed","invoice_paid","invoice_overdue"]},"channel":{"type":"string","enum":["email","push"]},"enabled":{"type":"boolean"}}}}}}"#,
    },
];
