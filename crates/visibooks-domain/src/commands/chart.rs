use super::{CommandSpec, RiskTier};
use crate::permissions::Permission;

pub const COMMANDS: &[CommandSpec] = &[
    CommandSpec {
        name: "chart.templates",
        summary: "List starter chart-of-accounts templates and their accounts.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","additionalProperties":false,"properties":{"template":{"type":"string","enum":["standard_accrual","cash_basis","property","personal","fiduciary","blank"],"description":"Optional template id to return a single template. Omit to list all templates."}}}"#,
    },
    CommandSpec {
        name: "chart.seed",
        summary: "Seed a starter chart of accounts from a template when the company has no accounts yet. Defaults to standard_accrual; blank seeds nothing.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Post,
        input_schema: r#"{"type":"object","additionalProperties":false,"properties":{"template":{"type":"string","enum":["standard_accrual","cash_basis","property","personal","fiduciary","blank"],"description":"Starter chart template to seed. Defaults to standard_accrual; blank seeds nothing."}}}"#,
    },
];
