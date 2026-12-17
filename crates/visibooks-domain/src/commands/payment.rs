use super::{CommandSpec, RiskTier};
use crate::permissions::Permission;

pub const COMMANDS: &[CommandSpec] = &[
    CommandSpec {
        name: "payment.list",
        summary: "List the company's customer payments newest first, optionally filtered by contact, received_at date range, status, or receipt_mode.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","additionalProperties":false,"properties":{"contact_id":{"type":"string","format":"uuid"},"from":{"type":"string","format":"date","description":"Inclusive start date on received_at (YYYY-MM-DD)."},"to":{"type":"string","format":"date","description":"Inclusive end date on received_at (YYYY-MM-DD)."},"status":{"type":"string","enum":["pending","confirmed","void"]},"receipt_mode":{"type":"string","enum":["bank_deposit","clearing"]},"limit":{"type":"integer","minimum":1,"maximum":500,"description":"Maximum rows to return (default 100, max 500)."}}}"#,
    },
    CommandSpec {
        name: "payment.get",
        summary: "Fetch one customer payment with its active applications and voided application history.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "payment.record",
        summary: "Record a customer payment without posting a journal entry. Set receipt_mode to bank_deposit (default, A/R relief comes from categorizing the bank deposit) or clearing (applying posts Dr clearing net of fee / Dr fee / Cr A/R).",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Prepare,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["contact_id","received_at","amount_cents"],"properties":{"contact_id":{"type":"string","format":"uuid"},"received_at":{"type":"string","description":"ISO-8601 timestamp or YYYY-MM-DD date when the payment was received."},"amount_cents":{"type":"integer","minimum":1},"currency":{"type":"string","pattern":"^[A-Za-z]{3}$","description":"3-letter ISO currency code. Defaults to USD."},"method":{"type":"string","enum":["cash","check","ach","wire","card","other"],"description":"Payment method. Defaults to other."},"status":{"type":"string","enum":["pending","confirmed"],"description":"Initial payment status. Defaults to confirmed."},"receipt_mode":{"type":"string","enum":["bank_deposit","clearing"],"description":"Whether A/R relief comes from the bank deposit (bank_deposit, default) or from this payment posting through clearing (clearing)."},"payment_reference":{"type":["string","null"],"maxLength":200},"notes":{"type":["string","null"],"maxLength":10000},"gross_amount_cents":{"type":["integer","null"],"minimum":1},"fee_cents":{"type":"integer","minimum":0,"description":"Processor fee deducted before deposit in integer cents. Defaults to 0."},"fee_account_id":{"type":["string","null"],"format":"uuid","description":"Expense account for processor fees (required when fee_cents > 0 and receipt_mode is clearing)."},"fee_description":{"type":["string","null"],"maxLength":200},"processor":{"type":["string","null"],"maxLength":100},"processor_id":{"type":["string","null"],"maxLength":200},"originated_from":{"type":["string","null"],"maxLength":100,"description":"Generic source identifier used to avoid echoing webhooks back to the originating system."},"external_source":{"type":["string","null"],"maxLength":200},"external_id":{"type":["string","null"],"maxLength":200}}}"#,
    },
    CommandSpec {
        name: "payment.update",
        summary: "Update a non-void customer payment (including confirming a pending payment). Financial fields cannot be modified after a clearing journal entry has posted, and contact_id/receipt_mode cannot change while active applications exist.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Prepare,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid"},"contact_id":{"type":"string","format":"uuid"},"received_at":{"type":"string","description":"ISO-8601 timestamp or YYYY-MM-DD date."},"amount_cents":{"type":"integer","minimum":1},"currency":{"type":"string","pattern":"^[A-Za-z]{3}$"},"method":{"type":"string","enum":["cash","check","ach","wire","card","other"]},"status":{"type":"string","enum":["pending","confirmed"]},"receipt_mode":{"type":"string","enum":["bank_deposit","clearing"]},"payment_reference":{"type":["string","null"],"maxLength":200},"notes":{"type":["string","null"],"maxLength":10000},"gross_amount_cents":{"type":["integer","null"],"minimum":1},"fee_cents":{"type":"integer","minimum":0},"fee_account_id":{"type":["string","null"],"format":"uuid"},"fee_description":{"type":["string","null"],"maxLength":200},"processor":{"type":["string","null"],"maxLength":100},"processor_id":{"type":["string","null"],"maxLength":200},"originated_from":{"type":["string","null"],"maxLength":100},"external_source":{"type":["string","null"],"maxLength":200},"external_id":{"type":["string","null"],"maxLength":200}}}"#,
    },
    CommandSpec {
        name: "payment.apply",
        summary: "Apply a confirmed customer payment (or atomically record a confirmed payment and apply it when payment_id is omitted) to one or more posted invoices of the same customer. Recomputes invoice paid/balance due without touching document totals, and posts Dr clearing / Dr fee / Cr A/R iff the payment's receipt_mode is clearing.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Post,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["applications"],"properties":{"payment_id":{"type":["string","null"],"format":"uuid","description":"Existing confirmed payment to apply. Omit to record a new confirmed payment and apply it atomically."},"applications":{"type":"array","minItems":1,"items":{"type":"object","additionalProperties":false,"required":["invoice_id","amount_cents"],"properties":{"invoice_id":{"type":"string","format":"uuid"},"amount_cents":{"type":"integer","minimum":1}}}},"applied_on":{"type":["string","null"],"format":"date","description":"Accounting date for the application (YYYY-MM-DD). Defaults to the payment's received_at date."},"contact_id":{"type":["string","null"],"format":"uuid","description":"Optional customer id when recording a new payment; defaults to the invoices' customer."},"received_at":{"type":["string","null"],"description":"Timestamp or YYYY-MM-DD date when recording a new payment; defaults to now."},"amount_cents":{"type":["integer","null"],"minimum":1,"description":"Total payment amount when recording a new payment; defaults to the sum of applications."},"currency":{"type":["string","null"],"pattern":"^[A-Za-z]{3}$"},"method":{"type":["string","null"],"enum":["cash","check","ach","wire","card","other"]},"receipt_mode":{"type":["string","null"],"enum":["bank_deposit","clearing"],"description":"Receipt mode for a newly recorded payment (defaults to bank_deposit). Cannot override an existing payment's receipt_mode."},"payment_reference":{"type":["string","null"],"maxLength":200},"notes":{"type":["string","null"],"maxLength":10000},"gross_amount_cents":{"type":["integer","null"],"minimum":1},"fee_cents":{"type":["integer","null"],"minimum":0},"fee_account_id":{"type":["string","null"],"format":"uuid"},"fee_description":{"type":["string","null"],"maxLength":200},"processor":{"type":["string","null"],"maxLength":100},"processor_id":{"type":["string","null"],"maxLength":200},"originated_from":{"type":["string","null"],"maxLength":100},"external_source":{"type":["string","null"],"maxLength":200},"external_id":{"type":["string","null"],"maxLength":200},"imported_transaction_id":{"type":["string","null"],"format":"uuid","description":"Optional bank transaction id recorded in application evidence and event lineage."},"evidence":{"type":["object","null"],"description":"Optional structured evidence merged onto the created payment_applications."}}}"#,
    },
    CommandSpec {
        name: "payment.unapply",
        summary: "Void a single active payment application (preserving it as history) and recompute the invoice's paid and balance due amounts.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Post,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["application_id"],"properties":{"application_id":{"type":"string","format":"uuid"},"reason":{"type":["string","null"],"maxLength":200,"description":"Reason for voiding the application (defaults to \"unapplied\")."}}}"#,
    },
    CommandSpec {
        name: "payment.void",
        summary: "Void a pending or confirmed customer payment: voids every active application with reason payment_voided, recomputes affected invoice balances, and reverses any posted clearing journal entry using the single period rule. Control permission, person sign-off, and confirmation required.",
        tier: RiskTier::Confirmed,
        person_only: true,
        permission: Permission::Control,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid"},"reason":{"type":["string","null"],"maxLength":200,"description":"Optional audit reason (e.g. voided, returned)."},"reversal_date":{"type":["string","null"],"format":"date","description":"Optional reversal date when the original entry's period is closed (defaults to today)."}}}"#,
    },
    CommandSpec {
        name: "payment.post_gl",
        summary: "Retry posting the clearing GL entry (Dr clearing net of fee / Dr fee / Cr A/R) for an applied clearing payment whose GL posting failed. Idempotent: refuses if already posted.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Post,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid"}}}"#,
    },
];
