//! MCP over HTTP (JSON-RPC 2.0). Tools are generated from the command
//! registry and named via [`visibooks_domain::verb_map`]: an agent sees
//! exactly the commands its key allows, and person-only commands never appear.
//!
//! Mapped commands are advertised in `tools/list` under their legacy Rails
//! verb name (e.g. `get_snapshot`), while `tools/call` accepts both the Rails
//! verb name and the generated `<area>_<verb>` name (e.g. `report_snapshot`).
//! Unmapped commands continue to use their generated `<area>_<verb>` name.

use axum::Json;
use axum::extract::State;
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use uuid::Uuid;
use visibooks_domain::commands::{self, CommandSpec, RiskTier};
use visibooks_domain::verb_map::{self, VerbMapping, VerbStatus};
use visibooks_store::accounts;

use crate::auth::Authenticated;
use crate::commands::{CommandError, Mode, allowed};
use crate::{Actor, AppState};

pub const PROTOCOL_VERSION: &str = "2025-06-18";

const ENTITY_PROP_DESCRIPTION: &str =
    "Optional legacy Rails parameter; accepted and ignored because API keys are scoped to a single company.";

pub fn tool_name(spec: &CommandSpec) -> String {
    spec.name.replace('.', "_")
}

fn verb_description(spec: &CommandSpec, mapping: &VerbMapping) -> String {
    let base = match mapping.verb {
        "list_pending_transactions" => {
            "The categorization inbox: pending imported bank/card transactions not yet posted to the ledger. Filter by feed_account_id, account_id, date range (since/until or from/to), exact amount_minor/amount_cents, or q/query (description search). Negative amounts are money out."
        }
        "propose_journal_entry" => {
            "Queue a balanced journal entry for human review. Nothing posts until approved by a person."
        }
        "propose_reversal" => {
            "Queue a reversal of a posted journal entry for human review. Nothing posts until approved by a person."
        }
        "propose_closing_entry" => {
            "Compute and queue a year-end closing entry zeroing P&L accounts through close_date and allocating net income to equity splits summing to 100%. Nothing posts until approved by a person."
        }
        "categorize_transactions" => {
            "Propose categorizations for 1-200 pending bank transactions (each pairing transaction_id with account_number or account_id, plus optional memo/contact_id). Dry run (default) returns per-item results[] carrying ok: true + would_post lines or ok: false + code/error; passing dry_run=false with a rationale requires every item to pass and queues a categorization proposal for human approval (nothing posts until approved)."
        }
        "propose_automation" => {
            "Propose a deterministic categorization rule (categorize or ignore) for human review. Validates the rule, previews current pending matches, and queues it in Review; approval activates the exact rule with auto_apply enabled."
        }
        "transfer_link" => {
            "Pair two pending bank/card transactions from different feeds with exact opposite amounts as a transfer. Validates both rows and previews the exact transfer journal entry (Dr receiving GL, Cr sending GL); passing dry_run=false with a rationale queues a transfer_link proposal for human approval (nothing posts until approved)."
        }
        "get_match_candidates" => {
            "Posted journal entries that could correspond to a pending bank transaction (same amount on the correct side of the feed's GL account, ±7 days, unclaimed on that GL account). Use before match_transaction."
        }
        "match_transaction" => {
            "Link a pending bank transaction to an existing posted journal entry under policy MATCH_EXISTING_ENTRY_V1 (no new entry is created). Use get_match_candidates first; only match when the entry genuinely represents this bank line."
        }
        "post_invoice" => {
            "Preview posting a draft customer invoice (returning would_debit_ar_minor and the exact journal entry that would post). Passing dry_run=false queues an invoice_post proposal for human approval; nothing posts to the ledger until a person approves."
        }
        "get_business_context" => {
            "Read business facts previously supplied by the owner. Call before repeating a question or making a judgment that depends on owner intent. Without context_key, returns only reusable entity-wide memory. With an exact context_key, also returns a pending question or once-only answer so you can poll a decision you requested."
        }
        "ask_owner" => {
            "Queue one concise, owner-language question in VisiBooks Review when a real business fact changes the accounting treatment and cannot be learned from the books or remembered context. Do not guess. Use a stable context_key so retries deduplicate, explain why_it_matters, and poll get_business_context with that key for the answer."
        }
        "record_owner_decision" => {
            "Record business context ONLY after the owner directly stated the answer in the current conversation. Never infer or manufacture owner intent. source_note must say where/when it was stated; provenance remains visibly agent_reported. Use entity memory for a durable policy-like fact, or once for a single decision."
        }
        "issue_to_job" => {
            "Consume held stock onto a job segment (segment type code \"job\"): Dr COGS tagged with the job, Cr inventory, costed at weighted average under an item lock. If provisionally_costed is true, nothing (or not enough) was on the shelf and the job carries an estimate until the missing receipt is recorded."
        }
        "count_inventory" => {
            "Record a physical shelf count (>= 0) on a date under one item lock. A count that agrees posts nothing and returns matched: true while recording an inventory_counted event; a variance posts an adjustment against offset_account_id (defaults to Inventory Adjustments)."
        }
        "adjust_inventory" => {
            "Adjust stock quantity up or down under an item lock (shrinkage, damage, found stock). Negative removes stock at weighted-average shelf cost; positive adds stock at unit_cost_minor/unit_cost_cents, else current shelf average, else item default cost. Defaults offset to Inventory Adjustments (never an inventory account)."
        }
        "acknowledge_transactions" => {
            "Acknowledge provider status/amount disagreements on handled bank/card transactions (e.g. an authorization hold the provider later reported as void or settled at another amount) after verifying against the statement. Silences provider_agrees_with_the_row only for that exact provider status and amount."
        }
        "apply_customer_payment" => {
            "Record a confirmed customer payment (or apply an existing payment_id) to one or more posted invoices of the same customer, closing them in the subledger. Defaults to receipt_mode=bank_deposit (no GL entry; A/R relief comes from categorizing the bank deposit). Pass receipt_mode=clearing (or post_gl=true) only when this payment is received into clearing before deposit. Dry-run by default: previews balance before/after and flags invoices with no journal entry (gl_recorded=false)."
        }
        "apply_vendor_payment" => {
            "Record a new confirmed vendor payment and apply it to one or more posted bills of the same vendor in one transaction, or draw down an existing vendor payment's unapplied remainder (vendor_payment_id), or record a typed duplicate payment as credit on account (duplicate_of_vendor_payment_id, where applications may be empty). Enforces single vendor and matching currency, does NOT post to the ledger by default (posts_to_ledger=false), and defaults notify_vendor to false (notify_vendor=true is refused; remittance emails belong to Payvy). Dry-run by default: previews each bill's number, issue date, total, balance before/after, over_applies, gl_recorded, plus totals, unapplied amount, and count of bills without a ledger entry."
        }
        "get_ar_aging" => {
            "As-of aging of open posted invoices (from posted invoices on or before as_of and active payment applications dated on or before as_of), bucketed current / 1-30 / 31-60 / 61-90 / 91+, grouped by currency, with per-invoice rows, per-customer rollups (including counts of invoices with no journal entry), separate unapplied payments (never netted into buckets), and A/R control account tie-out. Buckets run off due_date by default rather than issue_date; check issue_date_collapsed and issue_date_top_share before trusting date_basis=issue_date. Read-only."
        }
        "get_clearing_candidates" => {
            "Payments already posted through payment clearing whose money has not yet been seen arriving in (or leaving) the bank. Use before settle_clearing. Returns up to 10 single candidates within ±14 days scored by amount gap, days apart, and contact match, plus groups: same-contact same-day payments summing to this row exactly up to 180 days back (e.g. one check paying several invoices); pass a group's payment_ids to settle_clearing together."
        }
        "settle_clearing" => {
            "Record that this pending bank transaction is the money for payments already sitting in payment clearing: Dr bank / Cr clearing for inflows, or the reverse for outflows. The selected payments must total |transaction amount| exactly — clearing exists to come back to zero. Do NOT use when the bank row is the first anyone has heard of the money: that is apply_customer_payment."
        }
        "get_contact_statement" => {
            "Customer statement of account: opening balance, application-based in-range lines with running balance (unapplied payment remainders appear as their own unapplied_payment lines), closing balance (= balance_due_cents, one number everywhere), and as-of aging. Pass contact_id for one customer or contact_ids for a group (returns per-contact statements plus total_balance_due_cents and total_overdue_cents). from defaults to the oldest open invoice's issue date (or first of month); to defaults to today. AP section is omitted unless include_ap=true. Read-only."
        }
        "send_contact_statement" => {
            "Email one customer's statement PDF (AR only; never includes AP) with merge-tag subject/message rendering, writing email_outbox and a contact_statement_email_sent event and counting against the company's daily email cap. Recipients default to the contact's email. Show the preview to the owner and pass dry_run=false only on their explicit go-ahead."
        }
        "get_vendor" => {
            "One vendor, whole: what is owed (open non-void bills oldest first with balances and gl_recorded flag), what has been paid recently and against which bills, what the vendor is holding (credit_on_account_cents and each source payment with its unapplied remainder), and net_due_cents = max(balance_due_cents - credit_on_account_cents, 0). Address by contact_id or by name (resolved via explicit merchant mapping, literal match, optional email_from sender address, and normalized containment). Commitments and bill-inbox documents move to Payvy and are omitted. Read-only."
        }
        _ => spec.summary,
    };
    base.to_owned()
}

fn verb_base_schema(spec: &CommandSpec, mapping: &VerbMapping) -> Value {
    match mapping.verb {
        "list_pending_transactions" => json!({
            "type": "object",
            "properties": {
                "feed_account_id": { "type": "string", "format": "uuid" },
                "account_id": { "type": "string", "format": "uuid" },
                "since": { "type": "string", "format": "date", "description": "Inclusive start date (Rails alias for from)." },
                "until": { "type": "string", "format": "date", "description": "Inclusive end date (Rails alias for to)." },
                "from": { "type": "string", "format": "date" },
                "to": { "type": "string", "format": "date" },
                "amount_minor": { "type": "integer", "description": "Exact signed amount in cents (Rails alias for amount_cents)." },
                "amount_cents": { "type": "integer" },
                "q": { "type": "string", "description": "Case-insensitive description substring search (Rails alias for query)." },
                "query": { "type": "string" },
                "cursor": { "type": "string" },
                "limit": { "type": "integer", "minimum": 1, "maximum": 500, "default": 100 }
            }
        }),
        "propose_journal_entry" => json!({
            "type": "object",
            "required": ["entry_date", "rationale", "lines"],
            "properties": {
                "title": {
                    "type": ["string", "null"],
                    "maxLength": 120,
                    "description": "Optional short summary for review screens."
                },
                "entry_date": { "type": "string", "format": "date" },
                "period_id": { "type": "string", "format": "uuid" },
                "memo": { "type": ["string", "null"] },
                "rationale": {
                    "type": "string",
                    "minLength": 10,
                    "maxLength": 2000,
                    "description": "Required explanation for the human reviewer (10-2000 characters)."
                },
                "entry_type": { "type": "string", "enum": ["standard", "adjusting"] },
                "contact_id": { "type": ["string", "null"], "format": "uuid" },
                "lines": {
                    "type": "array",
                    "minItems": 2,
                    "items": {
                        "type": "object",
                        "properties": {
                            "account_number": { "type": "string", "description": "Account number (provide account_number or account_id)." },
                            "account_id": { "type": "string", "format": "uuid", "description": "Account UUID (provide account_id or account_number)." },
                            "debit_minor": { "type": "integer", "minimum": 0, "description": "Debit amount in integer cents (Rails style)." },
                            "credit_minor": { "type": "integer", "minimum": 0, "description": "Credit amount in integer cents (Rails style)." },
                            "side": { "type": "string", "enum": ["debit", "credit"], "description": "Line side (native style; pair with amount)." },
                            "amount": { "type": "integer", "minimum": 1, "description": "Positive amount in integer cents (native style; pair with side)." },
                            "memo": { "type": ["string", "null"] },
                            "contact_id": { "type": ["string", "null"], "format": "uuid" },
                            "position": { "type": "integer" },
                            "segments": {
                                "type": "array",
                                "items": {
                                    "type": "object",
                                    "required": ["segment_type_id", "segment_id"],
                                    "properties": {
                                        "segment_type_id": { "type": "string", "format": "uuid" },
                                        "segment_id": { "type": "string", "format": "uuid" }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }),
        "propose_reversal" => json!({
            "type": "object",
            "required": ["journal_entry_id", "rationale"],
            "properties": {
                "title": {
                    "type": ["string", "null"],
                    "maxLength": 120,
                    "description": "Optional short summary for review screens."
                },
                "journal_entry_id": { "type": "string", "format": "uuid" },
                "rationale": {
                    "type": "string",
                    "minLength": 10,
                    "maxLength": 2000,
                    "description": "Required explanation for the human reviewer (10-2000 characters)."
                }
            }
        }),
        "propose_closing_entry" => json!({
            "type": "object",
            "required": ["close_date", "rationale", "splits"],
            "properties": {
                "title": {
                    "type": ["string", "null"],
                    "maxLength": 120,
                    "description": "Optional short summary for review screens."
                },
                "close_date": { "type": "string", "format": "date" },
                "entry_date": { "type": "string", "format": "date" },
                "memo": { "type": ["string", "null"] },
                "rationale": {
                    "type": "string",
                    "minLength": 10,
                    "maxLength": 2000,
                    "description": "Required explanation for the human reviewer (10-2000 characters)."
                },
                "splits": {
                    "type": "array",
                    "minItems": 1,
                    "items": {
                        "type": "object",
                        "required": ["percent"],
                        "properties": {
                            "account_number": { "type": "string" },
                            "account_id": { "type": "string", "format": "uuid" },
                            "percent": {
                                "oneOf": [{ "type": "string" }, { "type": "number" }],
                                "description": "Equity allocation percentage (at most 3 decimal places); splits must sum to 100."
                            }
                        }
                    }
                }
            }
        }),
        "categorize_transactions" => json!({
            "type": "object",
            "required": ["items"],
            "properties": {
                "title": {
                    "type": ["string", "null"],
                    "maxLength": 120,
                    "description": "Optional short summary for review screens."
                },
                "rationale": {
                    "type": ["string", "null"],
                    "minLength": 10,
                    "maxLength": 2000,
                    "description": "Required when dry_run=false (10-2000 characters)."
                },
                "items": {
                    "type": "array",
                    "minItems": 1,
                    "maxItems": 200,
                    "items": {
                        "type": "object",
                        "required": ["transaction_id"],
                        "properties": {
                            "transaction_id": { "type": "string", "format": "uuid" },
                            "account_number": { "type": "string", "description": "Target category account number (provide account_number or account_id)." },
                            "account_id": { "type": "string", "format": "uuid", "description": "Target category account UUID (provide account_id or account_number)." },
                            "memo": { "type": ["string", "null"], "maxLength": 500 },
                            "contact_id": { "type": ["string", "null"], "format": "uuid" }
                        }
                    }
                }
            }
        }),
        "find_contacts" => json!({
            "type": "object",
            "properties": {
                "q": {
                    "type": ["string", "null"],
                    "description": "Name fragment for literal and fuzzy search (Rails style; alias for query). Omit to list likely duplicate groups."
                },
                "query": {
                    "type": ["string", "null"],
                    "description": "Name fragment for literal and fuzzy search (native style; alias for q). Omit to list likely duplicate groups."
                },
                "contact_type": {
                    "type": ["string", "null"],
                    "enum": ["customer", "vendor", "both", null],
                    "description": "Filter by contact type (Rails style; alias for type)."
                },
                "type": {
                    "type": ["string", "null"],
                    "enum": ["customer", "vendor", "both", null],
                    "description": "Filter by contact type (native style; alias for contact_type)."
                },
                "include_archived": {
                    "type": "boolean",
                    "description": "Include archived contacts. Defaults to false."
                },
                "limit": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 100,
                    "description": "Maximum duplicate groups or contacts to return (default 25, max 100)."
                }
            }
        }),
        "list_customer_invoices" => json!({
            "type": "object",
            "properties": {
                "status": { "type": "string", "enum": ["draft", "posted", "void"] },
                "contact_id": { "type": "string", "format": "uuid" },
                "open_only": { "type": "boolean", "description": "When true, return only invoices with balance_due_cents > 0." },
                "without_ledger_entry": { "type": "boolean", "description": "When true, return only invoices with no linked journal_entry_id." },
                "since": { "type": "string", "format": "date", "description": "Inclusive start issue_date (Rails alias for from)." },
                "until": { "type": "string", "format": "date", "description": "Inclusive end issue_date (Rails alias for to)." },
                "from": { "type": "string", "format": "date" },
                "to": { "type": "string", "format": "date" },
                "q": { "type": "string", "description": "Case-insensitive invoice_number or contact name substring search (Rails alias for query)." },
                "query": { "type": "string" },
                "limit": { "type": "integer", "minimum": 1, "maximum": 500, "default": 100 }
            }
        }),
        "post_invoice" => json!({
            "type": "object",
            "required": ["invoice_id"],
            "properties": {
                "invoice_id": { "type": "string", "format": "uuid", "description": "Draft customer invoice UUID to preview or propose for posting." },
                "title": {
                    "type": ["string", "null"],
                    "maxLength": 120,
                    "description": "Optional short summary for review screens."
                },
                "rationale": {
                    "type": ["string", "null"],
                    "minLength": 10,
                    "maxLength": 2000,
                    "description": "Optional explanation for the human reviewer (10-2000 characters)."
                }
            }
        }),
        "apply_customer_payment" => json!({
            "type": "object",
            "required": ["applications"],
            "properties": {
                "payment_id": { "type": ["string", "null"], "format": "uuid", "description": "Optional existing confirmed payment UUID. Omit to record a new confirmed payment and apply it atomically." },
                "applications": {
                    "type": "array",
                    "minItems": 1,
                    "items": {
                        "type": "object",
                        "required": ["invoice_id"],
                        "properties": {
                            "invoice_id": { "type": "string", "format": "uuid" },
                            "amount_minor": { "type": "integer", "minimum": 1, "description": "Amount to apply in integer cents (Rails alias for amount_cents)." },
                            "amount_cents": { "type": "integer", "minimum": 1 }
                        }
                    }
                },
                "contact_id": { "type": ["string", "null"], "format": "uuid" },
                "received_at": { "type": ["string", "null"], "description": "ISO-8601 timestamp or YYYY-MM-DD date (defaults to now)." },
                "applied_on": { "type": ["string", "null"], "format": "date", "description": "Accounting date for the application (defaults to received_at date)." },
                "amount_minor": { "type": ["integer", "null"], "minimum": 1, "description": "Total payment amount in integer cents (Rails alias for amount_cents; defaults to sum of applications)." },
                "amount_cents": { "type": ["integer", "null"], "minimum": 1 },
                "currency": { "type": ["string", "null"], "pattern": "^[A-Za-z]{3}$" },
                "method": { "type": ["string", "null"], "enum": ["cash", "check", "ach", "wire", "card", "other"] },
                "reference": { "type": ["string", "null"], "maxLength": 200, "description": "Payment reference (Rails alias for payment_reference)." },
                "payment_reference": { "type": ["string", "null"], "maxLength": 200 },
                "imported_transaction_id": { "type": ["string", "null"], "format": "uuid" },
                "memo": { "type": ["string", "null"], "maxLength": 10000, "description": "Payment notes (Rails alias for notes)." },
                "notes": { "type": ["string", "null"], "maxLength": 10000 },
                "post_gl": { "type": ["boolean", "null"], "description": "Rails alias for receipt_mode: true sets receipt_mode=clearing, false/omitted uses bank_deposit." },
                "receipt_mode": { "type": ["string", "null"], "enum": ["bank_deposit", "clearing"] }
            }
        }),
        "apply_vendor_payment" => json!({
            "type": "object",
            "properties": {
                "vendor_payment_id": { "type": ["string", "null"], "format": "uuid", "description": "Existing vendor payment UUID to draw down against bills. Cannot be combined with duplicate_of_vendor_payment_id." },
                "duplicate_of_vendor_payment_id": { "type": ["string", "null"], "format": "uuid", "description": "Original vendor payment UUID when recording a duplicate payment as credit on account (applications may be empty). Cannot be combined with vendor_payment_id." },
                "applications": {
                    "type": "array",
                    "description": "Bills to settle and how much each takes, in integer cents. May be empty only when duplicate_of_vendor_payment_id is set.",
                    "items": {
                        "type": "object",
                        "required": ["bill_id"],
                        "properties": {
                            "bill_id": { "type": "string", "format": "uuid" },
                            "amount_minor": { "type": "integer", "minimum": 1, "description": "Amount to apply in integer cents (Rails alias for amount_cents)." },
                            "amount_cents": { "type": "integer", "minimum": 1 }
                        }
                    }
                },
                "contact_id": { "type": ["string", "null"], "format": "uuid" },
                "paid_at": { "type": ["string", "null"], "description": "ISO-8601 timestamp or YYYY-MM-DD date (defaults to now)." },
                "applied_on": { "type": ["string", "null"], "format": "date", "description": "Accounting date for the application (defaults to payment paid_at date)." },
                "amount_minor": { "type": ["integer", "null"], "minimum": 1, "description": "Total payment amount in integer cents (Rails alias for amount_cents)." },
                "amount_cents": { "type": ["integer", "null"], "minimum": 1 },
                "currency": { "type": ["string", "null"], "pattern": "^[A-Za-z]{3}$" },
                "method": { "type": ["string", "null"], "enum": ["cash", "check", "ach", "wire", "card", "other"] },
                "reference": { "type": ["string", "null"], "maxLength": 200, "description": "Payment reference (Rails alias for payment_reference)." },
                "payment_reference": { "type": ["string", "null"], "maxLength": 200 },
                "imported_transaction_id": { "type": ["string", "null"], "format": "uuid" },
                "memo": { "type": ["string", "null"], "maxLength": 10000, "description": "Payment notes (Rails alias for notes)." },
                "notes": { "type": ["string", "null"], "maxLength": 10000 },
                "post_gl": { "type": ["boolean", "null"], "description": "Defaults to false so bank-feed categorization does not double up." },
                "notify_vendor": { "type": ["boolean", "null"], "description": "Defaults to false; notify_vendor=true is refused because vendor remittance emails belong to Payvy." },
                "evidence": { "type": ["object", "null"] }
            }
        }),
        "record_loan_payment" => json!({
            "type": "object",
            "required": ["loan_id"],
            "properties": {
                "loan_id": { "type": "string", "format": "uuid" },
                "transaction_id": { "type": "string", "format": "uuid", "description": "Pending imported bank transaction ID (Rails alias for imported_transaction_id)." },
                "imported_transaction_id": { "type": "string", "format": "uuid", "description": "Pending imported bank transaction ID (native style)." },
                "period_number": { "type": ["integer", "null"], "description": "Target schedule period number (defaults to oldest unpaid when principal_only is false). Cannot be combined with principal_only=true." },
                "principal_only": { "type": "boolean", "description": "When true, records a principal-only paydown that settles no period and recasts the schedule. Cannot be combined with period_number." },
                "notes": { "type": ["string", "null"], "maxLength": 5000 }
            }
        }),
        "propose_automation" => json!({
            "type": "object",
            "required": ["name", "description_pattern", "rationale"],
            "properties": {
                "title": {
                    "type": ["string", "null"],
                    "maxLength": 120,
                    "description": "Optional short summary for review screens."
                },
                "name": { "type": "string", "minLength": 2, "maxLength": 120 },
                "description_pattern": {
                    "type": "string",
                    "minLength": 2,
                    "maxLength": 120,
                    "description": "Case-insensitive literal substring to match against transaction description."
                },
                "rule_action": {
                    "type": "string",
                    "enum": ["categorize", "ignore"],
                    "description": "Action to apply (defaults to categorize)."
                },
                "automation_action": {
                    "type": "string",
                    "enum": ["categorize", "ignore"],
                    "description": "Rails alias for rule_action (defaults to categorize)."
                },
                "category_account_number": {
                    "type": "string",
                    "description": "Required for categorize unless category_account_id is supplied."
                },
                "category_account_id": { "type": "string", "format": "uuid" },
                "feed_account_id": { "type": "string", "format": "uuid" },
                "contact_id": { "type": "string", "format": "uuid" },
                "amount_match": {
                    "type": "string",
                    "enum": ["any", "equals", "between"],
                    "description": "Defaults to any."
                },
                "amount_value_cents": {
                    "type": "integer",
                    "minimum": 0,
                    "description": "Required for equals; lower bound for between (native style)."
                },
                "amount_value_minor": {
                    "type": "integer",
                    "minimum": 0,
                    "description": "Rails alias for amount_value_cents."
                },
                "amount_max_cents": {
                    "type": "integer",
                    "minimum": 0,
                    "description": "Upper bound for between (native style)."
                },
                "amount_max_minor": {
                    "type": "integer",
                    "minimum": 0,
                    "description": "Rails alias for amount_max_cents."
                },
                "rationale": {
                    "type": "string",
                    "minLength": 10,
                    "maxLength": 2000,
                    "description": "Evidence from prior confirmed decisions; shown to the reviewer."
                }
            }
        }),
        "create_item" => json!({
            "type": "object",
            "required": ["name"],
            "properties": {
                "name": { "type": "string", "minLength": 1, "maxLength": 200 },
                "sku": { "type": ["string", "null"], "maxLength": 100 },
                "base_unit": { "type": ["string", "null"], "maxLength": 32, "description": "Unit of measure, lowercased; defaults to \"each\"." },
                "default_cost_minor": { "type": ["integer", "null"], "minimum": 0, "description": "Default cost estimate per base unit in integer cents (Rails alias for default_cost_cents)." },
                "default_cost_cents": { "type": ["integer", "null"], "minimum": 0, "description": "Default cost estimate per base unit in integer cents." },
                "inventory_account_id": { "type": ["string", "null"], "format": "uuid" },
                "cogs_account_id": { "type": ["string", "null"], "format": "uuid" },
                "external_source": { "type": ["string", "null"], "maxLength": 200 },
                "external_id": { "type": ["string", "null"], "maxLength": 200 }
            }
        }),
        "transfer_link" => json!({
            "type": "object",
            "required": ["left_transaction_id", "right_transaction_id"],
            "properties": {
                "title": {
                    "type": ["string", "null"],
                    "maxLength": 120,
                    "description": "Optional short summary for review screens."
                },
                "rationale": {
                    "type": ["string", "null"],
                    "minLength": 10,
                    "maxLength": 2000,
                    "description": "Required when dry_run=false (10-2000 characters)."
                },
                "left_transaction_id": { "type": "string", "format": "uuid" },
                "right_transaction_id": { "type": "string", "format": "uuid" }
            }
        }),
        "get_match_candidates" => json!({
            "type": "object",
            "properties": {
                "transaction_id": {
                    "type": "string",
                    "format": "uuid",
                    "description": "Imported bank/card transaction ID (Rails alias for id)."
                },
                "id": {
                    "type": "string",
                    "format": "uuid",
                    "description": "Imported bank/card transaction ID (native style)."
                },
                "limit": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 100,
                    "default": 20,
                    "description": "Maximum candidate entries to return (default 20, max 100)."
                },
                "include_ineligible": {
                    "type": "boolean",
                    "default": false,
                    "description": "When true, also include ineligible entries on the feed's GL account with reasons."
                }
            }
        }),
        "match_transaction" => json!({
            "type": "object",
            "required": ["journal_entry_id"],
            "properties": {
                "transaction_id": {
                    "type": "string",
                    "format": "uuid",
                    "description": "Pending imported bank/card transaction ID (Rails alias for id)."
                },
                "id": {
                    "type": "string",
                    "format": "uuid",
                    "description": "Pending imported bank/card transaction ID (native style)."
                },
                "journal_entry_id": {
                    "type": "string",
                    "format": "uuid",
                    "description": "Existing posted journal entry ID to match against."
                }
            }
        }),
        "draft_reconciliation" => json!({
            "type": "object",
            "required": ["end_date"],
            "properties": {
                "account_id": {
                    "type": "string",
                    "format": "uuid",
                    "description": "Reconcilable account UUID (provide account_id or account_number)."
                },
                "account_number": {
                    "type": "string",
                    "description": "Reconcilable account number (provide account_number or account_id)."
                },
                "end_date": { "type": "string", "format": "date" },
                "ending_balance_cents": {
                    "type": "integer",
                    "description": "Statement ending balance in integer cents (native style)."
                },
                "ending_balance_minor": {
                    "type": "integer",
                    "description": "Rails alias for ending_balance_cents."
                },
                "journal_line_ids": {
                    "type": ["array", "null"],
                    "items": { "type": "string", "format": "uuid" },
                    "description": "Optional full set of journal line ids to clear; omit to preserve existing ticks, pass [] to clear all ticks."
                }
            }
        }),
        "get_business_context" => json!({
            "type": "object",
            "properties": {
                "context_key": {
                    "type": ["string", "null"],
                    "description": "Exact stable key used by ask_owner or record_owner_decision."
                },
                "status": {
                    "type": ["string", "null"],
                    "enum": ["pending", "answered", "dismissed", "superseded", null]
                },
                "q": {
                    "type": ["string", "null"],
                    "description": "Search questions, answers, and keys."
                },
                "query": {
                    "type": ["string", "null"],
                    "description": "Alias for q."
                },
                "limit": {
                    "type": ["integer", "null"],
                    "minimum": 1,
                    "maximum": 200,
                    "description": "Default 50, max 200."
                }
            }
        }),
        "ask_owner" => json!({
            "type": "object",
            "required": ["context_key", "question", "why_it_matters"],
            "properties": {
                "title": {
                    "type": ["string", "null"],
                    "maxLength": 120,
                    "description": "Short plain-English summary shown first in VisiBooks Review."
                },
                "context_key": {
                    "type": "string",
                    "minLength": 2,
                    "maxLength": 120,
                    "description": "Stable lowercase identifier, e.g. vendor:acme:business-purpose."
                },
                "question": {
                    "type": "string",
                    "minLength": 5,
                    "maxLength": 1000
                },
                "why_it_matters": {
                    "type": "string",
                    "minLength": 5,
                    "maxLength": 2000,
                    "description": "Which accounting treatment depends on this answer."
                },
                "options": {
                    "type": "array",
                    "maxItems": 6,
                    "items": { "type": "string" },
                    "description": "Optional short choices; owner can still answer freely."
                },
                "resources": {
                    "type": "array",
                    "maxItems": 20,
                    "items": {
                        "type": "object",
                        "required": ["type", "id"],
                        "properties": {
                            "type": { "type": "string" },
                            "id": { "type": ["string", "integer"] },
                            "label": { "type": ["string", "null"] }
                        }
                    }
                }
            }
        }),
        "record_owner_decision" => json!({
            "type": "object",
            "required": ["context_key", "question", "answer", "source_note"],
            "properties": {
                "title": {
                    "type": ["string", "null"],
                    "maxLength": 120,
                    "description": "Short plain-English summary of the decision."
                },
                "context_key": {
                    "type": "string",
                    "minLength": 2,
                    "maxLength": 120,
                    "description": "Stable lowercase identifier."
                },
                "question": {
                    "type": "string",
                    "minLength": 5,
                    "maxLength": 1000,
                    "description": "The business question the answer resolves."
                },
                "answer": {
                    "type": "string",
                    "minLength": 1,
                    "description": "The owner's directly stated answer."
                },
                "memory_scope": {
                    "type": ["string", "null"],
                    "enum": ["once", "entity", null],
                    "description": "Defaults to entity."
                },
                "why_it_matters": {
                    "type": ["string", "null"],
                    "maxLength": 2000
                },
                "source_note": {
                    "type": "string",
                    "minLength": 5,
                    "maxLength": 1000,
                    "description": "Conversation and date/time where the owner stated this."
                },
                "resources": {
                    "type": "array",
                    "maxItems": 20,
                    "items": {
                        "type": "object",
                        "required": ["type", "id"],
                        "properties": {
                            "type": { "type": "string" },
                            "id": { "type": ["string", "integer"] },
                            "label": { "type": ["string", "null"] }
                        }
                    }
                }
            }
        }),
        "issue_to_job" => json!({
            "type": "object",
            "required": ["item_id", "segment_id", "quantity"],
            "properties": {
                "item_id": { "type": "string", "format": "uuid" },
                "segment_id": { "type": "string", "format": "uuid", "description": "Job segment UUID (segment type code \"job\")." },
                "quantity": {
                    "oneOf": [{ "type": "string" }, { "type": "number" }],
                    "description": "Strictly positive stock quantity (at most 4 decimal places)."
                },
                "occurred_on": { "type": "string", "format": "date", "description": "YYYY-MM-DD; defaults to today." },
                "memo": { "type": ["string", "null"], "maxLength": 2000 }
            }
        }),
        "count_inventory" => json!({
            "type": "object",
            "required": ["item_id", "counted_quantity"],
            "properties": {
                "item_id": { "type": "string", "format": "uuid" },
                "counted_quantity": {
                    "oneOf": [{ "type": "string" }, { "type": "number" }],
                    "description": "Non-negative physical shelf count (at most 4 decimal places)."
                },
                "occurred_on": { "type": "string", "format": "date", "description": "YYYY-MM-DD; defaults to today." },
                "unit_cost_minor": { "type": ["integer", "null"], "minimum": 1, "description": "Unit cost in integer cents for positive variance when shelf has no average (Rails alias for unit_cost_cents)." },
                "unit_cost_cents": { "type": ["integer", "null"], "minimum": 1, "description": "Unit cost in integer cents for positive variance when shelf has no average." },
                "offset_account_id": { "type": ["string", "null"], "format": "uuid" },
                "memo": { "type": ["string", "null"], "maxLength": 2000 }
            }
        }),
        "adjust_inventory" => json!({
            "type": "object",
            "required": ["item_id", "quantity_delta", "reason"],
            "properties": {
                "item_id": { "type": "string", "format": "uuid" },
                "quantity_delta": {
                    "oneOf": [{ "type": "string" }, { "type": "number" }],
                    "description": "Non-zero signed stock quantity delta (at most 4 decimal places)."
                },
                "reason": { "type": "string", "minLength": 1, "maxLength": 500 },
                "occurred_on": { "type": "string", "format": "date", "description": "YYYY-MM-DD; defaults to today." },
                "unit_cost_minor": { "type": ["integer", "null"], "minimum": 1, "description": "Unit cost in integer cents for positive adjustments (Rails alias for unit_cost_cents)." },
                "unit_cost_cents": { "type": ["integer", "null"], "minimum": 1, "description": "Unit cost in integer cents for positive adjustments." },
                "offset_account_id": { "type": ["string", "null"], "format": "uuid" },
                "memo": { "type": ["string", "null"], "maxLength": 2000 }
            }
        }),
        "acknowledge_transactions" => json!({
            "type": "object",
            "required": ["note"],
            "properties": {
                "transaction_ids": {
                    "type": "array",
                    "minItems": 1,
                    "maxItems": 200,
                    "items": { "type": "string", "format": "uuid" },
                    "description": "Imported bank transaction IDs to acknowledge (Rails alias for ids)."
                },
                "ids": {
                    "type": "array",
                    "minItems": 1,
                    "maxItems": 200,
                    "items": { "type": "string", "format": "uuid" },
                    "description": "Imported bank transaction IDs to acknowledge (native batch style)."
                },
                "id": {
                    "type": "string",
                    "format": "uuid",
                    "description": "Single imported bank transaction ID to acknowledge (native single style)."
                },
                "note": {
                    "type": "string",
                    "minLength": 5,
                    "maxLength": 1000,
                    "description": "What was checked, e.g. 'on the statement closing 8/14/26' (at least 5 characters)."
                }
            }
        }),
        "get_ar_aging" => json!({
            "type": "object",
            "properties": {
                "as_of": { "type": "string", "format": "date", "description": "Inclusive cutoff date (YYYY-MM-DD). Defaults to today." },
                "date_basis": { "type": "string", "enum": ["due_date", "issue_date"], "description": "Date column used for aging buckets. Defaults to due_date." },
                "basis": { "type": "string", "enum": ["due_date", "issue_date"], "description": "Legacy Rails alias for date_basis." },
                "currency": { "type": "string", "minLength": 3, "maxLength": 3, "description": "Optional 3-letter ISO currency code filter. Omit to return all currencies grouped." },
                "contact_id": { "type": "string", "format": "uuid", "description": "Optional customer contact UUID filter." }
            }
        }),
        "get_clearing_candidates" => json!({
            "type": "object",
            "properties": {
                "transaction_id": {
                    "type": "string",
                    "format": "uuid",
                    "description": "Imported bank/card transaction ID (Rails alias for imported_transaction_id)."
                },
                "imported_transaction_id": {
                    "type": "string",
                    "format": "uuid",
                    "description": "Imported bank/card transaction ID (native style)."
                },
                "limit": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 100,
                    "default": 10,
                    "description": "Maximum single-payment candidates to return (default 10, max 100)."
                }
            }
        }),
        "settle_clearing" => json!({
            "type": "object",
            "required": ["payment_ids"],
            "properties": {
                "transaction_id": {
                    "type": "string",
                    "format": "uuid",
                    "description": "Pending imported bank/card transaction ID (Rails alias for imported_transaction_id)."
                },
                "imported_transaction_id": {
                    "type": "string",
                    "format": "uuid",
                    "description": "Pending imported bank/card transaction ID (native style)."
                },
                "payment_ids": {
                    "type": "array",
                    "minItems": 1,
                    "items": { "type": "string", "format": "uuid" },
                    "description": "One or more awaiting payment IDs whose clearing amounts sum exactly to |transaction amount|."
                },
                "payment_kind": {
                    "type": ["string", "null"],
                    "enum": ["customer", "vendor", null],
                    "description": "Optional explicit payment kind; defaults to customer for inflows and vendor for outflows."
                }
            }
        }),
        "get_contact_statement" => json!({
            "type": "object",
            "properties": {
                "contact_id": { "type": "string", "format": "uuid", "description": "Single contact UUID. Provide either contact_id or contact_ids." },
                "contact_ids": {
                    "oneOf": [
                        { "type": "array", "minItems": 1, "maxItems": 200, "items": { "type": "string", "format": "uuid" } },
                        { "type": "string", "description": "Comma-separated contact UUIDs (Rails compatibility)." }
                    ],
                    "description": "One or more contact UUIDs for combined totals. Provide either contact_id or contact_ids."
                },
                "from": { "type": "string", "format": "date", "description": "Inclusive start date (YYYY-MM-DD). Defaults to oldest open invoice issue date (or first of month)." },
                "to": { "type": "string", "format": "date", "description": "Inclusive end/as-of date (YYYY-MM-DD). Defaults to today." },
                "currency": { "type": "string", "pattern": "^[A-Za-z]{3}$", "description": "3-letter ISO currency code (default USD)." },
                "include_ap": { "type": "boolean", "description": "Include Accounts Payable section for vendor/both contacts (default false)." }
            }
        }),
        "send_contact_statement" => json!({
            "type": "object",
            "required": ["contact_id"],
            "properties": {
                "contact_id": { "type": "string", "format": "uuid" },
                "recipients": {
                    "type": ["array", "null"],
                    "items": { "type": "string" },
                    "description": "Recipient email addresses (Rails alias for `to` array; defaults to the contact's email)."
                },
                "to": {
                    "oneOf": [
                        { "type": "array", "items": { "type": "string" }, "description": "Recipient email addresses (native style)." },
                        { "type": "string", "format": "date", "description": "Inclusive statement end/as-of date YYYY-MM-DD (Rails style alias for as_of)." },
                        { "type": "null" }
                    ]
                },
                "cc": { "type": ["array", "null"], "items": { "type": "string" } },
                "subject": { "type": ["string", "null"], "maxLength": 500 },
                "message": { "type": ["string", "null"], "maxLength": 20000 },
                "from": { "type": ["string", "null"], "format": "date" },
                "as_of": { "type": ["string", "null"], "format": "date" },
                "currency": { "type": ["string", "null"], "pattern": "^[A-Za-z]{3}$" }
            }
        }),
        "get_vendor" => json!({
            "type": "object",
            "properties": {
                "contact_id": { "type": ["string", "null"], "format": "uuid", "description": "Vendor contact UUID. Provide contact_id or name." },
                "id": { "type": ["string", "null"], "format": "uuid", "description": "Alias for contact_id." },
                "name": { "type": ["string", "null"], "description": "Vendor name as printed on an invoice; resolved via merchant mapping, literal match, optional email_from, and normalized containment." },
                "email_from": { "type": ["string", "null"], "description": "Optional sender email address or From header consulted after literal match and before fuzzy containment." },
                "payments_limit": { "type": ["integer", "null"], "minimum": 1, "maximum": 50, "default": 12, "description": "Recent non-void payments to include. Default 12, max 50." },
                "documents_limit": { "type": ["integer", "null"], "description": "Optional legacy Rails parameter; accepted and ignored because bill-inbox documents moved to Payvy." }
            }
        }),
        _ => serde_json::from_str(spec.input_schema).expect("registry schemas are tested"),
    }
}

fn finalize_tool(
    name: &str,
    mut description: String,
    mut schema: Value,
    spec: &CommandSpec,
    dry_run_default: bool,
    include_entity_prop: bool,
) -> Value {
    if include_entity_prop {
        schema["properties"]["entity"] = json!({
            "type": "string",
            "description": ENTITY_PROP_DESCRIPTION,
        });
    }
    if spec.tier != RiskTier::Read {
        schema["properties"]["preview"] =
            json!({ "type": "boolean", "description": "Run it, report the effect, and change nothing." });
        schema["properties"]["run_id"] = json!({
            "type": "string",
            "format": "uuid",
            "description": "Optional agent session (run) id to attribute this write and its audit events to."
        });
        if schema["properties"].get("idempotency_key").is_none() {
            schema["properties"]["idempotency_key"] = json!({
                "type": "string",
                "minLength": 1,
                "maxLength": 255,
                "description": "Optional idempotency key (1-255 printable characters). Retrying the same command with the same key and input returns the stored result without running again; reusing the key with different input is refused."
            });
        }
        if dry_run_default {
            schema["properties"]["dry_run"] = json!({
                "type": "boolean",
                "default": true,
                "description": "Defaults to true: run in preview mode and change nothing. Pass false to execute."
            });
            description.push_str(" Dry-run by default: pass dry_run=false (or preview=false) to execute.");
        }
    }
    if spec.tier == RiskTier::Confirmed {
        schema["properties"]["confirm_token"] =
            json!({ "type": "string", "description": "From a preview of the same input. Required to commit." });
        description.push_str(" Confirmed: preview first, then commit with the confirm_token.");
    }
    if let Some(obj) = schema.as_object_mut() {
        obj.remove("additionalProperties");
    }
    json!({
        "name": name,
        "description": description,
        "inputSchema": schema,
        "annotations": { "readOnlyHint": spec.tier == RiskTier::Read }
    })
}

fn tool_for_spec(spec: &CommandSpec) -> Value {
    let schema: Value = serde_json::from_str(spec.input_schema).expect("registry schemas are tested");
    finalize_tool(&tool_name(spec), spec.summary.to_owned(), schema, spec, false, false)
}

fn tool_for_verb(spec: &CommandSpec, mapping: &VerbMapping) -> Value {
    let schema = verb_base_schema(spec, mapping);
    let description = verb_description(spec, mapping);
    let include_entity = mapping.verb != "list_entities" && !mapping.personal;
    finalize_tool(
        mapping.verb,
        description,
        schema,
        spec,
        mapping.dry_run_default,
        include_entity,
    )
}

pub fn tools_for(actor: &Actor) -> Vec<Value> {
    let mut out = Vec::new();
    for spec in commands::all()
        .filter(|s| allowed(actor, None, s) && !s.name.starts_with("payvy.") && !s.name.starts_with("books_api."))
    {
        let mut had_mapping = false;
        for mapping in verb_map::for_command(spec.name) {
            had_mapping = true;
            out.push(tool_for_verb(spec, mapping));
        }
        if !had_mapping {
            out.push(tool_for_spec(spec));
        }
    }
    out
}

#[derive(Debug, Clone, Copy)]
enum ResolvedTool {
    RailsVerb {
        spec: &'static CommandSpec,
        mapping: &'static VerbMapping,
    },
    Command {
        spec: &'static CommandSpec,
        dry_run_default: bool,
    },
}

impl ResolvedTool {
    fn spec(self) -> &'static CommandSpec {
        match self {
            ResolvedTool::RailsVerb { spec, .. } | ResolvedTool::Command { spec, .. } => spec,
        }
    }

    fn dry_run_default(self) -> bool {
        match self {
            ResolvedTool::RailsVerb { mapping, .. } => mapping.dry_run_default,
            ResolvedTool::Command { dry_run_default, .. } => dry_run_default,
        }
    }

    fn rails_verb(self) -> Option<&'static VerbMapping> {
        match self {
            ResolvedTool::RailsVerb { mapping, .. } => Some(mapping),
            ResolvedTool::Command { .. } => None,
        }
    }
}

fn resolve_tool(name: &str) -> Result<ResolvedTool, String> {
    if let Some(mapping) = verb_map::find_by_verb(name) {
        if let Some(cmd_name) = mapping.command {
            let spec =
                commands::find(cmd_name).ok_or_else(|| format!("verb {name} maps to unknown command {cmd_name}"))?;
            return Ok(ResolvedTool::RailsVerb { spec, mapping });
        }
        return match mapping.status {
            VerbStatus::NotCarriedPayvy => Err(format!("tool {name} is not carried in VisiBooks (moved to Payvy)")),
            VerbStatus::Carried => Err(format!("unknown tool {name}")),
        };
    }

    let Some(spec) = commands::all()
        .filter(|s| !s.name.starts_with("payvy.") && !s.name.starts_with("books_api."))
        .find(|s| tool_name(s) == name)
    else {
        return Err(format!("unknown tool {name}"));
    };
    let mut mappings = verb_map::for_command(spec.name);
    let single = match (mappings.next(), mappings.next()) {
        (Some(m), None) if m.variant.is_none() => Some(m),
        _ => None,
    };
    Ok(ResolvedTool::Command {
        spec,
        dry_run_default: single.is_some_and(|m| m.dry_run_default),
    })
}

fn extract_optional_bool(obj: &mut Map<String, Value>, key: &str) -> Result<Option<bool>, CommandError> {
    match obj.remove(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(b)),
        Some(_) => Err(CommandError::Invalid(format!("{key} must be a boolean"))),
    }
}

fn extract_optional_string(obj: &mut Map<String, Value>, key: &str) -> Result<Option<String>, CommandError> {
    match obj.remove(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s)),
        Some(_) => Err(CommandError::Invalid(format!("{key} must be a string"))),
    }
}

fn command_owns_idempotency_key(spec: &CommandSpec) -> bool {
    let schema: Value = serde_json::from_str(spec.input_schema).expect("registry schemas are tested");
    schema["properties"].get("idempotency_key").is_some()
}

fn extract_call_control(
    args: &mut Value,
    tier: RiskTier,
    dry_run_default: bool,
    is_rails_verb: bool,
    extract_idempotency_key: bool,
) -> Result<(Mode, Option<String>), CommandError> {
    let mut preview_arg = None;
    let mut dry_run_arg = None;
    let mut confirm_token = None;
    let mut idempotency_key = None;

    if let Some(obj) = args.as_object_mut() {
        if is_rails_verb {
            // Rails keys could span multiple entities; VisiBooks keys are per-company.
            obj.remove("entity");
        }
        preview_arg = extract_optional_bool(obj, "preview")?;
        if is_rails_verb || dry_run_default {
            dry_run_arg = extract_optional_bool(obj, "dry_run")?;
        }
        confirm_token = extract_optional_string(obj, "confirm_token")?;
        if extract_idempotency_key {
            idempotency_key = extract_optional_string(obj, "idempotency_key")?;
        }
    }

    let preview = verb_map::resolve_preview_mode(tier, dry_run_default, preview_arg, dry_run_arg)
        .map_err(|msg| CommandError::Invalid(msg.into()))?;

    let mode = if preview {
        Mode::Preview
    } else {
        Mode::Commit { confirm_token }
    };
    Ok((mode, idempotency_key))
}

// ── Rails verb input adapters ─────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProposeReversalInput {
    #[serde(default)]
    title: Option<String>,
    journal_entry_id: Uuid,
    rationale: String,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum PercentValue {
    String(String),
    Number(serde_json::Number),
}

impl PercentValue {
    fn into_decimal_string(self) -> String {
        match self {
            PercentValue::String(s) => s,
            PercentValue::Number(n) => n.to_string(),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProposeClosingSplitInput {
    #[serde(default)]
    account_id: Option<Uuid>,
    #[serde(default)]
    account_number: Option<String>,
    percent: PercentValue,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProposeClosingEntryInput {
    #[serde(default)]
    title: Option<String>,
    close_date: String,
    #[serde(default)]
    entry_date: Option<String>,
    #[serde(default)]
    memo: Option<String>,
    rationale: String,
    splits: Vec<ProposeClosingSplitInput>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProposeJournalLineInput {
    #[serde(default)]
    account_id: Option<Uuid>,
    #[serde(default)]
    account_number: Option<String>,
    #[serde(default)]
    debit_minor: Option<i64>,
    #[serde(default)]
    credit_minor: Option<i64>,
    #[serde(default)]
    side: Option<String>,
    #[serde(default)]
    amount: Option<i64>,
    #[serde(default)]
    memo: Option<String>,
    #[serde(default)]
    contact_id: Option<Uuid>,
    #[serde(default)]
    position: Option<i32>,
    #[serde(default)]
    segments: Option<Value>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProposeJournalEntryInput {
    #[serde(default)]
    title: Option<String>,
    entry_date: String,
    #[serde(default)]
    period_id: Option<Uuid>,
    #[serde(default)]
    memo: Option<String>,
    #[serde(default)]
    entry_type: Option<String>,
    #[serde(default)]
    contact_id: Option<Uuid>,
    rationale: String,
    lines: Vec<ProposeJournalLineInput>,
}

fn adapt_propose_reversal(args: Value) -> Result<Value, CommandError> {
    let input: ProposeReversalInput = crate::commands::parse(args)?;
    Ok(json!({
        "kind": "reversal",
        "title": input.title,
        "rationale": input.rationale,
        "payload": {
            "journal_entry_id": input.journal_entry_id,
        }
    }))
}

fn adapt_propose_closing_entry(args: Value) -> Result<Value, CommandError> {
    let input: ProposeClosingEntryInput = crate::commands::parse(args)?;
    let mut splits = Vec::with_capacity(input.splits.len());
    for s in input.splits {
        let mut obj = Map::new();
        if let Some(id) = s.account_id {
            obj.insert("account_id".into(), json!(id));
        }
        if let Some(num) = s.account_number {
            obj.insert("account_number".into(), json!(num));
        }
        obj.insert("percent".into(), json!(s.percent.into_decimal_string()));
        splits.push(Value::Object(obj));
    }

    let mut payload = Map::new();
    payload.insert("close_date".into(), json!(input.close_date));
    if let Some(entry_date) = input.entry_date {
        payload.insert("entry_date".into(), json!(entry_date));
    }
    if let Some(memo) = input.memo {
        payload.insert("memo".into(), json!(memo));
    }
    payload.insert("splits".into(), Value::Array(splits));

    Ok(json!({
        "kind": "closing_entry",
        "title": input.title,
        "rationale": input.rationale,
        "payload": Value::Object(payload),
    }))
}

async fn adapt_propose_journal_entry(state: &AppState, company_id: Uuid, args: Value) -> Result<Value, CommandError> {
    let input: ProposeJournalEntryInput = crate::commands::parse(args)?;
    let needs_account_lookup = input
        .lines
        .iter()
        .any(|l| l.account_id.is_none() && l.account_number.is_some());
    let mut lookup_tx = if needs_account_lookup {
        Some(state.store.begin(company_id).await?)
    } else {
        None
    };

    let mut adapted_lines = Vec::with_capacity(input.lines.len());
    for (idx, line) in input.lines.into_iter().enumerate() {
        let account_id = match (line.account_id, line.account_number.as_deref()) {
            (Some(_), Some(_)) => {
                if let Some(tx) = lookup_tx {
                    tx.rollback().await.ok();
                }
                return Err(CommandError::Invalid(format!(
                    "line {}: provide either account_id or account_number, not both",
                    idx + 1
                )));
            }
            (None, None) => {
                if let Some(tx) = lookup_tx {
                    tx.rollback().await.ok();
                }
                return Err(CommandError::Invalid(format!(
                    "line {}: provide either account_id or account_number",
                    idx + 1
                )));
            }
            (Some(id), None) => id,
            (None, Some(raw_num)) => {
                let num = raw_num.trim();
                if num.is_empty() {
                    if let Some(tx) = lookup_tx {
                        tx.rollback().await.ok();
                    }
                    return Err(CommandError::Invalid(format!(
                        "line {}: account_number cannot be blank",
                        idx + 1
                    )));
                }
                let tx = lookup_tx.as_mut().expect("opened when account_number is present");
                match accounts::get_by_number(tx, num).await {
                    Ok(Some(acct)) => acct.id,
                    Ok(None) => {
                        if let Some(tx) = lookup_tx {
                            tx.rollback().await.ok();
                        }
                        return Err(CommandError::refused(
                            "account_not_found",
                            format!("line {}: account {num} not found", idx + 1),
                        ));
                    }
                    Err(e) => {
                        if let Some(tx) = lookup_tx {
                            tx.rollback().await.ok();
                        }
                        return Err(CommandError::from(e));
                    }
                }
            }
        };

        let has_minor = line.debit_minor.is_some() || line.credit_minor.is_some();
        let has_native = line.side.is_some() || line.amount.is_some();

        let (side, amount) = if has_minor && has_native {
            if let Some(tx) = lookup_tx {
                tx.rollback().await.ok();
            }
            return Err(CommandError::Invalid(format!(
                "line {}: cannot mix debit_minor/credit_minor with side/amount",
                idx + 1
            )));
        } else if has_native {
            match (line.side, line.amount) {
                (Some(s), Some(a)) => (s, a),
                _ => {
                    if let Some(tx) = lookup_tx {
                        tx.rollback().await.ok();
                    }
                    return Err(CommandError::Invalid(format!(
                        "line {}: side and amount must both be provided",
                        idx + 1
                    )));
                }
            }
        } else if has_minor {
            let debit = line.debit_minor.unwrap_or(0);
            let credit = line.credit_minor.unwrap_or(0);
            if debit < 0 || credit < 0 {
                if let Some(tx) = lookup_tx {
                    tx.rollback().await.ok();
                }
                return Err(CommandError::Invalid(format!(
                    "line {}: debit_minor and credit_minor must be non-negative",
                    idx + 1
                )));
            }
            if debit > 0 && credit > 0 {
                if let Some(tx) = lookup_tx {
                    tx.rollback().await.ok();
                }
                return Err(CommandError::Invalid(format!(
                    "line {}: cannot set both debit_minor and credit_minor",
                    idx + 1
                )));
            }
            if debit == 0 && credit == 0 {
                if let Some(tx) = lookup_tx {
                    tx.rollback().await.ok();
                }
                return Err(CommandError::Invalid(format!(
                    "line {}: debit_minor or credit_minor must be positive",
                    idx + 1
                )));
            }
            if debit > 0 {
                ("debit".to_owned(), debit)
            } else {
                ("credit".to_owned(), credit)
            }
        } else {
            if let Some(tx) = lookup_tx {
                tx.rollback().await.ok();
            }
            return Err(CommandError::Invalid(format!(
                "line {}: provide debit_minor/credit_minor or side/amount",
                idx + 1
            )));
        };

        let mut obj = Map::new();
        obj.insert("account_id".into(), json!(account_id));
        obj.insert("side".into(), json!(side));
        obj.insert("amount".into(), json!(amount));
        if let Some(memo) = line.memo {
            obj.insert("memo".into(), json!(memo));
        }
        if let Some(contact_id) = line.contact_id {
            obj.insert("contact_id".into(), json!(contact_id));
        }
        if let Some(position) = line.position {
            obj.insert("position".into(), json!(position));
        }
        if let Some(segments) = line.segments {
            obj.insert("segments".into(), segments);
        }
        adapted_lines.push(Value::Object(obj));
    }

    if let Some(tx) = lookup_tx {
        tx.rollback().await.ok();
    }

    let mut payload = Map::new();
    payload.insert("entry_date".into(), json!(input.entry_date));
    if let Some(period_id) = input.period_id {
        payload.insert("period_id".into(), json!(period_id));
    }
    if let Some(memo) = input.memo {
        payload.insert("memo".into(), json!(memo));
    }
    if let Some(entry_type) = input.entry_type {
        payload.insert("entry_type".into(), json!(entry_type));
    }
    if let Some(contact_id) = input.contact_id {
        payload.insert("contact_id".into(), json!(contact_id));
    }
    payload.insert("lines".into(), Value::Array(adapted_lines));

    Ok(json!({
        "kind": "journal_entry",
        "title": input.title,
        "rationale": input.rationale,
        "payload": Value::Object(payload),
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FindContactsInput {
    #[serde(default)]
    q: Option<String>,
    #[serde(default)]
    query: Option<String>,
    #[serde(default)]
    contact_type: Option<String>,
    #[serde(default, rename = "type")]
    r#type: Option<String>,
    #[serde(default)]
    include_archived: Option<bool>,
    #[serde(default)]
    limit: Option<i64>,
}

fn adapt_find_contacts(args: Value) -> Result<Value, CommandError> {
    let input: FindContactsInput = crate::commands::parse(args)?;
    let query = match (input.q, input.query) {
        (Some(_), Some(_)) => {
            return Err(CommandError::Invalid("provide either q or query, not both".into()));
        }
        (Some(q), None) | (None, Some(q)) => Some(q),
        (None, None) => None,
    };
    let contact_type = match (input.contact_type, input.r#type) {
        (Some(_), Some(_)) => {
            return Err(CommandError::Invalid(
                "provide either contact_type or type, not both".into(),
            ));
        }
        (Some(t), None) | (None, Some(t)) => Some(t),
        (None, None) => None,
    };
    let mut obj = Map::new();
    if let Some(q) = query {
        obj.insert("query".into(), json!(q));
    }
    if let Some(t) = contact_type {
        obj.insert("type".into(), json!(t));
    }
    if let Some(inc) = input.include_archived {
        obj.insert("include_archived".into(), json!(inc));
    }
    if let Some(limit) = input.limit {
        obj.insert("limit".into(), json!(limit));
    }
    Ok(Value::Object(obj))
}

/// Rails `get_loan` took `loan_id`; the rebuild's `loan.get` takes `id`.
fn adapt_get_loan(mut args: Value) -> Result<Value, CommandError> {
    if let Some(obj) = args.as_object_mut()
        && let Some(loan_id) = obj.remove("loan_id")
    {
        if obj.contains_key("id") {
            return Err(CommandError::Invalid("pass either id or loan_id, not both".into()));
        }
        obj.insert("id".into(), loan_id);
    }
    Ok(args)
}

/// Rails `record_loan_payment` took `transaction_id`; the rebuild's
/// `loan.record_payment` takes `imported_transaction_id`.
fn adapt_record_loan_payment(mut args: Value) -> Result<Value, CommandError> {
    if let Some(obj) = args.as_object_mut()
        && let Some(txn_id) = obj.remove("transaction_id")
    {
        if obj.contains_key("imported_transaction_id") {
            return Err(CommandError::Invalid(
                "pass either imported_transaction_id or transaction_id, not both".into(),
            ));
        }
        obj.insert("imported_transaction_id".into(), txn_id);
    }
    Ok(args)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListPendingTransactionsInput {
    feed_account_id: Option<Uuid>,
    account_id: Option<Uuid>,
    since: Option<String>,
    until: Option<String>,
    from: Option<String>,
    to: Option<String>,
    amount_minor: Option<i64>,
    amount_cents: Option<i64>,
    q: Option<String>,
    query: Option<String>,
    cursor: Option<String>,
    limit: Option<usize>,
}

fn adapt_list_pending_transactions(args: Value) -> Result<Value, CommandError> {
    let input: ListPendingTransactionsInput =
        serde_json::from_value(args).map_err(|e| CommandError::Invalid(e.to_string()))?;

    if input.since.is_some() && input.from.is_some() {
        return Err(CommandError::Invalid("pass either since or from, not both".into()));
    }
    if input.until.is_some() && input.to.is_some() {
        return Err(CommandError::Invalid("pass either until or to, not both".into()));
    }
    if input.amount_minor.is_some() && input.amount_cents.is_some() {
        return Err(CommandError::Invalid(
            "pass either amount_minor or amount_cents, not both".into(),
        ));
    }
    if input.q.is_some() && input.query.is_some() {
        return Err(CommandError::Invalid("pass either q or query, not both".into()));
    }

    let mut out = Map::new();
    out.insert("status".into(), json!("pending"));
    if let Some(id) = input.feed_account_id {
        out.insert("feed_account_id".into(), json!(id));
    }
    if let Some(id) = input.account_id {
        out.insert("account_id".into(), json!(id));
    }
    if let Some(from) = input.since.or(input.from) {
        out.insert("from".into(), json!(from));
    }
    if let Some(to) = input.until.or(input.to) {
        out.insert("to".into(), json!(to));
    }
    if let Some(amount) = input.amount_minor.or(input.amount_cents) {
        out.insert("amount_cents".into(), json!(amount));
    }
    if let Some(query) = input.q.or(input.query) {
        out.insert("query".into(), json!(query));
    }
    if let Some(cursor) = input.cursor {
        out.insert("cursor".into(), json!(cursor));
    }
    if let Some(limit) = input.limit {
        out.insert("limit".into(), json!(limit));
    }
    Ok(Value::Object(out))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CategorizeTransactionItemInput {
    transaction_id: Uuid,
    #[serde(default)]
    account_id: Option<Uuid>,
    #[serde(default)]
    account_number: Option<String>,
    #[serde(default)]
    memo: Option<String>,
    #[serde(default)]
    contact_id: Option<Uuid>,
    #[serde(default)]
    segments: Vec<visibooks_domain::segment::LineSegmentAssignment>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CategorizeTransactionsInput {
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    rationale: Option<String>,
    items: Vec<CategorizeTransactionItemInput>,
}

fn adapt_categorize_transactions(args: Value, preview: bool) -> Result<Value, CommandError> {
    let input: CategorizeTransactionsInput = crate::commands::parse(args)?;
    let rationale = if preview {
        match input.rationale {
            Some(ref r) if r.trim().chars().count() >= visibooks_domain::proposal::RATIONALE_MIN => r.clone(),
            _ => "Dry-run categorization preview; pass dry_run=false with a rationale to queue a proposal.".to_owned(),
        }
    } else {
        match input.rationale {
            Some(r) => r,
            None => {
                return Err(CommandError::refused(
                    "invalid_rationale",
                    "rationale is required when dry_run is false (10-2000 characters)",
                ));
            }
        }
    };

    let items: Vec<Value> = input
        .items
        .into_iter()
        .map(|item| {
            let mut obj = Map::new();
            obj.insert("transaction_id".into(), json!(item.transaction_id));
            if let Some(id) = item.account_id {
                obj.insert("account_id".into(), json!(id));
            }
            if let Some(num) = item.account_number {
                obj.insert("account_number".into(), json!(num));
            }
            if let Some(memo) = item.memo {
                obj.insert("memo".into(), json!(memo));
            }
            if let Some(contact_id) = item.contact_id {
                obj.insert("contact_id".into(), json!(contact_id));
            }
            if !item.segments.is_empty() {
                obj.insert("segments".into(), json!(item.segments));
            }
            Value::Object(obj)
        })
        .collect();

    Ok(json!({
        "kind": "categorization",
        "title": input.title,
        "rationale": rationale,
        "payload": {
            "items": items,
        }
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListCustomerInvoicesInput {
    status: Option<String>,
    contact_id: Option<Uuid>,
    open_only: Option<bool>,
    without_ledger_entry: Option<bool>,
    since: Option<String>,
    until: Option<String>,
    from: Option<String>,
    to: Option<String>,
    q: Option<String>,
    query: Option<String>,
    limit: Option<i64>,
}

fn adapt_list_customer_invoices(args: Value) -> Result<Value, CommandError> {
    let input: ListCustomerInvoicesInput =
        serde_json::from_value(args).map_err(|e| CommandError::Invalid(e.to_string()))?;

    if input.since.is_some() && input.from.is_some() {
        return Err(CommandError::Invalid("pass either since or from, not both".into()));
    }
    if input.until.is_some() && input.to.is_some() {
        return Err(CommandError::Invalid("pass either until or to, not both".into()));
    }
    if input.q.is_some() && input.query.is_some() {
        return Err(CommandError::Invalid("pass either q or query, not both".into()));
    }

    let mut out = Map::new();
    if let Some(status) = input.status {
        out.insert("status".into(), json!(status));
    }
    if let Some(contact_id) = input.contact_id {
        out.insert("contact_id".into(), json!(contact_id));
    }
    if let Some(open_only) = input.open_only {
        out.insert("open_only".into(), json!(open_only));
    }
    if let Some(without_ledger_entry) = input.without_ledger_entry {
        out.insert("without_ledger_entry".into(), json!(without_ledger_entry));
    }
    if let Some(from) = input.since.or(input.from) {
        out.insert("from".into(), json!(from));
    }
    if let Some(to) = input.until.or(input.to) {
        out.insert("to".into(), json!(to));
    }
    if let Some(query) = input.q.or(input.query) {
        out.insert("query".into(), json!(query));
    }
    if let Some(limit) = input.limit {
        out.insert("limit".into(), json!(limit));
    }
    Ok(Value::Object(out))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProposeAutomationInput {
    #[serde(default)]
    title: Option<String>,
    name: String,
    description_pattern: String,
    #[serde(default)]
    rule_action: Option<String>,
    #[serde(default)]
    automation_action: Option<String>,
    #[serde(default)]
    category_account_id: Option<Uuid>,
    #[serde(default)]
    category_account_number: Option<String>,
    #[serde(default)]
    feed_account_id: Option<Uuid>,
    #[serde(default)]
    contact_id: Option<Uuid>,
    #[serde(default)]
    amount_match: Option<String>,
    #[serde(default)]
    amount_value_cents: Option<i64>,
    #[serde(default)]
    amount_value_minor: Option<i64>,
    #[serde(default)]
    amount_max_cents: Option<i64>,
    #[serde(default)]
    amount_max_minor: Option<i64>,
    rationale: String,
}

fn adapt_propose_automation(args: Value) -> Result<Value, CommandError> {
    let input: ProposeAutomationInput = crate::commands::parse(args)?;

    let rule_action = match (input.rule_action, input.automation_action) {
        (Some(_), Some(_)) => {
            return Err(CommandError::Invalid(
                "provide either rule_action or automation_action, not both".into(),
            ));
        }
        (Some(a), None) | (None, Some(a)) => {
            if a == "assign" {
                return Err(CommandError::refused(
                    "invalid_rule_action",
                    "assign automations belong on a personal ledger and are not supported on company ledgers",
                ));
            }
            Some(a)
        }
        (None, None) => None,
    };

    let amount_value_cents = match (input.amount_value_cents, input.amount_value_minor) {
        (Some(_), Some(_)) => {
            return Err(CommandError::Invalid(
                "provide either amount_value_cents or amount_value_minor, not both".into(),
            ));
        }
        (Some(v), None) | (None, Some(v)) => Some(v),
        (None, None) => None,
    };

    let amount_max_cents = match (input.amount_max_cents, input.amount_max_minor) {
        (Some(_), Some(_)) => {
            return Err(CommandError::Invalid(
                "provide either amount_max_cents or amount_max_minor, not both".into(),
            ));
        }
        (Some(v), None) | (None, Some(v)) => Some(v),
        (None, None) => None,
    };

    let mut payload = Map::new();
    payload.insert("name".into(), json!(input.name));
    payload.insert("description_pattern".into(), json!(input.description_pattern));
    if let Some(a) = rule_action {
        payload.insert("rule_action".into(), json!(a));
    }
    if let Some(id) = input.category_account_id {
        payload.insert("category_account_id".into(), json!(id));
    }
    if let Some(num) = input.category_account_number {
        payload.insert("category_account_number".into(), json!(num));
    }
    if let Some(id) = input.feed_account_id {
        payload.insert("feed_account_id".into(), json!(id));
    }
    if let Some(id) = input.contact_id {
        payload.insert("contact_id".into(), json!(id));
    }
    if let Some(m) = input.amount_match {
        payload.insert("amount_match".into(), json!(m));
    }
    if let Some(v) = amount_value_cents {
        payload.insert("amount_value_cents".into(), json!(v));
    }
    if let Some(v) = amount_max_cents {
        payload.insert("amount_max_cents".into(), json!(v));
    }

    Ok(json!({
        "kind": "automation",
        "title": input.title,
        "rationale": input.rationale,
        "payload": Value::Object(payload),
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateItemVerbInput {
    name: String,
    #[serde(default)]
    sku: Option<String>,
    #[serde(default)]
    base_unit: Option<String>,
    #[serde(default)]
    default_cost_minor: Option<i64>,
    #[serde(default)]
    default_cost_cents: Option<i64>,
    #[serde(default)]
    inventory_account_id: Option<Uuid>,
    #[serde(default)]
    cogs_account_id: Option<Uuid>,
    #[serde(default)]
    external_source: Option<String>,
    #[serde(default)]
    external_id: Option<String>,
}

fn adapt_create_item(args: Value) -> Result<Value, CommandError> {
    let input: CreateItemVerbInput = crate::commands::parse(args)?;
    let default_cost = match (input.default_cost_minor, input.default_cost_cents) {
        (Some(_), Some(_)) => {
            return Err(CommandError::Invalid(
                "provide either default_cost_minor or default_cost_cents, not both".into(),
            ));
        }
        (Some(v), None) | (None, Some(v)) => Some(v),
        (None, None) => None,
    };

    let mut out = Map::new();
    out.insert("name".into(), json!(input.name));
    if let Some(sku) = input.sku {
        out.insert("sku".into(), json!(sku));
    }
    if let Some(base_unit) = input.base_unit {
        out.insert("base_unit".into(), json!(base_unit));
    }
    if let Some(cost) = default_cost {
        out.insert("default_cost_cents".into(), json!(cost));
    }
    if let Some(id) = input.inventory_account_id {
        out.insert("inventory_account_id".into(), json!(id));
    }
    if let Some(id) = input.cogs_account_id {
        out.insert("cogs_account_id".into(), json!(id));
    }
    if let Some(src) = input.external_source {
        out.insert("external_source".into(), json!(src));
    }
    if let Some(ext) = input.external_id {
        out.insert("external_id".into(), json!(ext));
    }
    // Rails `create_item` is idempotent: match by SKU (or case-insensitive name when no SKU).
    out.insert("idempotent".into(), json!(true));
    Ok(Value::Object(out))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TransferLinkInput {
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    rationale: Option<String>,
    left_transaction_id: Uuid,
    right_transaction_id: Uuid,
}

fn adapt_transfer_link(args: Value, preview: bool) -> Result<Value, CommandError> {
    let input: TransferLinkInput = crate::commands::parse(args)?;
    let rationale = match input.rationale {
        Some(r) => r,
        None if preview => {
            "Dry-run transfer link preview; pass dry_run=false with a rationale to queue a proposal.".to_owned()
        }
        None => {
            return Err(CommandError::refused(
                "invalid_rationale",
                "rationale is required when dry_run is false (10-2000 characters)",
            ));
        }
    };

    Ok(json!({
        "kind": "transfer_link",
        "title": input.title,
        "rationale": rationale,
        "payload": {
            "left_transaction_id": input.left_transaction_id,
            "right_transaction_id": input.right_transaction_id,
        }
    }))
}

/// Rails `get_match_candidates` and `match_transaction` took `transaction_id`;
/// the rebuild's `bank_transaction.match_candidates` and
/// `bank_transaction.match` take `id`.
fn adapt_transaction_id_to_id(mut args: Value) -> Result<Value, CommandError> {
    if let Some(obj) = args.as_object_mut()
        && let Some(txn_id) = obj.remove("transaction_id")
    {
        if obj.contains_key("id") {
            return Err(CommandError::Invalid(
                "pass either id or transaction_id, not both".into(),
            ));
        }
        obj.insert("id".into(), txn_id);
    }
    Ok(args)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DraftReconciliationAdapterInput {
    #[serde(default)]
    account_id: Option<Uuid>,
    #[serde(default)]
    account_number: Option<String>,
    end_date: String,
    #[serde(default)]
    ending_balance_cents: Option<i64>,
    #[serde(default)]
    ending_balance_minor: Option<i64>,
    #[serde(default)]
    journal_line_ids: Option<Vec<Uuid>>,
}

fn adapt_draft_reconciliation(args: Value) -> Result<Value, CommandError> {
    let input: DraftReconciliationAdapterInput = crate::commands::parse(args)?;
    let ending_balance_cents = match (input.ending_balance_cents, input.ending_balance_minor) {
        (Some(a), Some(b)) if a != b => {
            return Err(CommandError::Invalid(
                "ending_balance_cents and ending_balance_minor cannot disagree".into(),
            ));
        }
        (Some(a), _) => a,
        (None, Some(b)) => b,
        (None, None) => {
            return Err(CommandError::Invalid(
                "ending_balance_cents (or ending_balance_minor) is required".into(),
            ));
        }
    };
    let mut out = Map::new();
    if let Some(id) = input.account_id {
        out.insert("account_id".into(), json!(id));
    }
    if let Some(num) = input.account_number {
        out.insert("account_number".into(), json!(num));
    }
    out.insert("end_date".into(), json!(input.end_date));
    out.insert("ending_balance_cents".into(), json!(ending_balance_cents));
    if let Some(ids) = input.journal_line_ids {
        out.insert("journal_line_ids".into(), json!(ids));
    }
    Ok(Value::Object(out))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PostInvoiceInput {
    invoice_id: Uuid,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    rationale: Option<String>,
}

fn adapt_post_invoice(args: Value, preview: bool) -> Result<Value, CommandError> {
    let input: PostInvoiceInput = crate::commands::parse(args)?;
    let rationale = match input.rationale {
        Some(r) => r,
        None if preview => {
            "Dry-run invoice posting preview; pass dry_run=false to queue a proposal for human approval.".to_owned()
        }
        None => format!("Queue invoice {} for posting upon human review.", input.invoice_id),
    };
    Ok(json!({
        "kind": "invoice_post",
        "title": input.title,
        "rationale": rationale,
        "payload": {
            "invoice_id": input.invoice_id,
        }
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GetBusinessContextVerbInput {
    #[serde(default)]
    context_key: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    q: Option<String>,
    #[serde(default)]
    query: Option<String>,
    #[serde(default)]
    limit: Option<i64>,
}

fn adapt_get_business_context(args: Value) -> Result<Value, CommandError> {
    let input: GetBusinessContextVerbInput = crate::commands::parse(args)?;
    let q = match (input.q, input.query) {
        (Some(_), Some(_)) => {
            return Err(CommandError::Invalid("pass either q or query, not both".into()));
        }
        (Some(v), None) | (None, Some(v)) => Some(v),
        (None, None) => None,
    };
    let mut out = Map::new();
    if let Some(k) = input.context_key {
        out.insert("context_key".into(), json!(k));
    }
    if let Some(s) = input.status {
        out.insert("status".into(), json!(s));
    }
    if let Some(q) = q {
        out.insert("q".into(), json!(q));
    }
    if let Some(limit) = input.limit {
        out.insert("limit".into(), json!(limit));
    }
    Ok(Value::Object(out))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AskOwnerVerbInput {
    context_key: String,
    #[serde(default)]
    title: Option<String>,
    question: String,
    #[serde(default)]
    why_it_matters: Option<String>,
    #[serde(default)]
    options: Option<Vec<String>>,
    #[serde(default)]
    resources: Option<Value>,
}

fn adapt_ask_owner(args: Value) -> Result<Value, CommandError> {
    let input: AskOwnerVerbInput = crate::commands::parse(args)?;
    let mut out = Map::new();
    out.insert("context_key".into(), json!(input.context_key));
    if let Some(title) = input.title {
        out.insert("title".into(), json!(title));
    }
    out.insert("question".into(), json!(input.question));
    if let Some(why) = input.why_it_matters {
        out.insert("why_it_matters".into(), json!(why));
    }
    if let Some(options) = input.options {
        out.insert("options".into(), json!(options));
    }
    if let Some(resources) = input.resources {
        out.insert("resources".into(), resources);
    }
    Ok(Value::Object(out))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RecordOwnerDecisionVerbInput {
    context_key: String,
    #[serde(default)]
    title: Option<String>,
    question: String,
    #[serde(default)]
    answer: Option<String>,
    #[serde(default)]
    memory_scope: Option<String>,
    #[serde(default)]
    why_it_matters: Option<String>,
    #[serde(default)]
    source_note: Option<String>,
    #[serde(default)]
    resources: Option<Value>,
}

fn adapt_record_owner_decision(args: Value) -> Result<Value, CommandError> {
    let input: RecordOwnerDecisionVerbInput = crate::commands::parse(args)?;
    let mut out = Map::new();
    out.insert("context_key".into(), json!(input.context_key));
    if let Some(title) = input.title {
        out.insert("title".into(), json!(title));
    }
    out.insert("question".into(), json!(input.question));
    if let Some(answer) = input.answer {
        out.insert("answer".into(), json!(answer));
    }
    if let Some(scope) = input.memory_scope {
        out.insert("memory_scope".into(), json!(scope));
    }
    if let Some(why) = input.why_it_matters {
        out.insert("why_it_matters".into(), json!(why));
    }
    if let Some(note) = input.source_note {
        out.insert("source_note".into(), json!(note));
    }
    if let Some(resources) = input.resources {
        out.insert("resources".into(), resources);
    }
    Ok(Value::Object(out))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct IssueToJobVerbInput {
    item_id: Uuid,
    segment_id: Uuid,
    quantity: PercentValue,
    #[serde(default)]
    occurred_on: Option<String>,
    #[serde(default)]
    memo: Option<String>,
}

fn adapt_issue_to_job(args: Value) -> Result<Value, CommandError> {
    let input: IssueToJobVerbInput = crate::commands::parse(args)?;
    let mut out = Map::new();
    out.insert("item_id".into(), json!(input.item_id));
    out.insert("segment_id".into(), json!(input.segment_id));
    out.insert("quantity".into(), json!(input.quantity.into_decimal_string()));
    if let Some(d) = input.occurred_on {
        out.insert("occurred_on".into(), json!(d));
    }
    if let Some(m) = input.memo {
        out.insert("memo".into(), json!(m));
    }
    Ok(Value::Object(out))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AdjustInventoryVerbInput {
    item_id: Uuid,
    quantity_delta: PercentValue,
    reason: String,
    #[serde(default)]
    occurred_on: Option<String>,
    #[serde(default)]
    offset_account_id: Option<Uuid>,
    #[serde(default)]
    unit_cost_minor: Option<i64>,
    #[serde(default)]
    unit_cost_cents: Option<i64>,
    #[serde(default)]
    memo: Option<String>,
}

fn adapt_adjust_inventory(args: Value) -> Result<Value, CommandError> {
    let input: AdjustInventoryVerbInput = crate::commands::parse(args)?;
    let unit_cost = match (input.unit_cost_minor, input.unit_cost_cents) {
        (Some(_), Some(_)) => {
            return Err(CommandError::Invalid(
                "provide either unit_cost_minor or unit_cost_cents, not both".into(),
            ));
        }
        (Some(v), None) | (None, Some(v)) => Some(v),
        (None, None) => None,
    };

    let mut out = Map::new();
    out.insert("item_id".into(), json!(input.item_id));
    out.insert(
        "quantity_delta".into(),
        json!(input.quantity_delta.into_decimal_string()),
    );
    out.insert("reason".into(), json!(input.reason));
    if let Some(d) = input.occurred_on {
        out.insert("occurred_on".into(), json!(d));
    }
    if let Some(id) = input.offset_account_id {
        out.insert("offset_account_id".into(), json!(id));
    }
    if let Some(cost) = unit_cost {
        out.insert("unit_cost_cents".into(), json!(cost));
    }
    if let Some(m) = input.memo {
        out.insert("memo".into(), json!(m));
    }
    Ok(Value::Object(out))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CountInventoryVerbInput {
    item_id: Uuid,
    counted_quantity: PercentValue,
    #[serde(default)]
    occurred_on: Option<String>,
    #[serde(default)]
    offset_account_id: Option<Uuid>,
    #[serde(default)]
    unit_cost_minor: Option<i64>,
    #[serde(default)]
    unit_cost_cents: Option<i64>,
    #[serde(default)]
    memo: Option<String>,
}

fn adapt_count_inventory(args: Value) -> Result<Value, CommandError> {
    let input: CountInventoryVerbInput = crate::commands::parse(args)?;
    let unit_cost = match (input.unit_cost_minor, input.unit_cost_cents) {
        (Some(_), Some(_)) => {
            return Err(CommandError::Invalid(
                "provide either unit_cost_minor or unit_cost_cents, not both".into(),
            ));
        }
        (Some(v), None) | (None, Some(v)) => Some(v),
        (None, None) => None,
    };

    let mut out = Map::new();
    out.insert("item_id".into(), json!(input.item_id));
    out.insert(
        "counted_quantity".into(),
        json!(input.counted_quantity.into_decimal_string()),
    );
    if let Some(d) = input.occurred_on {
        out.insert("occurred_on".into(), json!(d));
    }
    if let Some(id) = input.offset_account_id {
        out.insert("offset_account_id".into(), json!(id));
    }
    if let Some(cost) = unit_cost {
        out.insert("unit_cost_cents".into(), json!(cost));
    }
    if let Some(m) = input.memo {
        out.insert("memo".into(), json!(m));
    }
    Ok(Value::Object(out))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AcknowledgeTransactionsVerbInput {
    #[serde(default)]
    id: Option<Uuid>,
    #[serde(default)]
    ids: Option<Vec<Uuid>>,
    #[serde(default)]
    transaction_ids: Option<Vec<Uuid>>,
    note: String,
}

fn adapt_acknowledge_transactions(args: Value) -> Result<Value, CommandError> {
    let input: AcknowledgeTransactionsVerbInput = crate::commands::parse(args)?;
    let batch_ids = match (input.transaction_ids, input.ids) {
        (Some(_), Some(_)) => {
            return Err(CommandError::Invalid(
                "provide either transaction_ids or ids, not both".into(),
            ));
        }
        (Some(v), None) | (None, Some(v)) => Some(v),
        (None, None) => None,
    };
    match (input.id, batch_ids) {
        (Some(_), Some(_)) => Err(CommandError::Invalid(
            "provide either id or transaction_ids/ids, not both".into(),
        )),
        (None, None) => Err(CommandError::Invalid("transaction_ids (or id/ids) is required".into())),
        (Some(id), None) => Ok(json!({ "id": id, "note": input.note })),
        (None, Some(ids)) => Ok(json!({ "ids": ids, "note": input.note })),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ApplyCustomerPaymentItemInput {
    invoice_id: Uuid,
    #[serde(default)]
    amount_minor: Option<i64>,
    #[serde(default)]
    amount_cents: Option<i64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ApplyCustomerPaymentInput {
    #[serde(default)]
    payment_id: Option<Uuid>,
    applications: Vec<ApplyCustomerPaymentItemInput>,
    #[serde(default)]
    contact_id: Option<Uuid>,
    #[serde(default)]
    received_at: Option<String>,
    #[serde(default)]
    applied_on: Option<String>,
    #[serde(default)]
    amount_minor: Option<i64>,
    #[serde(default)]
    amount_cents: Option<i64>,
    #[serde(default)]
    currency: Option<String>,
    #[serde(default)]
    method: Option<String>,
    #[serde(default)]
    reference: Option<String>,
    #[serde(default)]
    payment_reference: Option<String>,
    #[serde(default)]
    imported_transaction_id: Option<Uuid>,
    #[serde(default)]
    memo: Option<String>,
    #[serde(default)]
    notes: Option<String>,
    #[serde(default)]
    post_gl: Option<bool>,
    #[serde(default)]
    receipt_mode: Option<String>,
}

fn adapt_apply_customer_payment(args: Value) -> Result<Value, CommandError> {
    let input: ApplyCustomerPaymentInput = crate::commands::parse(args)?;

    let mut apps = Vec::with_capacity(input.applications.len());
    for (idx, item) in input.applications.into_iter().enumerate() {
        let amount = match (item.amount_minor, item.amount_cents) {
            (Some(a), Some(b)) if a != b => {
                return Err(CommandError::Invalid(format!(
                    "application {}: amount_minor and amount_cents cannot disagree",
                    idx + 1
                )));
            }
            (Some(a), _) => a,
            (None, Some(b)) => b,
            (None, None) => {
                return Err(CommandError::Invalid(format!(
                    "application {}: amount_minor (or amount_cents) is required",
                    idx + 1
                )));
            }
        };
        apps.push(json!({
            "invoice_id": item.invoice_id,
            "amount_cents": amount,
        }));
    }

    let amount_cents = match (input.amount_minor, input.amount_cents) {
        (Some(a), Some(b)) if a != b => {
            return Err(CommandError::Invalid(
                "amount_minor and amount_cents cannot disagree".into(),
            ));
        }
        (Some(a), _) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    };

    let payment_reference = match (input.reference, input.payment_reference) {
        (Some(_), Some(_)) => {
            return Err(CommandError::Invalid(
                "provide either reference or payment_reference, not both".into(),
            ));
        }
        (Some(r), None) | (None, Some(r)) => Some(r),
        (None, None) => None,
    };

    let notes = match (input.memo, input.notes) {
        (Some(_), Some(_)) => {
            return Err(CommandError::Invalid("provide either memo or notes, not both".into()));
        }
        (Some(n), None) | (None, Some(n)) => Some(n),
        (None, None) => None,
    };

    let receipt_mode = match (input.post_gl, input.receipt_mode) {
        (Some(true), Some(ref rm)) if rm != "clearing" => {
            return Err(CommandError::Invalid("post_gl=true conflicts with receipt_mode".into()));
        }
        (Some(false), Some(ref rm)) if rm != "bank_deposit" => {
            return Err(CommandError::Invalid(
                "post_gl=false conflicts with receipt_mode".into(),
            ));
        }
        (Some(true), None) => Some("clearing".to_owned()),
        (Some(false), None) => Some("bank_deposit".to_owned()),
        (_, Some(rm)) => Some(rm),
        (None, None) => None,
    };

    let mut out = Map::new();
    out.insert("applications".into(), Value::Array(apps));
    if let Some(id) = input.payment_id {
        out.insert("payment_id".into(), json!(id));
    }
    if let Some(id) = input.contact_id {
        out.insert("contact_id".into(), json!(id));
    }
    if let Some(ts) = input.received_at {
        out.insert("received_at".into(), json!(ts));
    }
    if let Some(d) = input.applied_on {
        out.insert("applied_on".into(), json!(d));
    }
    if let Some(amt) = amount_cents {
        out.insert("amount_cents".into(), json!(amt));
    }
    if let Some(cur) = input.currency {
        out.insert("currency".into(), json!(cur));
    }
    if let Some(m) = input.method {
        out.insert("method".into(), json!(m));
    }
    if let Some(r) = payment_reference {
        out.insert("payment_reference".into(), json!(r));
    }
    if let Some(n) = notes {
        out.insert("notes".into(), json!(n));
    }
    if let Some(rm) = receipt_mode {
        out.insert("receipt_mode".into(), json!(rm));
    }
    if let Some(txn) = input.imported_transaction_id {
        out.insert("imported_transaction_id".into(), json!(txn));
    }
    Ok(Value::Object(out))
}

fn adapt_get_ar_aging(args: Value) -> Result<Value, CommandError> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct GetArAgingArgs {
        as_of: Option<String>,
        date_basis: Option<String>,
        basis: Option<String>,
        currency: Option<String>,
        contact_id: Option<Uuid>,
    }

    let input: GetArAgingArgs =
        serde_json::from_value(args).map_err(|e| CommandError::Invalid(format!("invalid input: {e}")))?;

    let date_basis = match (input.date_basis, input.basis) {
        (Some(db), Some(b)) if db != b => {
            return Err(CommandError::Invalid(
                "date_basis and basis cannot disagree; provide only one".into(),
            ));
        }
        (Some(db), _) => Some(db),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    };

    let mut out = Map::new();
    if let Some(as_of) = input.as_of {
        out.insert("as_of".into(), json!(as_of));
    }
    if let Some(db) = date_basis {
        out.insert("date_basis".into(), json!(db));
    }
    if let Some(cur) = input.currency {
        out.insert("currency".into(), json!(cur));
    }
    if let Some(cid) = input.contact_id {
        out.insert("contact_id".into(), json!(cid));
    }
    Ok(Value::Object(out))
}

async fn adapt_rails_verb_input(
    state: &AppState,
    company_id: Uuid,
    mapping: &VerbMapping,
    args: Value,
    preview: bool,
) -> Result<Value, CommandError> {
    match mapping.verb {
        "list_pending_transactions" => adapt_list_pending_transactions(args),
        "categorize_transactions" => adapt_categorize_transactions(args, preview),
        "propose_journal_entry" => adapt_propose_journal_entry(state, company_id, args).await,
        "propose_reversal" => adapt_propose_reversal(args),
        "propose_closing_entry" => adapt_propose_closing_entry(args),
        "propose_automation" => adapt_propose_automation(args),
        "transfer_link" => adapt_transfer_link(args, preview),
        "find_contacts" => adapt_find_contacts(args),
        "get_loan" => adapt_get_loan(args),
        "list_customer_invoices" => adapt_list_customer_invoices(args),
        "post_invoice" => adapt_post_invoice(args, preview),
        "apply_customer_payment" => adapt_apply_customer_payment(args),
        "apply_vendor_payment" => adapt_apply_vendor_payment(args),
        "record_loan_payment" => adapt_record_loan_payment(args),
        "create_item" => adapt_create_item(args),
        "get_match_candidates" | "match_transaction" => adapt_transaction_id_to_id(args),
        "draft_reconciliation" => adapt_draft_reconciliation(args),
        "get_business_context" => adapt_get_business_context(args),
        "ask_owner" => adapt_ask_owner(args),
        "record_owner_decision" => adapt_record_owner_decision(args),
        "issue_to_job" => adapt_issue_to_job(args),
        "adjust_inventory" => adapt_adjust_inventory(args),
        "count_inventory" => adapt_count_inventory(args),
        "acknowledge_transactions" => adapt_acknowledge_transactions(args),
        "get_clearing_candidates" | "settle_clearing" => adapt_record_loan_payment(args),
        "get_ar_aging" => adapt_get_ar_aging(args),
        "get_contact_statement" => adapt_get_contact_statement(args),
        "send_contact_statement" => adapt_send_contact_statement(args),
        "get_vendor" => adapt_get_vendor(args),
        _ => Ok(args),
    }
}

fn adapt_get_contact_statement(args: Value) -> Result<Value, CommandError> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum ContactIdsArg {
        List(Vec<Uuid>),
        Csv(String),
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct GetContactStatementArgs {
        contact_id: Option<Uuid>,
        contact_ids: Option<ContactIdsArg>,
        from: Option<String>,
        to: Option<String>,
        currency: Option<String>,
        include_ap: Option<bool>,
    }

    let input: GetContactStatementArgs =
        serde_json::from_value(args).map_err(|e| CommandError::Invalid(format!("invalid input: {e}")))?;

    let mut out = Map::new();
    if let Some(cid) = input.contact_id {
        out.insert("contact_id".into(), json!(cid));
    }
    if let Some(cids) = input.contact_ids {
        let parsed: Vec<Uuid> = match cids {
            ContactIdsArg::List(v) => v,
            ContactIdsArg::Csv(s) => s
                .split(',')
                .map(str::trim)
                .filter(|p| !p.is_empty())
                .map(|p| {
                    Uuid::parse_str(p)
                        .map_err(|e| CommandError::Invalid(format!("invalid UUID in contact_ids ({p:?}): {e}")))
                })
                .collect::<Result<Vec<_>, _>>()?,
        };
        out.insert("contact_ids".into(), json!(parsed));
    }
    if let Some(from) = input.from {
        out.insert("from".into(), json!(from));
    }
    if let Some(to) = input.to {
        out.insert("to".into(), json!(to));
    }
    if let Some(cur) = input.currency {
        out.insert("currency".into(), json!(cur));
    }
    if let Some(inc) = input.include_ap {
        out.insert("include_ap".into(), json!(inc));
    }
    Ok(Value::Object(out))
}

fn adapt_send_contact_statement(args: Value) -> Result<Value, CommandError> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum ToArg {
        Emails(Vec<String>),
        Date(String),
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct SendContactStatementArgs {
        contact_id: Uuid,
        recipients: Option<Vec<String>>,
        to: Option<ToArg>,
        cc: Option<Vec<String>>,
        subject: Option<String>,
        message: Option<String>,
        from: Option<String>,
        as_of: Option<String>,
        currency: Option<String>,
    }

    let input: SendContactStatementArgs =
        serde_json::from_value(args).map_err(|e| CommandError::Invalid(format!("invalid input: {e}")))?;

    let (resolved_to, resolved_as_of) = match (input.recipients, input.to, input.as_of) {
        (Some(_), Some(ToArg::Emails(_)), _) => {
            return Err(CommandError::Invalid(
                "provide either recipients or to (email array), not both".into(),
            ));
        }
        (_, Some(ToArg::Date(_)), Some(_)) => {
            return Err(CommandError::Invalid(
                "provide either to (date) or as_of, not both".into(),
            ));
        }
        (Some(r), Some(ToArg::Date(d)), None) => (Some(r), Some(d)),
        (Some(r), None, as_of) => (Some(r), as_of),
        (None, Some(ToArg::Emails(e)), as_of) => (Some(e), as_of),
        (None, Some(ToArg::Date(d)), None) => (None, Some(d)),
        (None, None, as_of) => (None, as_of),
    };

    let mut out = Map::new();
    out.insert("contact_id".into(), json!(input.contact_id));
    if let Some(to) = resolved_to {
        out.insert("to".into(), json!(to));
    }
    if let Some(cc) = input.cc {
        out.insert("cc".into(), json!(cc));
    }
    if let Some(subject) = input.subject {
        out.insert("subject".into(), json!(subject));
    }
    if let Some(message) = input.message {
        out.insert("message".into(), json!(message));
    }
    if let Some(from) = input.from {
        out.insert("from".into(), json!(from));
    }
    if let Some(as_of) = resolved_as_of {
        out.insert("as_of".into(), json!(as_of));
    }
    if let Some(cur) = input.currency {
        out.insert("currency".into(), json!(cur));
    }
    Ok(Value::Object(out))
}

fn adapt_apply_vendor_payment(args: Value) -> Result<Value, CommandError> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct VendorAppItem {
        bill_id: Uuid,
        #[serde(default)]
        amount_minor: Option<i64>,
        #[serde(default)]
        amount_cents: Option<i64>,
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct ApplyVendorPaymentArgs {
        #[serde(default)]
        vendor_payment_id: Option<Uuid>,
        #[serde(default)]
        duplicate_of_vendor_payment_id: Option<Uuid>,
        #[serde(default)]
        applications: Vec<VendorAppItem>,
        #[serde(default)]
        contact_id: Option<Uuid>,
        #[serde(default)]
        paid_at: Option<String>,
        #[serde(default)]
        applied_on: Option<String>,
        #[serde(default)]
        amount_minor: Option<i64>,
        #[serde(default)]
        amount_cents: Option<i64>,
        #[serde(default)]
        currency: Option<String>,
        #[serde(default)]
        method: Option<String>,
        #[serde(default)]
        reference: Option<String>,
        #[serde(default)]
        payment_reference: Option<String>,
        #[serde(default)]
        imported_transaction_id: Option<Uuid>,
        #[serde(default)]
        memo: Option<String>,
        #[serde(default)]
        notes: Option<String>,
        #[serde(default)]
        post_gl: Option<bool>,
        #[serde(default)]
        notify_vendor: Option<bool>,
        #[serde(default)]
        evidence: Option<Value>,
    }

    let input: ApplyVendorPaymentArgs = crate::commands::parse(args)?;

    let mut apps = Vec::with_capacity(input.applications.len());
    for (idx, item) in input.applications.into_iter().enumerate() {
        let amount = match (item.amount_minor, item.amount_cents) {
            (Some(a), Some(b)) if a != b => {
                return Err(CommandError::Invalid(format!(
                    "application {}: amount_minor and amount_cents cannot disagree",
                    idx + 1
                )));
            }
            (Some(a), _) => a,
            (None, Some(b)) => b,
            (None, None) => {
                return Err(CommandError::Invalid(format!(
                    "application {}: amount_minor (or amount_cents) is required",
                    idx + 1
                )));
            }
        };
        apps.push(json!({
            "bill_id": item.bill_id,
            "amount_cents": amount,
        }));
    }

    let amount_cents = match (input.amount_minor, input.amount_cents) {
        (Some(a), Some(b)) if a != b => {
            return Err(CommandError::Invalid(
                "amount_minor and amount_cents cannot disagree".into(),
            ));
        }
        (Some(a), _) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    };

    let payment_reference = match (input.reference, input.payment_reference) {
        (Some(_), Some(_)) => {
            return Err(CommandError::Invalid(
                "provide either reference or payment_reference, not both".into(),
            ));
        }
        (Some(r), None) | (None, Some(r)) => Some(r),
        (None, None) => None,
    };

    let notes = match (input.memo, input.notes) {
        (Some(_), Some(_)) => {
            return Err(CommandError::Invalid("provide either memo or notes, not both".into()));
        }
        (Some(n), None) | (None, Some(n)) => Some(n),
        (None, None) => None,
    };

    let mut out = Map::new();
    out.insert("applications".into(), Value::Array(apps));
    if let Some(id) = input.vendor_payment_id {
        out.insert("vendor_payment_id".into(), json!(id));
    }
    if let Some(id) = input.duplicate_of_vendor_payment_id {
        out.insert("duplicate_of_vendor_payment_id".into(), json!(id));
    }
    if let Some(id) = input.contact_id {
        out.insert("contact_id".into(), json!(id));
    }
    if let Some(ts) = input.paid_at {
        out.insert("paid_at".into(), json!(ts));
    }
    if let Some(d) = input.applied_on {
        out.insert("applied_on".into(), json!(d));
    }
    if let Some(amt) = amount_cents {
        out.insert("amount_cents".into(), json!(amt));
    }
    if let Some(cur) = input.currency {
        out.insert("currency".into(), json!(cur));
    }
    if let Some(m) = input.method {
        out.insert("method".into(), json!(m));
    }
    if let Some(r) = payment_reference {
        out.insert("payment_reference".into(), json!(r));
    }
    if let Some(n) = notes {
        out.insert("notes".into(), json!(n));
    }
    if let Some(txn) = input.imported_transaction_id {
        out.insert("imported_transaction_id".into(), json!(txn));
    }
    if let Some(post_gl) = input.post_gl {
        out.insert("post_gl".into(), json!(post_gl));
    }
    if let Some(notify) = input.notify_vendor {
        out.insert("notify_vendor".into(), json!(notify));
    }
    if let Some(ev) = input.evidence {
        out.insert("evidence".into(), ev);
    }
    Ok(Value::Object(out))
}

fn adapt_get_vendor(args: Value) -> Result<Value, CommandError> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct GetVendorArgs {
        #[serde(default)]
        contact_id: Option<Uuid>,
        #[serde(default)]
        id: Option<Uuid>,
        #[serde(default)]
        name: Option<String>,
        #[serde(default)]
        email_from: Option<String>,
        #[serde(default)]
        payments_limit: Option<i64>,
        #[serde(default)]
        documents_limit: Option<i64>,
    }

    let input: GetVendorArgs = crate::commands::parse(args)?;
    let contact_id = match (input.contact_id, input.id) {
        (Some(a), Some(b)) if a != b => {
            return Err(CommandError::Invalid(
                "provide either contact_id or id, not two different values".into(),
            ));
        }
        (Some(a), _) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    };
    let _ = input.documents_limit;

    let mut out = Map::new();
    if let Some(cid) = contact_id {
        out.insert("contact_id".into(), json!(cid));
    }
    if let Some(name) = input.name {
        out.insert("name".into(), json!(name));
    }
    if let Some(email_from) = input.email_from {
        out.insert("email_from".into(), json!(email_from));
    }
    if let Some(limit) = input.payments_limit {
        out.insert("payments_limit".into(), json!(limit));
    }
    Ok(Value::Object(out))
}

fn tool_error(e: &CommandError) -> Value {
    let msg = match e {
        CommandError::Internal(_) => "internal error".to_owned(),
        other => other.to_string(),
    };
    let mut err = json!({ "code": e.code(), "message": msg });
    if let Some(extra) = e.extra()
        && let Some(obj) = err.as_object_mut()
    {
        for (k, v) in extra {
            obj.insert(k.clone(), v.clone());
        }
    }
    if let Some(decision) = e.decision() {
        err["decision"] = json!(decision);
    }
    json!({ "isError": true, "content": [{ "type": "text", "text": err.to_string() }] })
}

fn extract_mcp_run_id(args: &mut Value) -> Result<Option<Uuid>, CommandError> {
    let Some(obj) = args.as_object_mut() else {
        return Ok(None);
    };
    let parse_opt = |obj: &mut Map<String, Value>, key: &str| -> Result<Option<Uuid>, CommandError> {
        match obj.remove(key) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(s)) => {
                let trimmed = s.trim();
                if trimmed.is_empty() {
                    Ok(None)
                } else {
                    Uuid::parse_str(trimmed)
                        .map(Some)
                        .map_err(|_| CommandError::Invalid(format!("{key} must be a valid UUID")))
                }
            }
            Some(_) => Err(CommandError::Invalid(format!("{key} must be a UUID string"))),
        }
    };
    let run_id = parse_opt(obj, "run_id")?;
    let session_id = parse_opt(obj, "session_id")?;
    match (run_id, session_id) {
        (Some(a), Some(b)) if a != b => Err(CommandError::Invalid(
            "run_id and session_id cannot specify different values".into(),
        )),
        (Some(a), _) => Ok(Some(a)),
        (None, b) => Ok(b),
    }
}

pub async fn handle(
    State(state): State<AppState>,
    actor: Authenticated,
    headers: axum::http::HeaderMap,
    Json(req): Json<Value>,
) -> Response {
    let id = req.get("id").cloned().unwrap_or(Value::Null);
    let Actor::Agent { company_id, .. } = &actor.0 else {
        return rpc_error(id, -32001, "MCP needs an agent key");
    };
    let company_id = *company_id;
    let method = req["method"].as_str().unwrap_or("");
    let result = match method {
        "initialize" => json!({
            "protocolVersion": PROTOCOL_VERSION,
            "capabilities": { "tools": {} },
            "serverInfo": { "name": "visibooks", "version": env!("CARGO_PKG_VERSION") }
        }),
        "notifications/initialized" => return axum::http::StatusCode::ACCEPTED.into_response(),
        "ping" => json!({}),
        "tools/list" => json!({ "tools": tools_for(&actor.0) }),
        "tools/call" => {
            let name = req["params"]["name"].as_str().unwrap_or("");
            let resolved = match resolve_tool(name) {
                Ok(r) => r,
                Err(msg) => return rpc_error(id, -32602, &msg),
            };
            let spec = resolved.spec();
            let mut args = req["params"]["arguments"].clone();
            if args.is_null() {
                args = json!({});
            }
            let header_run_id = match crate::extract_run_id_header(&headers) {
                Ok(id) => id,
                Err(e) => return Json(json!({ "jsonrpc": "2.0", "id": id, "result": tool_error(&e) })).into_response(),
            };
            let arg_run_id = match extract_mcp_run_id(&mut args) {
                Ok(id) => id,
                Err(e) => return Json(json!({ "jsonrpc": "2.0", "id": id, "result": tool_error(&e) })).into_response(),
            };
            let run_id = match (arg_run_id, header_run_id) {
                (Some(a), Some(b)) if a != b => {
                    let e = CommandError::Invalid("run_id in arguments and X-VisiBooks-Run-Id header disagree".into());
                    return Json(json!({ "jsonrpc": "2.0", "id": id, "result": tool_error(&e) })).into_response();
                }
                (Some(a), _) => Some(a),
                (None, b) => b,
            };
            let (mode, idempotency_key) = match extract_call_control(
                &mut args,
                spec.tier,
                resolved.dry_run_default(),
                resolved.rails_verb().is_some(),
                !command_owns_idempotency_key(spec),
            ) {
                Ok(m) => m,
                Err(e) => return Json(json!({ "jsonrpc": "2.0", "id": id, "result": tool_error(&e) })).into_response(),
            };
            // Only run Rails verb input adapters when the agent is permitted to
            // run the target command; unauthorized/read-only calls go straight
            // to `commands::run` for canonical refusal and audit recording.
            if let Some(mapping) = resolved.rails_verb()
                && allowed(&actor.0, None, spec)
            {
                args = match adapt_rails_verb_input(&state, company_id, mapping, args, matches!(mode, Mode::Preview))
                    .await
                {
                    Ok(mut adapted) => {
                        if mapping.verb == "apply_vendor_payment"
                            && !id.is_null()
                            && let Some(obj) = adapted.as_object_mut()
                        {
                            let req_id = match &id {
                                Value::String(s) => s.clone(),
                                other => other.to_string(),
                            };
                            match obj.get_mut("evidence") {
                                Some(Value::Object(ev)) => {
                                    ev.entry("request_id".to_owned()).or_insert_with(|| json!(req_id));
                                }
                                None | Some(Value::Null) => {
                                    obj.insert("evidence".into(), json!({ "request_id": req_id }));
                                }
                                _ => {}
                            }
                        }
                        adapted
                    }
                    Err(e) => {
                        return Json(json!({ "jsonrpc": "2.0", "id": id, "result": tool_error(&e) })).into_response();
                    }
                };
            }
            match crate::commands::run_with_options(
                &state,
                &actor.0,
                company_id,
                spec.name,
                args,
                mode,
                run_id,
                idempotency_key.as_deref(),
            )
            .await
            {
                Ok(v) => {
                    json!({ "content": [{ "type": "text", "text": v.to_string() }], "structuredContent": v })
                }
                Err(e) => tool_error(&e),
            }
        }
        _ => return rpc_error(id, -32601, &format!("method not found: {method}")),
    };
    Json(json!({ "jsonrpc": "2.0", "id": id, "result": result })).into_response()
}

fn rpc_error(id: Value, code: i64, message: &str) -> Response {
    Json(json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use visibooks_domain::commands::NO_INPUT;
    use visibooks_domain::permissions::Permission;
    use visibooks_domain::verb_map::VerbMode;

    const SYNTHETIC_WRITE_SPEC: CommandSpec = CommandSpec {
        name: "synthetic.write",
        summary: "Synthetic write command for dry-run default tests.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Prepare,
        input_schema: NO_INPUT,
    };

    const SYNTHETIC_DRY_RUN_VERB: VerbMapping = VerbMapping {
        verb: "synthetic_dry_run_verb",
        phase: Some(2),
        status: VerbStatus::Carried,
        command: Some("synthetic.write"),
        variant: None,
        rails_route: "POST /api/v1/books/agent/synthetic_dry_run_verb",
        rails_scope: "agent:categorize",
        mode: VerbMode::Direct,
        dry_run_default: true,
        personal: false,
    };

    #[test]
    fn dry_run_default_tool_schema_and_control_mode_honor_table_default() {
        let tool = tool_for_verb(&SYNTHETIC_WRITE_SPEC, &SYNTHETIC_DRY_RUN_VERB);
        assert_eq!(tool["name"], "synthetic_dry_run_verb");
        assert_eq!(tool["inputSchema"]["properties"]["dry_run"]["default"], true);
        assert_eq!(tool["inputSchema"]["properties"]["entity"]["type"], "string");
        assert_eq!(tool["inputSchema"]["properties"]["idempotency_key"]["type"], "string");
        assert!(tool["description"].as_str().unwrap().contains("Dry-run by default"));

        // Omitting dry_run/preview defaults to Preview mode, and entity is stripped.
        let mut args = json!({ "entity": "Acme LLC" });
        let (mode, idem) = extract_call_control(&mut args, RiskTier::Routine, true, true, true).unwrap();
        assert!(matches!(mode, Mode::Preview));
        assert_eq!(idem, None);
        assert_eq!(args, json!({}));

        // Explicit dry_run: false switches to Commit mode and extracts idempotency_key.
        let mut args = json!({ "entity": "Acme LLC", "dry_run": false, "idempotency_key": "k-123" });
        let (mode, idem) = extract_call_control(&mut args, RiskTier::Routine, true, true, true).unwrap();
        assert!(matches!(mode, Mode::Commit { confirm_token: None }));
        assert_eq!(idem.as_deref(), Some("k-123"));
        assert_eq!(args, json!({}));

        // Commands that own their own idempotency_key keep it in args untouched.
        let mut args = json!({ "idempotency_key": "adj-1" });
        let (mode, idem) = extract_call_control(&mut args, RiskTier::Routine, false, false, false).unwrap();
        assert!(matches!(mode, Mode::Commit { confirm_token: None }));
        assert_eq!(idem, None);
        assert_eq!(args, json!({ "idempotency_key": "adj-1" }));

        // Explicit preview: false also switches to Commit mode.
        let mut args = json!({ "preview": false });
        let (mode, _) = extract_call_control(&mut args, RiskTier::Routine, true, true, true).unwrap();
        assert!(matches!(mode, Mode::Commit { confirm_token: None }));

        // Conflicting preview and dry_run is rejected.
        let mut args = json!({ "preview": true, "dry_run": false });
        let err = extract_call_control(&mut args, RiskTier::Routine, true, true, true).unwrap_err();
        assert_eq!(err.code(), "invalid_input");

        // Non-boolean dry_run is rejected.
        let mut args = json!({ "dry_run": "false" });
        let err = extract_call_control(&mut args, RiskTier::Routine, true, true, true).unwrap_err();
        assert_eq!(err.code(), "invalid_input");

        // Non-string idempotency_key is rejected.
        let mut args = json!({ "idempotency_key": 42 });
        let err = extract_call_control(&mut args, RiskTier::Routine, true, true, true).unwrap_err();
        assert_eq!(err.code(), "invalid_input");
    }

    #[test]
    fn resolve_tool_rejects_payvy_verbs_with_clear_message() {
        let err = resolve_tool("list_invoice_documents").unwrap_err();
        assert!(err.contains("not carried"), "{err}");
        assert!(err.contains("Payvy"), "{err}");
    }

    #[test]
    fn tools_for_exposes_rails_verbs_without_duplicate_generated_names() {
        let agent = Actor::Agent {
            key_id: Uuid::now_v7(),
            company_id: Uuid::now_v7(),
            scopes: vec![Permission::Read, Permission::Prepare, Permission::Post],
            read_only: false,
        };
        let tools = tools_for(&agent);
        let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();

        // All 11 mapped verbs appear under their Rails names.
        for verb in [
            "list_entities",
            "get_snapshot",
            "list_pending_transactions",
            "get_account_activity",
            "categorize_transactions",
            "transfer_link",
            "propose_journal_entry",
            "propose_reversal",
            "propose_closing_entry",
            "get_close_readiness",
            "get_lineage",
            "check_invariants",
            "list_proposals",
            "issue_to_job",
            "count_inventory",
            "adjust_inventory",
        ] {
            assert!(names.contains(&verb), "expected Rails verb `{verb}` in tools/list");
        }

        // Their generated `<area>_<verb>` names are not duplicated in tools/list
        // (they remain accepted on tools/call).
        for generated in [
            "company_get",
            "report_snapshot",
            "bank_transaction_list",
            "report_account_activity",
            "proposal_create",
            "report_close_readiness",
            "ledger_lineage",
            "ledger_check_invariants",
            "proposal_list",
            "inventory_item_issue",
            "inventory_item_count",
            "inventory_item_adjust",
        ] {
            assert!(
                !names.contains(&generated),
                "mapped command `{generated}` should not duplicate its Rails verb in tools/list"
            );
            assert!(
                resolve_tool(generated).is_ok(),
                "generated name `{generated}` must still resolve on tools/call"
            );
        }

        // Unmapped agent-accessible commands still appear under their generated names.
        for unmapped in [
            "account_list",
            "report_trial_balance",
            "report_balance_sheet",
            "proposal_get",
        ] {
            assert!(names.contains(&unmapped), "unmapped command `{unmapped}` missing");
        }

        // No duplicate tool names in tools/list.
        let unique: std::collections::HashSet<&str> = names.iter().copied().collect();
        assert_eq!(unique.len(), names.len(), "duplicate tool names in tools/list");
    }
}
