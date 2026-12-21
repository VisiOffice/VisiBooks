use super::{CommandSpec, NO_INPUT, RiskTier};
use crate::permissions::Permission;

pub const COMMANDS: &[CommandSpec] = &[
    CommandSpec {
        name: "stripe_connect.authorize",
        summary: "Start or resume Stripe Connect Standard account onboarding for this company, reusing any unfinished account ID and returning a configured Account Link URL.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Admin,
        input_schema: NO_INPUT,
    },
    CommandSpec {
        name: "stripe_connect.status",
        summary: "Check Stripe Connect onboarding status for this company. When an unfinished connected account reports charges_enabled at Stripe, marks it onboarded, enables online payments, and creates the Payment Clearing asset and Payment Processing Fees expense accounts if unset in one checked transaction.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Read,
        input_schema: NO_INPUT,
    },
    CommandSpec {
        name: "stripe_connect.toggle",
        summary: "Enable or disable online invoice payments for a company connected to Stripe Connect (flips the current value when `enabled` is omitted).",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","additionalProperties":false,"properties":{"enabled":{"type":"boolean","description":"Optional explicit online_payments_enabled value; omit to toggle the current setting."}}}"#,
    },
    CommandSpec {
        name: "stripe_connect.set_payment_methods",
        summary: "Set the accepted online payment methods for a company connected to Stripe Connect (non-empty subset of card and ach).",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["accepted_payment_methods"],"properties":{"accepted_payment_methods":{"type":"array","minItems":1,"items":{"type":"string","enum":["card","ach"]},"description":"Non-empty subset of card and ach."}}}"#,
    },
    CommandSpec {
        name: "stripe_connect.disconnect",
        summary: "Disconnect Stripe Connect from this company, revoking our OAuth link if configured and clearing local Connect settings without deleting the customer's Stripe account. Person sign-off and confirmation required.",
        tier: RiskTier::Confirmed,
        person_only: true,
        permission: Permission::Admin,
        input_schema: NO_INPUT,
    },
];
