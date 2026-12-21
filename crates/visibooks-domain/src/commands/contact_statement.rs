use super::{CommandSpec, RiskTier};
use crate::permissions::Permission;

pub const COMMANDS: &[CommandSpec] = &[
    CommandSpec {
        name: "contact_statement.pdf",
        summary: "Render one contact's statement of account as a PDF (opening balance, application-based period activity, closing balance, and as-of aging) and return a short-lived signed download URL.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["contact_id"],"properties":{"contact_id":{"type":"string","format":"uuid"},"from":{"type":"string","format":"date","description":"Inclusive start date (YYYY-MM-DD). Defaults to the earliest of the first of the month and the oldest open invoice's issue date as of `to`."},"to":{"type":"string","format":"date","description":"Inclusive end/as-of date (YYYY-MM-DD). Defaults to today."},"currency":{"type":"string","pattern":"^[A-Za-z]{3}$","description":"3-letter ISO currency code. Defaults to USD."},"include_ap":{"type":"boolean","description":"Include Accounts Payable section for vendor/both contacts (default false; never included by default on customer statements)."}}}"#,
    },
    CommandSpec {
        name: "contact_statement.send",
        summary: "Email one customer's statement PDF (AR only; never includes AP) with merge-tag subject/message rendering, recording an email_outbox row and a contact_statement_email_sent event and counting against the company's daily email cap. Defaults to the contact's email when `to` is omitted. In MCP, runs dry-run by default unless `dry_run: false` is passed.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Post,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["contact_id"],"properties":{"contact_id":{"type":"string","format":"uuid"},"to":{"type":["array","null"],"items":{"type":"string"},"description":"Optional recipient email addresses; defaults to the contact's primary email when omitted."},"cc":{"type":["array","null"],"items":{"type":"string"},"description":"Optional CC email addresses."},"subject":{"type":["string","null"],"maxLength":500,"description":"Optional subject template supporting {{ company_name }}, {{ customer_name }}, {{ contact_name }}, {{ statement_date }}, {{ from_date }}, {{ to_date }}, {{ currency }}, {{ total_due }}, {{ overdue_amount }}. Defaults to \"Statement from {{ company_name }}\"."},"message":{"type":["string","null"],"maxLength":20000,"description":"Optional message template supporting the same merge tags; unknown tags are left as typed."},"from":{"type":"string","format":"date","description":"Inclusive statement start date (YYYY-MM-DD). Defaults to the oldest open invoice's issue date (or first of the month)."},"as_of":{"type":"string","format":"date","description":"Inclusive statement end/as-of date (YYYY-MM-DD). Defaults to today."},"currency":{"type":"string","pattern":"^[A-Za-z]{3}$","description":"3-letter ISO currency code. Defaults to USD."}}}"#,
    },
    CommandSpec {
        name: "contact_statement.bulk_send",
        summary: "Email customer statement PDFs (AR only) to a batch of contacts. Skips missing, archived, non-customer, and no-email contacts, stops at the company's daily email cap, and reports every sent and skipped contact. Person sign-off and confirmation required.",
        tier: RiskTier::Confirmed,
        person_only: true,
        permission: Permission::Post,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["contact_ids"],"properties":{"contact_ids":{"type":"array","minItems":1,"maxItems":200,"items":{"type":"string","format":"uuid"}},"from":{"type":"string","format":"date","description":"Optional inclusive statement start date (YYYY-MM-DD). When omitted, each contact defaults to the oldest open invoice's issue date (or first of the month)."},"to":{"type":"string","format":"date","description":"Inclusive statement end/as-of date (YYYY-MM-DD). Defaults to today."},"currency":{"type":"string","pattern":"^[A-Za-z]{3}$","description":"3-letter ISO currency code. Defaults to USD."},"cc":{"type":["array","null"],"items":{"type":"string"},"description":"Optional CC email addresses included on every sent statement."},"subject":{"type":["string","null"],"maxLength":500,"description":"Optional subject template supporting statement merge tags."},"message":{"type":["string","null"],"maxLength":20000,"description":"Optional message template supporting statement merge tags."}}}"#,
    },
];
