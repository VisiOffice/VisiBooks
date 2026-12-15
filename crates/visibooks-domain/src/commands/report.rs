use super::{CommandSpec, RiskTier};
use crate::permissions::Permission;

pub const COMMANDS: &[CommandSpec] = &[
    CommandSpec {
        name: "report.trial_balance",
        summary: "Compute the trial balance as of a date (inclusive). Defaults to today and the company's default_basis setting.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","additionalProperties":false,"properties":{"as_of":{"type":"string","format":"date","description":"Inclusive cutoff date (YYYY-MM-DD). Defaults to today."},"basis":{"type":"string","enum":["accrual","cash"],"description":"Accounting basis. Defaults to the company's default_basis setting (accrual if unset). Cash basis is tracked in issue #39."},"segment_type_id":{"type":"string","format":"uuid","description":"Optional filter restricting lines to those tagged with this segment type."},"segment_id":{"type":"string","format":"uuid","description":"Optional filter restricting lines to those tagged with this segment."}}}"#,
    },
    CommandSpec {
        name: "report.balance_sheet",
        summary: "Compute the balance sheet as of a date (inclusive). Defaults to today and the company's default_basis setting.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","additionalProperties":false,"properties":{"as_of":{"type":"string","format":"date","description":"Inclusive cutoff date (YYYY-MM-DD). Defaults to today."},"basis":{"type":"string","enum":["accrual","cash"],"description":"Accounting basis. Defaults to the company's default_basis setting (accrual if unset). Cash basis is tracked in issue #39."},"segment_type_id":{"type":"string","format":"uuid","description":"Optional filter restricting lines to those tagged with this segment type."},"segment_id":{"type":"string","format":"uuid","description":"Optional filter restricting lines to those tagged with this segment."}}}"#,
    },
    CommandSpec {
        name: "report.snapshot",
        summary: "Orientation snapshot: condensed balance sheet totals, period P&L totals, and draft workload counts.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","additionalProperties":false,"properties":{"as_of":{"type":"string","format":"date","description":"Inclusive cutoff date (YYYY-MM-DD). Defaults to today."},"from":{"type":"string","format":"date","description":"Inclusive start date for P&L totals (YYYY-MM-DD). Defaults to January 1 of the as_of year."},"basis":{"type":"string","enum":["accrual","cash"],"description":"Accounting basis. Defaults to the company's default_basis setting (accrual if unset). Cash basis is tracked in issue #39."}}}"#,
    },
];
