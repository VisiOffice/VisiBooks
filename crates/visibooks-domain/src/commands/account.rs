use super::{CommandSpec, RiskTier};
use crate::permissions::Permission;

pub const COMMANDS: &[CommandSpec] = &[
    CommandSpec {
        name: "account.list",
        summary: "List the company's chart of accounts, ordered by number.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","additionalProperties":false,"properties":{"active":{"type":"boolean","description":"Filter by active status. Omit to return both active and inactive accounts."},"account_type":{"type":"string","enum":["asset","liability","equity","revenue","expense"]}}}"#,
    },
    CommandSpec {
        name: "account.get",
        summary: "Fetch one account by id or number.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","additionalProperties":false,"properties":{"id":{"type":"string","format":"uuid"},"number":{"type":"string","minLength":1,"maxLength":50}}}"#,
    },
    CommandSpec {
        name: "account.create",
        summary: "Create an account in the chart of accounts. Auto-assigns a number when omitted.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Post,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["name","account_type"],"properties":{"name":{"type":"string","minLength":1,"maxLength":200},"number":{"type":"string","minLength":1,"maxLength":50,"description":"Unique account number. Omit to auto-assign the next available number for account_type."},"account_type":{"type":"string","enum":["asset","liability","equity","revenue","expense"]},"sub_type":{"type":"string","enum":["cash","bank","accounts_receivable","inventory","prepaid","fixed_asset","intangible","contra_asset","clearing","other_asset","accounts_payable","credit_card","payroll","tax_payable","short_term_loan","long_term_loan","other_liability","owners_equity","contributions","draws","retained_earnings","income","other_income","cogs","inventory_adjustment","rent","software","marketing","professional_fees","interest","tax","other_expense"]},"normal_balance":{"type":"string","enum":["debit","credit"]},"cash_flow_category":{"type":"string","enum":["operating","investing","financing"]},"is_1099_reportable":{"type":"boolean"},"parent_id":{"type":"string","format":"uuid"},"counterparty_company_id":{"type":"string","format":"uuid"},"faces_owner":{"type":"boolean"}}}"#,
    },
    CommandSpec {
        name: "account.update",
        summary: "Update an account's name, number, type, sub-type, parent or tags. Use account.deactivate / account.reactivate for active status.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Post,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid"},"name":{"type":"string","minLength":1,"maxLength":200},"number":{"type":"string","minLength":1,"maxLength":50},"account_type":{"type":"string","enum":["asset","liability","equity","revenue","expense"]},"sub_type":{"type":["string","null"],"enum":["cash","bank","accounts_receivable","inventory","prepaid","fixed_asset","intangible","contra_asset","clearing","other_asset","accounts_payable","credit_card","payroll","tax_payable","short_term_loan","long_term_loan","other_liability","owners_equity","contributions","draws","retained_earnings","income","other_income","cogs","inventory_adjustment","rent","software","marketing","professional_fees","interest","tax","other_expense",null]},"normal_balance":{"type":"string","enum":["debit","credit"]},"cash_flow_category":{"type":["string","null"],"enum":["operating","investing","financing",null]},"is_1099_reportable":{"type":"boolean"},"parent_id":{"type":["string","null"],"format":"uuid"},"counterparty_company_id":{"type":["string","null"],"format":"uuid"},"faces_owner":{"type":"boolean"}}}"#,
    },
    CommandSpec {
        name: "account.deactivate",
        summary: "Deactivate an account so it cannot receive new postings. Refused if the account has a non-zero balance.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Post,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "account.reactivate",
        summary: "Reactivate a deactivated account.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Post,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "account.delete",
        summary: "Permanently delete an account with no journal lines. Nullifies parent_id on any child accounts.",
        tier: RiskTier::Confirmed,
        person_only: true,
        permission: Permission::Post,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "account.bulk_import",
        summary: "Bulk import accounts. Blank names are ignored; duplicate names, number collisions and invalid rows are reported in skipped without aborting the batch.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Post,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["accounts"],"properties":{"accounts":{"type":"array","items":{"type":"object","additionalProperties":false,"properties":{"name":{"type":"string"},"account_type":{"type":"string","enum":["asset","liability","equity","revenue","expense"]},"sub_type":{"type":["string","null"],"enum":["cash","bank","accounts_receivable","inventory","prepaid","fixed_asset","intangible","contra_asset","clearing","other_asset","accounts_payable","credit_card","payroll","tax_payable","short_term_loan","long_term_loan","other_liability","owners_equity","contributions","draws","retained_earnings","income","other_income","cogs","inventory_adjustment","rent","software","marketing","professional_fees","interest","tax","other_expense",null]},"number":{"type":["string","null"]}}}}}}"#,
    },
];
