use super::{CommandSpec, NO_INPUT, RiskTier};
use crate::permissions::Permission;

pub const COMMANDS: &[CommandSpec] = &[CommandSpec {
    name: "setup.status",
    summary: "Report onboarding setup checklist status for the company.",
    tier: RiskTier::Read,
    person_only: false,
    permission: Permission::Read,
    input_schema: NO_INPUT,
}];
