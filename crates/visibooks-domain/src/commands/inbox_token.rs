use super::{CommandSpec, NO_INPUT, RiskTier};
use crate::permissions::Permission;

pub const COMMANDS: &[CommandSpec] = &[
    CommandSpec {
        name: "inbox_token.get",
        summary: "Read the company's active inbox token status and inbox email address (admin only).",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Admin,
        input_schema: NO_INPUT,
    },
    CommandSpec {
        name: "inbox_token.rotate",
        summary: "Create or rotate the company's inbox token, returning the new inbox email address and immediately invalidating any prior token (admin, person-only).",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Admin,
        input_schema: NO_INPUT,
    },
    CommandSpec {
        name: "inbox_token.delete",
        summary: "Revoke the company's active inbox token so inbound email to the old address is immediately rejected with 404 (admin, person-only).",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Admin,
        input_schema: NO_INPUT,
    },
];
