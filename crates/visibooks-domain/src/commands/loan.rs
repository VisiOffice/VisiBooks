use super::{CommandSpec, RiskTier};
use crate::permissions::Permission;

pub const COMMANDS: &[CommandSpec] = &[
    CommandSpec {
        name: "loan.list",
        summary: "List the company's loans with their current schedule progress (periods total/paid/due-unpaid, due-unpaid amount, next unpaid, last payment, remaining balance), optionally filtered by status.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","additionalProperties":false,"properties":{"status":{"type":"string","enum":["draft","active","closed"]}}}"#,
    },
    CommandSpec {
        name: "loan.get",
        summary: "Fetch one loan with its summary, full amortization schedule, and unpaid periods due through `until` (default 31 days ahead) with expected total (P&I plus escrow).",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid"},"until":{"type":"string","format":"date","description":"ISO date; include unpaid periods due on or before this date (defaults to 31 days from today)."}}}"#,
    },
    CommandSpec {
        name: "loan.create",
        summary: "Create a draft loan (borrowed or lent) and generate its amortization schedule in the same transaction; refuses on validation or schedule generation failure.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Prepare,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["name","principal_minor","annual_rate_millipercent","origination_date","first_payment_date","liability_account_id","interest_account_id","cash_account_id"],"properties":{"name":{"type":"string","minLength":1,"maxLength":200},"lender_name":{"type":["string","null"],"maxLength":200},"direction":{"type":"string","enum":["borrowed","lent"]},"day_count_convention":{"type":"string","enum":["thirty_360","actual_365","actual_360"]},"principal_minor":{"type":"integer","minimum":1,"description":"Principal amount (or checkpoint balance for existing loans) in integer cents."},"annual_rate_millipercent":{"type":"integer","minimum":1,"description":"Annual interest rate in thousandths of a percent (e.g. 6500 = 6.50%)."},"term_months":{"type":["integer","null"],"minimum":0,"description":"Loan term in months (required and > 0 unless payment_override_minor is set)."},"interest_only_months":{"type":"integer","minimum":0},"amortization_months":{"type":["integer","null"],"minimum":1},"origination_date":{"type":"string","format":"date"},"first_payment_date":{"type":"string","format":"date"},"original_amount_minor":{"type":["integer","null"],"minimum":0},"stub_interest_minor":{"type":["integer","null"],"minimum":0},"stub_interest_date":{"type":["string","null"],"format":"date"},"payment_override_minor":{"type":["integer","null"],"minimum":1},"checkpoint_date":{"type":["string","null"],"format":"date"},"monthly_escrow_minor":{"type":["integer","null"],"minimum":1},"escrow_checkpoint_minor":{"type":["integer","null"],"minimum":0},"liability_account_id":{"type":"string","format":"uuid"},"interest_account_id":{"type":"string","format":"uuid"},"cash_account_id":{"type":"string","format":"uuid"},"escrow_account_id":{"type":["string","null"],"format":"uuid"},"notes":{"type":["string","null"],"maxLength":5000}}}"#,
    },
    CommandSpec {
        name: "loan.update",
        summary: "Update a loan. Draft loans may update any field and regenerate the schedule; active or closed loans may only update notes and GL account mappings without touching the schedule.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Prepare,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid"},"name":{"type":"string","minLength":1,"maxLength":200},"lender_name":{"type":["string","null"],"maxLength":200},"direction":{"type":"string","enum":["borrowed","lent"]},"day_count_convention":{"type":"string","enum":["thirty_360","actual_365","actual_360"]},"principal_minor":{"type":"integer","minimum":1},"annual_rate_millipercent":{"type":"integer","minimum":1},"term_months":{"type":["integer","null"],"minimum":0},"interest_only_months":{"type":"integer","minimum":0},"amortization_months":{"type":["integer","null"],"minimum":1},"origination_date":{"type":"string","format":"date"},"first_payment_date":{"type":"string","format":"date"},"original_amount_minor":{"type":["integer","null"],"minimum":0},"stub_interest_minor":{"type":["integer","null"],"minimum":0},"stub_interest_date":{"type":["string","null"],"format":"date"},"payment_override_minor":{"type":["integer","null"],"minimum":1},"checkpoint_date":{"type":["string","null"],"format":"date"},"monthly_escrow_minor":{"type":["integer","null"],"minimum":1},"escrow_checkpoint_minor":{"type":["integer","null"],"minimum":0},"liability_account_id":{"type":"string","format":"uuid"},"interest_account_id":{"type":"string","format":"uuid"},"cash_account_id":{"type":"string","format":"uuid"},"escrow_account_id":{"type":["string","null"],"format":"uuid"},"notes":{"type":["string","null"],"maxLength":5000}}}"#,
    },
    CommandSpec {
        name: "loan.activate",
        summary: "Activate a draft loan with a generated schedule, locking its terms. For existing loans (payment_override_minor set), posts the checkpoint opening snapshot journal entry unless already covered by the company's opening balance or no open period covers the checkpoint date. Person sign-off and confirmation required.",
        tier: RiskTier::Confirmed,
        person_only: true,
        permission: Permission::Post,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "loan.delete",
        summary: "Permanently delete a draft loan and its schedule periods. Refuses active or closed loans. Person sign-off and confirmation required.",
        tier: RiskTier::Confirmed,
        person_only: true,
        permission: Permission::Post,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid"}}}"#,
    },
];
