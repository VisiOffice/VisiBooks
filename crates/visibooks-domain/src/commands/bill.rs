use super::{CommandSpec, RiskTier};
use crate::permissions::Permission;

pub const COMMANDS: &[CommandSpec] = &[
    CommandSpec {
        name: "bill.list",
        summary: "List the company's vendor bills newest first, optionally filtered by status, contact, issue date range, open balance, missing journal entry, or search query.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","additionalProperties":false,"properties":{"status":{"type":"string","enum":["draft","posted","void"]},"contact_id":{"type":"string","format":"uuid"},"from":{"type":"string","format":"date","description":"Inclusive start issue_date (YYYY-MM-DD)."},"to":{"type":"string","format":"date","description":"Inclusive end issue_date (YYYY-MM-DD)."},"open_only":{"type":"boolean","description":"When true, return only bills with balance_due_cents > 0."},"without_ledger_entry":{"type":"boolean","description":"When true, return only bills with no linked journal_entry_id."},"query":{"type":"string","description":"Case-insensitive substring search on bill_number, vendor_invoice_number, po_number, or contact name."},"limit":{"type":"integer","minimum":1,"maximum":500,"description":"Maximum rows to return (default 100, max 500)."}}}"#,
    },
    CommandSpec {
        name: "bill.get",
        summary: "Fetch one vendor bill with its lines, derived normalized_vendor_invoice_number, totals, and tax amounts.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "bill.create",
        summary: "Create a draft vendor bill with nested lines. Purchase-side tax rates are validated, item-line dispositions default from job segments, and totals are computed automatically.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Prepare,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["contact_id","issue_date","due_date"],"properties":{"contact_id":{"type":"string","format":"uuid"},"vendor_invoice_number":{"type":["string","null"],"maxLength":255},"po_number":{"type":["string","null"],"maxLength":100},"issue_date":{"type":"string","format":"date"},"due_date":{"type":"string","format":"date"},"currency":{"type":"string","pattern":"^[A-Za-z]{3}$","description":"3-letter ISO currency code. Defaults to USD."},"tax_cents":{"type":"integer","minimum":0,"description":"Optional header-level tax in integer cents (>= 0). Replaced by the sum of line taxes whenever line tax > 0."},"notes":{"type":["string","null"],"maxLength":10000},"external_source":{"type":["string","null"],"maxLength":200},"external_id":{"type":["string","null"],"maxLength":200},"metadata":{"type":"object","description":"Optional JSON object metadata. Defaults to {}."},"lines":{"type":"array","items":{"type":"object","additionalProperties":false,"required":["unit_price_cents"],"properties":{"account_id":{"type":["string","null"],"format":"uuid"},"item_id":{"type":["string","null"],"format":"uuid"},"disposition":{"type":["string","null"],"enum":["stock","direct_to_job",null]},"description":{"type":["string","null"],"maxLength":2000},"quantity":{"type":"string","description":"Positive decimal string with at most 4 decimals (e.g. \"1\", \"2.5\"). Defaults to \"1\"."},"unit_price_cents":{"type":"integer","minimum":0},"tax_rate_id":{"type":["string","null"],"format":"uuid"},"tax_amount_cents":{"type":"integer","minimum":0,"description":"Optional unrated line tax in cents (>= 0). Ignored when tax_rate_id is set."},"segment_id":{"type":["string","null"],"format":"uuid"},"position":{"type":"integer","minimum":0}}}}}}"#,
    },
    CommandSpec {
        name: "bill.update",
        summary: "Update a draft vendor bill. Refuses posted or void bills. When lines is provided, nested lines are replaced as a whole and totals are recomputed.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Prepare,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid"},"contact_id":{"type":"string","format":"uuid"},"vendor_invoice_number":{"type":["string","null"],"maxLength":255},"po_number":{"type":["string","null"],"maxLength":100},"issue_date":{"type":"string","format":"date"},"due_date":{"type":"string","format":"date"},"currency":{"type":"string","pattern":"^[A-Za-z]{3}$"},"tax_cents":{"type":"integer","minimum":0},"notes":{"type":["string","null"],"maxLength":10000},"external_source":{"type":["string","null"],"maxLength":200},"external_id":{"type":["string","null"],"maxLength":200},"metadata":{"type":"object"},"lines":{"type":"array","items":{"type":"object","additionalProperties":false,"required":["unit_price_cents"],"properties":{"account_id":{"type":["string","null"],"format":"uuid"},"item_id":{"type":["string","null"],"format":"uuid"},"disposition":{"type":["string","null"],"enum":["stock","direct_to_job",null]},"description":{"type":["string","null"],"maxLength":2000},"quantity":{"type":"string","description":"Positive decimal string with at most 4 decimals (e.g. \"1\", \"2.5\"). Defaults to \"1\"."},"unit_price_cents":{"type":"integer","minimum":0},"tax_rate_id":{"type":["string","null"],"format":"uuid"},"tax_amount_cents":{"type":"integer","minimum":0},"segment_id":{"type":["string","null"],"format":"uuid"},"position":{"type":"integer","minimum":0}}}}}}"#,
    },
    CommandSpec {
        name: "bill.delete",
        summary: "Permanently delete a draft vendor bill and its lines. Refuses posted or void bills. Person sign-off and confirmation required.",
        tier: RiskTier::Confirmed,
        person_only: true,
        permission: Permission::Prepare,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "bill.post",
        summary: "Post a draft vendor bill to Accounts Payable: assigns the next bill number, snapshots line tax rates, posts the balanced AP/expense/inventory/tax journal entry, records stock receipts for stock item lines, and marks the bill posted. Person sign-off and confirmation required.",
        tier: RiskTier::Confirmed,
        person_only: true,
        permission: Permission::Post,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "bill.bulk_post",
        summary: "Post multiple draft vendor bills in one confirmed batch, isolating per-bill failures in savepoints so valid drafts post while invalid or non-draft bills report structured failures. Person sign-off and confirmation required.",
        tier: RiskTier::Confirmed,
        person_only: true,
        permission: Permission::Post,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["bill_ids"],"properties":{"bill_ids":{"type":"array","minItems":1,"maxItems":500,"items":{"type":"string","format":"uuid"}}}}"#,
    },
    CommandSpec {
        name: "bill.void",
        summary: "Void a posted vendor bill, reversing its posted journal entry in place (or void-reversing into today's open period if the original period is closed), reversing its inventory movements, and clearing its balance due to 0. Person sign-off and confirmation required.",
        tier: RiskTier::Confirmed,
        person_only: true,
        permission: Permission::Post,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid"}}}"#,
    },
];
