use super::{CommandSpec, RiskTier};
use crate::permissions::Permission;

pub const COMMANDS: &[CommandSpec] = &[
    CommandSpec {
        name: "fixed_asset.list",
        summary: "List the company's fixed assets with cost, accumulated depreciation, net book value, and depreciation status, optionally filtered by status, category, or top-level only.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","additionalProperties":false,"properties":{"status":{"type":"string","enum":["draft","active","disposed","written_off"]},"category":{"type":"string","enum":["equipment","vehicle","building","land","improvement","furniture","technology","other"]},"top_level":{"type":"boolean"},"as_of":{"type":"string","format":"date","description":"ISO date for expected depreciation and sync status (defaults to today)."}}}"#,
    },
    CommandSpec {
        name: "fixed_asset.get",
        summary: "Fetch one fixed asset with its economics, derived straight-line depreciation schedule, posted depreciation entries, and child assets.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid"},"as_of":{"type":"string","format":"date","description":"ISO date for expected depreciation and sync status (defaults to today)."}}}"#,
    },
    CommandSpec {
        name: "fixed_asset.register",
        summary: "Fixed asset register: one row per asset ordered by asset_number with cost, accumulated depreciation, net book value, and status, plus register totals.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","additionalProperties":false,"properties":{"status":{"type":"string","enum":["draft","active","disposed","written_off"]},"category":{"type":"string","enum":["equipment","vehicle","building","land","improvement","furniture","technology","other"]},"as_of":{"type":"string","format":"date","description":"ISO date for expected depreciation and sync status (defaults to today)."}}}"#,
    },
    CommandSpec {
        name: "fixed_asset.create",
        summary: "Create a draft fixed asset with auto-numbered asset_number (FA-0001...) unless explicitly supplied.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Prepare,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["name","cost_minor","asset_account_id"],"properties":{"asset_number":{"type":"string","minLength":1,"maxLength":64},"name":{"type":"string","minLength":1,"maxLength":200},"description":{"type":["string","null"],"maxLength":5000},"category":{"type":"string","enum":["equipment","vehicle","building","land","improvement","furniture","technology","other"]},"acquisition_source":{"type":"string","enum":["cash","bill","loan_financed","opening_balance"]},"cost_minor":{"type":"integer","minimum":1,"description":"Original asset cost in integer cents."},"salvage_value_minor":{"type":"integer","minimum":0,"description":"Estimated salvage value in integer cents (defaults to 0)."},"life_months":{"type":["integer","null"],"minimum":1,"maximum":1200},"depreciation_method":{"type":"string","enum":["straight_line","no_depreciation"]},"placed_in_service_date":{"type":["string","null"],"format":"date"},"depreciation_start_date":{"type":["string","null"],"format":"date"},"asset_account_id":{"type":"string","format":"uuid"},"accum_depr_account_id":{"type":["string","null"],"format":"uuid"},"expense_account_id":{"type":["string","null"],"format":"uuid"},"gain_loss_account_id":{"type":["string","null"],"format":"uuid"},"opening_accum_depreciation_minor":{"type":["integer","null"],"minimum":0},"opening_date":{"type":["string","null"],"format":"date"},"serial_number":{"type":["string","null"],"maxLength":200},"location":{"type":["string","null"],"maxLength":200},"assigned_to":{"type":["string","null"],"maxLength":200},"vendor_contact_id":{"type":["string","null"],"format":"uuid"},"warranty_start":{"type":["string","null"],"format":"date"},"warranty_end":{"type":["string","null"],"format":"date"},"insurance_policy_number":{"type":["string","null"],"maxLength":200},"loan_id":{"type":["string","null"],"format":"uuid"},"parent_asset_id":{"type":["string","null"],"format":"uuid"},"purchase_bill_id":{"type":["string","null"],"format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "fixed_asset.update",
        summary: "Update a fixed asset. Draft assets may update any field; active assets may update operational metadata only; disposed and written-off assets are immutable.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Prepare,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid"},"asset_number":{"type":"string","minLength":1,"maxLength":64},"name":{"type":"string","minLength":1,"maxLength":200},"description":{"type":["string","null"],"maxLength":5000},"category":{"type":"string","enum":["equipment","vehicle","building","land","improvement","furniture","technology","other"]},"acquisition_source":{"type":"string","enum":["cash","bill","loan_financed","opening_balance"]},"cost_minor":{"type":"integer","minimum":1},"salvage_value_minor":{"type":"integer","minimum":0},"life_months":{"type":["integer","null"],"minimum":1,"maximum":1200},"depreciation_method":{"type":"string","enum":["straight_line","no_depreciation"]},"placed_in_service_date":{"type":["string","null"],"format":"date"},"depreciation_start_date":{"type":["string","null"],"format":"date"},"asset_account_id":{"type":"string","format":"uuid"},"accum_depr_account_id":{"type":["string","null"],"format":"uuid"},"expense_account_id":{"type":["string","null"],"format":"uuid"},"gain_loss_account_id":{"type":["string","null"],"format":"uuid"},"opening_accum_depreciation_minor":{"type":["integer","null"],"minimum":0},"opening_date":{"type":["string","null"],"format":"date"},"serial_number":{"type":["string","null"],"maxLength":200},"location":{"type":["string","null"],"maxLength":200},"assigned_to":{"type":["string","null"],"maxLength":200},"vendor_contact_id":{"type":["string","null"],"format":"uuid"},"warranty_start":{"type":["string","null"],"format":"date"},"warranty_end":{"type":["string","null"],"format":"date"},"insurance_policy_number":{"type":["string","null"],"maxLength":200},"loan_id":{"type":["string","null"],"format":"uuid"},"parent_asset_id":{"type":["string","null"],"format":"uuid"},"purchase_bill_id":{"type":["string","null"],"format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "fixed_asset.delete",
        summary: "Permanently delete a draft fixed asset. Refuses active, disposed, or written-off assets. Person sign-off and confirmation required.",
        tier: RiskTier::Confirmed,
        person_only: true,
        permission: Permission::Post,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "fixed_asset.activate",
        summary: "Activate a draft fixed asset and post its capitalization journal entry (preview shows the capitalization entry and schedule; commit posts and activates). For cash acquisitions, requires an explicit payment_account_id. Person sign-off and confirmation required.",
        tier: RiskTier::Confirmed,
        person_only: true,
        permission: Permission::Post,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid"},"payment_account_id":{"type":["string","null"],"format":"uuid","description":"Explicit cash/bank/payment account credited when acquisition_source is cash."}}}"#,
    },
    CommandSpec {
        name: "fixed_asset.post_depreciation",
        summary: "Idempotently post all due monthly straight-line depreciation entries through through_date (defaults to today) for one active depreciable asset or all active depreciable assets, with the final month taking any rounding remainder. Person sign-off required.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Post,
        input_schema: r#"{"type":"object","additionalProperties":false,"properties":{"id":{"type":"string","format":"uuid","description":"Optional fixed asset id; omit to post due depreciation for all active depreciable assets."},"through_date":{"type":"string","format":"date","description":"ISO date through which due monthly depreciation entries are posted (defaults to today)."}}}"#,
    },
];
