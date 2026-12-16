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
        name: "report.profit_loss",
        summary: "Compute the profit and loss (income statement) report over a date range (inclusive), with optional segment/contact filters, grouping by segment type or contact, and prior-period comparison.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","additionalProperties":false,"properties":{"from":{"type":"string","format":"date","description":"Inclusive start date (YYYY-MM-DD). Defaults to the first day of the current month."},"to":{"type":"string","format":"date","description":"Inclusive end date (YYYY-MM-DD). Defaults to today."},"basis":{"type":"string","enum":["accrual","cash"],"description":"Accounting basis. Defaults to the company's default_basis setting (accrual if unset). Cash basis is tracked in issue #39."},"segment_type_id":{"type":"string","format":"uuid","description":"Optional filter restricting lines to those tagged with this segment type."},"segment_id":{"type":"string","format":"uuid","description":"Optional filter restricting lines to those tagged with this segment."},"contact_id":{"type":"string","format":"uuid","description":"Optional filter restricting lines to entries assigned to this contact."},"group_by":{"type":"string","enum":["segment_type","contact"],"description":"Optional grouping dimension. When segment_type, group_by_segment_type_id is required."},"group_by_segment_type_id":{"type":"string","format":"uuid","description":"Company segment type to group by when group_by is segment_type."},"compare":{"type":"string","enum":["prior_period"],"description":"Optional server-side comparison. prior_period compares against the immediately preceding range of equal length."}}}"#,
    },
    CommandSpec {
        name: "report.cash_flow",
        summary: "Compute the direct-method cash flow statement over a date range (inclusive), splitting multi-counterpart entries pro rata across operating, investing, financing, and other buckets.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","additionalProperties":false,"properties":{"from":{"type":"string","format":"date","description":"Inclusive start date (YYYY-MM-DD). Defaults to the first day of the current month."},"to":{"type":"string","format":"date","description":"Inclusive end date (YYYY-MM-DD). Defaults to today."},"basis":{"type":"string","enum":["accrual","cash"],"description":"Accounting basis. Defaults to the company's default_basis setting (accrual if unset). Cash basis is tracked in issue #39."},"segment_type_id":{"type":"string","format":"uuid","description":"Optional filter restricting cash lines to those tagged with this segment type."},"segment_id":{"type":"string","format":"uuid","description":"Optional filter restricting cash lines to those tagged with this segment."}}}"#,
    },
    CommandSpec {
        name: "report.snapshot",
        summary: "Orientation snapshot: condensed balance sheet totals, period P&L totals, and draft workload counts.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","additionalProperties":false,"properties":{"as_of":{"type":"string","format":"date","description":"Inclusive cutoff date (YYYY-MM-DD). Defaults to today."},"from":{"type":"string","format":"date","description":"Inclusive start date for P&L totals (YYYY-MM-DD). Defaults to January 1 of the as_of year."},"basis":{"type":"string","enum":["accrual","cash"],"description":"Accounting basis. Defaults to the company's default_basis setting (accrual if unset). Cash basis is tracked in issue #39."}}}"#,
    },
    CommandSpec {
        name: "report.general_ledger",
        summary: "General ledger lines over a date range. With account_id or account_number, returns one account's lines with opening, running, and closing balances; without an account, returns all accounts' lines up to the line cap.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","additionalProperties":false,"properties":{"account_id":{"type":"string","format":"uuid","description":"Optional account UUID. Provide at most one of account_id or account_number; omit both for all accounts."},"account_number":{"type":"string","minLength":1,"maxLength":50,"description":"Optional account number. Provide at most one of account_id or account_number; omit both for all accounts."},"from":{"type":"string","format":"date","description":"Inclusive start date (YYYY-MM-DD). Defaults to the first day of today's month."},"to":{"type":"string","format":"date","description":"Inclusive end date (YYYY-MM-DD). Defaults to today."},"basis":{"type":"string","enum":["accrual","cash"],"description":"Accounting basis. Defaults to the company's default_basis setting (accrual if unset). Cash basis is tracked in issue #39."},"segment_type_id":{"type":"string","format":"uuid","description":"Optional filter restricting lines to those tagged with this segment type."},"segment_id":{"type":"string","format":"uuid","description":"Optional filter restricting lines to those tagged with this segment."},"exclude_closing":{"type":"boolean","description":"When true (P&L drill-down), excludes closing entries and forces opening_balance to 0."},"max_lines":{"type":"integer","minimum":1,"maximum":200000,"description":"Optional line cap for all-accounts mode (defaults to 200000). Refuses with report_too_large when exceeded."}}}"#,
    },
    CommandSpec {
        name: "report.account_activity",
        summary: "Compact posted journal lines for one account over a date range (default January 1 of the current year to today), with net change and cursor pagination.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","additionalProperties":false,"properties":{"account_id":{"type":"string","format":"uuid","description":"Account UUID. Provide either account_id or account_number."},"account_number":{"type":"string","minLength":1,"maxLength":50,"description":"Account number (e.g. \"5010\"). Provide either account_id or account_number."},"from":{"type":"string","format":"date","description":"Inclusive start date (YYYY-MM-DD). Defaults to January 1 of today's year."},"to":{"type":"string","format":"date","description":"Inclusive end date (YYYY-MM-DD). Defaults to today."},"segment_type_id":{"type":"string","format":"uuid","description":"Optional filter restricting lines to those tagged with this segment type."},"segment_id":{"type":"string","format":"uuid","description":"Optional filter restricting lines to those tagged with this segment."},"limit":{"type":"integer","minimum":1,"maximum":500,"description":"Maximum lines per page (1-500, default 500)."},"cursor":{"type":"string","minLength":1,"description":"Opaque continuation cursor returned as next_cursor by a previous truncated response."}}}"#,
    },
    CommandSpec {
        name: "report.close_readiness",
        summary: "Evaluate whether an accounting period is ready to close: ledger invariants first, then period blockers and warnings, with readiness score and quick fixes.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["period_id"],"properties":{"period_id":{"type":"string","format":"uuid","description":"Accounting period to evaluate for close readiness."}}}"#,
    },
];
