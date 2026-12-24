use super::{CommandSpec, RiskTier};
use crate::permissions::Permission;

pub const COMMANDS: &[CommandSpec] = &[
    CommandSpec {
        name: "bank_transaction.invoice_candidates",
        summary: "List up to 10 open posted customer invoices matching a pending positive bank deposit's currency (narrowed to the row's contact if set), ranked by amount closeness then due-date closeness with the signed difference shown on each (no $1 cutoff), plus up to 5 same-customer multi-invoice exact-sum groups (2-4 invoices).",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid","description":"Imported bank/card transaction ID."},"limit":{"type":"integer","minimum":1,"maximum":10,"default":10,"description":"Maximum single-invoice candidates to return (default 10, max 10)."}}}"#,
    },
    CommandSpec {
        name: "bank_transaction.apply_invoice_payment",
        summary: "Match a pending positive bank deposit to one or more posted customer invoices of the same customer and currency in one transaction: records a confirmed bank_deposit payment, creates the payment applications, recomputes invoice balances, and categorizes the bank row through categorize_row (Dr bank / Cr A/R). Any non-zero difference between deposit and applied total must be handled explicitly as unapplied (overpayment left as unapplied customer credit on Cr A/R) or write_off to a named active non-control GL account (no $1 tolerance). Person sign-off with posting permission required.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Post,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id","applications"],"properties":{"id":{"type":"string","format":"uuid","description":"Pending positive imported bank transaction ID."},"applications":{"type":"array","minItems":1,"description":"One or more posted invoices of the same customer and currency to settle from this deposit.","items":{"type":"object","additionalProperties":false,"required":["invoice_id","amount_cents"],"properties":{"invoice_id":{"type":"string","format":"uuid"},"amount_cents":{"type":"integer","minimum":1}}}},"difference_handling":{"type":["string","null"],"enum":["unapplied","write_off",null],"description":"Required whenever deposit != sum(applications); omitted on exact match. unapplied leaves an overpayment as unapplied customer credit on the payment (Cr A/R); write_off books the positive or negative difference to write_off_account_id."},"write_off_account_id":{"type":["string","null"],"format":"uuid","description":"Required when difference_handling is write_off; must be an active non-AR/AP GL account distinct from the bank account."},"memo":{"type":["string","null"],"maxLength":500,"description":"Optional journal entry memo; defaults to Payment for Invoice(s) ..."},"notes":{"type":["string","null"],"maxLength":10000,"description":"Optional payment note; defaults to \"Matched from bank feed\"."},"period_id":{"type":["string","null"],"format":"uuid","description":"Optional open period ID; otherwise resolves or auto-creates the calendar-month period for posted_on."}}}"#,
    },
    CommandSpec {
        name: "bank_transaction.apply_payment_return",
        summary: "Record a bounced customer deposit from a pending negative bank row whose amount equals a confirmed unrefunded customer payment: voids every active application with reason payment_returned and voided_on set for cash-basis stability, voids the payment, recomputes affected invoice balances, emits payment_voided with reason returned, and categorizes the bank row Dr A/R / Cr bank through categorize_row. Person sign-off, control permission, and confirmation required.",
        tier: RiskTier::Confirmed,
        person_only: true,
        permission: Permission::Control,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id","payment_id"],"properties":{"id":{"type":"string","format":"uuid","description":"Pending negative imported bank transaction ID (bounced deposit)."},"payment_id":{"type":"string","format":"uuid","description":"Confirmed, unrefunded customer payment whose amount matches |transaction amount|."},"memo":{"type":["string","null"],"maxLength":500,"description":"Optional journal entry memo; defaults to Returned payment for Invoice(s) ..."},"period_id":{"type":["string","null"],"format":"uuid","description":"Optional open period ID; otherwise resolves or auto-creates the calendar-month period for posted_on."}}}"#,
    },
];
