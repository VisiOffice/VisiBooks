use super::{CommandSpec, RiskTier};
use crate::permissions::Permission;

pub const COMMANDS: &[CommandSpec] = &[
    CommandSpec {
        name: "exception_dismissal.list",
        summary: "List exception dismissals and snoozes for this company (active only by default; set include_expired=true to include expired snoozes).",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","additionalProperties":false,"properties":{"include_expired":{"type":"boolean","description":"Include expired snoozes (default false)."}}}"#,
    },
    CommandSpec {
        name: "exception_dismissal.create",
        summary: "Snooze (until snooze_until, defaulting to 7 days from today) or permanently dismiss an exception item or category. Dismissing invalidated_reconciliations or out_of_sync_assets requires a reason.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Prepare,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["category","action"],"properties":{"category":{"type":"string","enum":["overdue_ar","bills_due_soon","overdue_bills","bank_balance_drift","balance_check_unavailable","disconnected_feed","pending_bank_txn","draft_journal_entries","overdue_scheduled_invoices","overdue_scheduled_entries","invalidated_reconciliations","out_of_sync_assets","missing_receipt_backup","balance_check_mismatch"],"description":"Exception category to snooze or dismiss."},"action":{"type":"string","enum":["snoozed","dismissed"],"description":"Whether to temporarily snooze or permanently dismiss the exception."},"resource_type":{"type":"string","enum":["contact","bill","feed_account","connection","journal_entry","scheduled_invoice","scheduled_entry","reconciliation","fixed_asset","imported_transaction","invoice","payment","vendor_payment","balance_check"],"description":"Optional resource type when dismissing a specific item (must be paired with resource_id)."},"resource_id":{"type":"string","format":"uuid","description":"Optional resource UUID when dismissing a specific item (must be paired with resource_type)."},"reason":{"type":"string","maxLength":2000,"description":"Explanation for the dismissal. Required when dismissing invalidated_reconciliations or out_of_sync_assets."},"snooze_until":{"type":"string","format":"date","description":"Date (YYYY-MM-DD) through which a snooze stays active. Defaults to 7 days from today when action is snoozed; disallowed when action is dismissed."}}}"#,
    },
    CommandSpec {
        name: "exception_dismissal.delete",
        summary: "Delete an exception dismissal or snooze so matching items reappear in the exceptions queue.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Prepare,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid","description":"UUID of the exception dismissal to delete."}}}"#,
    },
];
