use super::{CommandSpec, RiskTier};
use crate::permissions::Permission;

pub const COMMANDS: &[CommandSpec] = &[
    CommandSpec {
        name: "invoice.list",
        summary: "List the company's customer invoices newest first, optionally filtered by status, contact, issue date range, open balance, missing journal entry, or search query. Never hides invoices by contact type.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","additionalProperties":false,"properties":{"status":{"type":"string","enum":["draft","posted","void"]},"contact_id":{"type":"string","format":"uuid"},"from":{"type":"string","format":"date","description":"Inclusive start issue_date (YYYY-MM-DD)."},"to":{"type":"string","format":"date","description":"Inclusive end issue_date (YYYY-MM-DD)."},"open_only":{"type":"boolean","description":"When true, return only invoices with balance_due_cents > 0."},"without_ledger_entry":{"type":"boolean","description":"When true, return only invoices with no linked journal_entry_id."},"query":{"type":"string","description":"Case-insensitive substring search on invoice_number or contact name."},"limit":{"type":"integer","minimum":1,"maximum":500,"description":"Maximum rows to return (default 100, max 500)."}}}"#,
    },
    CommandSpec {
        name: "invoice.get",
        summary: "Fetch one customer invoice with its lines, resolved totals, and tax amounts.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "invoice.create",
        summary: "Create a draft customer invoice with nested lines. Lines resolve service defaults (unit price, revenue account, tax rate) and fall back to default_tax_rate_id when they set none; totals and per-line taxes are computed automatically.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Prepare,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["contact_id","issue_date","due_date"],"properties":{"contact_id":{"type":"string","format":"uuid"},"invoice_number":{"type":["string","null"],"maxLength":100,"description":"Optional on drafts (assigned at posting if omitted). Unique per company when set."},"issue_date":{"type":"string","format":"date"},"due_date":{"type":"string","format":"date"},"currency":{"type":"string","pattern":"^[A-Za-z]{3}$","description":"3-letter ISO currency code. Defaults to USD."},"default_tax_rate_id":{"type":["string","null"],"format":"uuid","description":"Optional sales tax rate applied to lines that set no tax rate (and whose service sets none)."},"discount_cents":{"type":"integer","minimum":0,"description":"Invoice-level discount in integer cents (>= 0). Defaults to 0."},"notes":{"type":["string","null"],"maxLength":10000},"source":{"type":["string","null"],"maxLength":200},"external_id":{"type":["string","null"],"maxLength":200},"lines":{"type":"array","items":{"type":"object","additionalProperties":false,"required":["description"],"properties":{"description":{"type":"string","minLength":1,"maxLength":2000},"quantity":{"type":"string","description":"Positive decimal string with at most 4 decimals (e.g. \"1\", \"2.5\"). Defaults to \"1\"."},"unit_price_cents":{"type":["integer","null"],"description":"Unit price in integer cents (any sign). Optional when service_id provides a default_unit_price_cents."},"position":{"type":"integer","minimum":0},"service_id":{"type":["string","null"],"format":"uuid"},"tax_rate_id":{"type":["string","null"],"format":"uuid"},"revenue_account_id":{"type":["string","null"],"format":"uuid"},"segment_id":{"type":["string","null"],"format":"uuid"},"source":{"type":["string","null"],"maxLength":200},"external_id":{"type":["string","null"],"maxLength":200}}}}}}"#,
    },
    CommandSpec {
        name: "invoice.update",
        summary: "Update a draft customer invoice. Refuses posted or void invoices. When lines is provided, nested lines are replaced as a whole and totals are recomputed.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Prepare,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid"},"contact_id":{"type":"string","format":"uuid"},"invoice_number":{"type":["string","null"],"maxLength":100},"issue_date":{"type":"string","format":"date"},"due_date":{"type":"string","format":"date"},"currency":{"type":"string","pattern":"^[A-Za-z]{3}$"},"default_tax_rate_id":{"type":["string","null"],"format":"uuid"},"discount_cents":{"type":"integer","minimum":0},"notes":{"type":["string","null"],"maxLength":10000},"source":{"type":["string","null"],"maxLength":200},"external_id":{"type":["string","null"],"maxLength":200},"lines":{"type":"array","items":{"type":"object","additionalProperties":false,"required":["description"],"properties":{"description":{"type":"string","minLength":1,"maxLength":2000},"quantity":{"type":"string","description":"Positive decimal string with at most 4 decimals (e.g. \"1\", \"2.5\"). Defaults to \"1\"."},"unit_price_cents":{"type":["integer","null"],"description":"Unit price in integer cents (any sign). Optional when service_id provides a default_unit_price_cents."},"position":{"type":"integer","minimum":0},"service_id":{"type":["string","null"],"format":"uuid"},"tax_rate_id":{"type":["string","null"],"format":"uuid"},"revenue_account_id":{"type":["string","null"],"format":"uuid"},"segment_id":{"type":["string","null"],"format":"uuid"},"source":{"type":["string","null"],"maxLength":200},"external_id":{"type":["string","null"],"maxLength":200}}}}}}"#,
    },
    CommandSpec {
        name: "invoice.delete",
        summary: "Permanently delete a draft customer invoice and its lines. Refuses posted or void invoices. Person sign-off and confirmation required.",
        tier: RiskTier::Confirmed,
        person_only: true,
        permission: Permission::Prepare,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "invoice.post",
        summary: "Post a draft customer invoice to the general ledger: assigns a sequential number if blank, snapshots line tax rates, posts the balanced AR/revenue/tax/discount journal entry, generates a payment token, and marks the invoice posted. Person sign-off and confirmation required.",
        tier: RiskTier::Confirmed,
        person_only: true,
        permission: Permission::Post,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "invoice.void",
        summary: "Void a posted customer invoice, reversing its posted journal entry and clearing its balance due. Refuses non-posted invoices and invoices with active payment or credit applications. Person sign-off and confirmation required.",
        tier: RiskTier::Confirmed,
        person_only: true,
        permission: Permission::Post,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid"}}}"#,
    },
];
