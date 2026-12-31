use super::{CommandSpec, NO_INPUT, RiskTier};
use crate::permissions::Permission;

pub const COMMANDS: &[CommandSpec] = &[
    CommandSpec {
        name: "settings.get",
        summary: "Read the company's ledger, AI and agent pause settings (returns defaults when no row exists).",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: NO_INPUT,
    },
    CommandSpec {
        name: "settings.update",
        summary: "Update company-wide ledger, AI, and receivables posting account settings. Use agents.pause / agents.resume to pause or resume agents.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","additionalProperties":false,"properties":{"default_basis":{"type":"string","enum":["accrual","cash"]},"books_kept_elsewhere":{"type":"boolean"},"ai_enabled":{"type":"boolean"},"ai_categorization_enabled":{"type":"boolean"},"ai_narratives_enabled":{"type":"boolean"},"segmentation_enabled":{"type":"boolean"},"require_full_classification":{"type":"boolean"},"transfer_match_window_days":{"type":"integer","minimum":0,"maximum":365,"description":"Maximum calendar days between opposite-signed feed rows to auto-suggest a transfer match (default 3)."},"ar_account_id":{"type":["string","null"],"format":"uuid","description":"Accounts Receivable asset account used when posting invoices."},"tax_payable_account_id":{"type":["string","null"],"format":"uuid","description":"Default Tax Payable liability account used when posting invoice sales tax."},"sales_discounts_account_id":{"type":["string","null"],"format":"uuid","description":"Sales Discounts contra-revenue account used when posting discounted invoices."},"default_revenue_account_id":{"type":["string","null"],"format":"uuid","description":"Default Revenue account used for invoice lines with no explicit revenue_account_id."},"default_gain_loss_account_id":{"type":["string","null"],"format":"uuid","description":"Optional default gain/loss account used for fixed asset disposals when not specified on the asset or disposal call."},"ap_account_id":{"type":["string","null"],"format":"uuid","description":"Accounts Payable liability account (sub_type accounts_payable) used when posting bills."},"payment_clearing_account_id":{"type":["string","null"],"format":"uuid","description":"Asset account used as payment clearing for clearing-mode customer payments. When unset, an active asset named Undeposited* is used; nothing is created automatically."},"auto_send_on_post":{"type":"boolean","description":"Automatically email posted customer invoices to the contact on post (default false)."},"processing_fee_account_id":{"type":["string","null"],"format":"uuid","description":"Expense account used for payment processor fees during Stripe Connect payout settlement. When unset, an active expense account whose name contains 'processing fee' is used; nothing is created automatically."},"receipt_coverage_exclusion_patterns":{"type":["array","null"],"maxItems":100,"items":{"type":"string","minLength":1,"maxLength":256},"description":"Optional per-company list of case-insensitive regex patterns excluding bank/card transactions from 30-day receipt coverage. Pass null to restore built-in generic defaults; pass an empty array to disable exclusions."},"recurring_auto_post_enabled":{"type":"boolean","description":"Allow the background scheduler to auto-post due recurring journal entries whose own auto_post flag is true (default true)."},"autopilot_enabled":{"type":"boolean","description":"Allow the nightly autopilot pass to run for this company when books are open and not kept elsewhere (default false)."},"enabled_optional_checks":{"type":"array","items":{"type":"string"},"uniqueItems":true,"description":"Optional ledger invariant checks opted into for this company (off by default). Available optional checks: unused_accounts."}}}"#,
    },
    CommandSpec {
        name: "agents.pause",
        summary: "Pause all agent commands for this company until resumed by a person. Any accountant can pull this brake; resuming needs an admin.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Control,
        input_schema: NO_INPUT,
    },
    CommandSpec {
        name: "agents.resume",
        summary: "Resume agent commands for this company.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Admin,
        input_schema: NO_INPUT,
    },
    CommandSpec {
        name: "capabilities.get",
        summary: "Return protocol capability flags supported by this server.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: NO_INPUT,
    },
    CommandSpec {
        name: "inbox_address.get",
        summary: "Check whether this company has an active receipt inbox address. The full address is returned only on create or rotate.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: NO_INPUT,
    },
    CommandSpec {
        name: "inbox_address.create",
        summary: "Create a receipt inbox address for this company. The full address is returned once; only its hash is stored.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Post,
        input_schema: NO_INPUT,
    },
    CommandSpec {
        name: "inbox_address.rotate",
        summary: "Rotate this company's receipt inbox address. The old address stops resolving immediately; the new address is returned once.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Post,
        input_schema: NO_INPUT,
    },
];
