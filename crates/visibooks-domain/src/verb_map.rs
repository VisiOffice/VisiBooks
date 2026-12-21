//! MCP verb map: the single table mapping the 60 legacy Rails `tools.ts` MCP
//! verbs to VisiBooks rebuild commands by phase.
//!
//! Kept separate from [`crate::commands::CommandSpec`] so adding or updating
//! commands does not require touching every command file. The MCP server reads
//! this table to advertise mapped commands under their Rails verb names while
//! still accepting generated `<area>_<verb>` names on `tools/call`.
//!
//! Pure domain data and rules: no I/O, no clock, no database.

use std::fmt::Write as _;

use serde::Serialize;

use crate::commands::RiskTier;

/// Rebuild phases that are closed: every carried verb in these phases MUST map
/// to an existing command in [`crate::commands::all`].
pub const CLOSED_PHASES: &[u8] = &[0, 1];

/// Whether a legacy Rails MCP verb is carried into VisiBooks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum VerbStatus {
    /// Carried over to VisiBooks (mapped to a command when its phase lands).
    Carried,
    /// Moved to Payvy's own MCP server; intentionally never carried here.
    NotCarriedPayvy,
}

impl VerbStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            VerbStatus::Carried => "carried",
            VerbStatus::NotCarriedPayvy => "not_carried_payvy",
        }
    }
}

/// Mutation mode from the Rails agent surface inventory (issue #38).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum VerbMode {
    /// No mutation.
    Read,
    /// Scoped deterministic command that executes directly.
    Direct,
    /// Queued as a proposal for human approval.
    Proposal,
    /// Governed by a specialized policy (AUTO_CAT/AGENT_CAT or match-existing-entry).
    Specialized,
}

impl VerbMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            VerbMode::Read => "read",
            VerbMode::Direct => "direct",
            VerbMode::Proposal => "proposal",
            VerbMode::Specialized => "specialized",
        }
    }
}

/// One row of the 60-verb MCP verb map from issue #38.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct VerbMapping {
    /// Rails MCP verb name from `visibooks-mcp/tools.ts`.
    pub verb: &'static str,
    /// Rebuild phase (`Some(0..=5)` for carried verbs, `None` for Payvy verbs).
    pub phase: Option<u8>,
    /// Whether this verb is carried over or belongs to Payvy.
    pub status: VerbStatus,
    /// Rebuild command name in [`crate::commands::all`], once implemented.
    pub command: Option<&'static str>,
    /// Disambiguator when multiple Rails verbs share one rebuild command
    /// (for example `proposal.create` with `"journal_entry"`, `"reversal"`,
    /// and `"closing_entry"`). `None` for 1-to-1 mappings.
    pub variant: Option<&'static str>,
    /// Legacy Rails HTTP method and path from issue #38.
    pub rails_route: &'static str,
    /// Legacy Rails agent key scope from issue #38.
    pub rails_scope: &'static str,
    /// Mutation mode from issue #38.
    pub mode: VerbMode,
    /// Whether the verb runs in dry-run/preview mode unless the caller
    /// explicitly opts into execution (`dry_run: false` / `preview: false`).
    pub dry_run_default: bool,
    /// Whether this verb ran in the personal owner-ledger workspace in Rails.
    pub personal: bool,
}

/// All 60 verbs from `visibooks-mcp/tools.ts`, in table order.
///
/// Summary by phase (issue #38):
/// Phase 0: 1, Phase 1: 8, Phase 2: 20, Phase 3: 8, Phase 4: 2, Phase 5: 15,
/// Not carried (Payvy): 6.
pub const VERB_MAP: &[VerbMapping] = &[
    VerbMapping {
        verb: "list_entities",
        phase: Some(0),
        status: VerbStatus::Carried,
        command: Some("company.get"),
        variant: None,
        rails_route: "GET /api/v1/books/agent/entities",
        rails_scope: "agent:read",
        mode: VerbMode::Read,
        dry_run_default: false,
        personal: false,
    },
    VerbMapping {
        verb: "get_snapshot",
        phase: Some(1),
        status: VerbStatus::Carried,
        command: Some("report.snapshot"),
        variant: None,
        rails_route: "GET /api/v1/books/agent/snapshot",
        rails_scope: "agent:read",
        mode: VerbMode::Read,
        dry_run_default: false,
        personal: false,
    },
    VerbMapping {
        verb: "list_pending_transactions",
        phase: Some(2),
        status: VerbStatus::Carried,
        command: Some("bank_transaction.list"),
        variant: None,
        rails_route: "GET /api/v1/books/agent/pending_transactions",
        rails_scope: "agent:read",
        mode: VerbMode::Read,
        dry_run_default: false,
        personal: false,
    },
    VerbMapping {
        verb: "get_business_context",
        phase: Some(5),
        status: VerbStatus::Carried,
        command: Some("business_context.get_context"),
        variant: None,
        rails_route: "GET /api/v1/books/agent/business_context",
        rails_scope: "agent:context",
        mode: VerbMode::Read,
        dry_run_default: false,
        personal: false,
    },
    VerbMapping {
        verb: "ask_owner",
        phase: Some(5),
        status: VerbStatus::Carried,
        command: Some("business_context.ask"),
        variant: None,
        rails_route: "POST /api/v1/books/agent/ask_owner",
        rails_scope: "agent:context",
        mode: VerbMode::Direct,
        dry_run_default: false,
        personal: false,
    },
    VerbMapping {
        verb: "record_owner_decision",
        phase: Some(5),
        status: VerbStatus::Carried,
        command: Some("business_context.record_decision"),
        variant: None,
        rails_route: "POST /api/v1/books/agent/record_owner_decision",
        rails_scope: "agent:context",
        mode: VerbMode::Direct,
        dry_run_default: false,
        personal: false,
    },
    VerbMapping {
        verb: "list_invoice_documents",
        phase: None,
        status: VerbStatus::NotCarriedPayvy,
        command: None,
        variant: None,
        rails_route: "GET /api/v1/books/agent/invoice_documents",
        rails_scope: "agent:read",
        mode: VerbMode::Read,
        dry_run_default: false,
        personal: false,
    },
    VerbMapping {
        verb: "allocate_invoice_document",
        phase: None,
        status: VerbStatus::NotCarriedPayvy,
        command: None,
        variant: None,
        rails_route: "POST /api/v1/books/agent/allocate_invoice_document",
        rails_scope: "agent:allocate",
        mode: VerbMode::Direct,
        dry_run_default: false,
        personal: false,
    },
    VerbMapping {
        verb: "get_account_activity",
        phase: Some(1),
        status: VerbStatus::Carried,
        command: Some("report.account_activity"),
        variant: None,
        rails_route: "GET /api/v1/books/agent/account_activity",
        rails_scope: "agent:read",
        mode: VerbMode::Read,
        dry_run_default: false,
        personal: false,
    },
    VerbMapping {
        verb: "categorize_transactions",
        phase: Some(2),
        status: VerbStatus::Carried,
        command: Some("proposal.create"),
        variant: Some("categorization"),
        rails_route: "POST /api/v1/books/agent/categorize_transactions",
        rails_scope: "agent:categorize",
        mode: VerbMode::Specialized,
        dry_run_default: true,
        personal: false,
    },
    VerbMapping {
        verb: "propose_automation",
        phase: Some(2),
        status: VerbStatus::Carried,
        command: Some("proposal.create"),
        variant: Some("automation"),
        rails_route: "POST /api/v1/books/agent/propose_automation",
        rails_scope: "agent:categorize",
        mode: VerbMode::Proposal,
        dry_run_default: false,
        personal: false,
    },
    VerbMapping {
        verb: "create_item",
        phase: Some(5),
        status: VerbStatus::Carried,
        command: Some("inventory_item.create"),
        variant: None,
        rails_route: "POST /api/v1/books/agent/create_item",
        rails_scope: "agent:configure",
        mode: VerbMode::Direct,
        dry_run_default: false,
        personal: false,
    },
    VerbMapping {
        verb: "get_inventory_on_hand",
        phase: Some(5),
        status: VerbStatus::Carried,
        command: Some("inventory_item.on_hand"),
        variant: None,
        rails_route: "GET /api/v1/books/agent/inventory_on_hand",
        rails_scope: "agent:read",
        mode: VerbMode::Read,
        dry_run_default: false,
        personal: false,
    },
    VerbMapping {
        verb: "issue_to_job",
        phase: Some(5),
        status: VerbStatus::Carried,
        command: Some("inventory_item.issue"),
        variant: None,
        rails_route: "POST /api/v1/books/agent/issue_to_job",
        rails_scope: "agent:journal",
        mode: VerbMode::Direct,
        dry_run_default: true,
        personal: false,
    },
    VerbMapping {
        verb: "count_inventory",
        phase: Some(5),
        status: VerbStatus::Carried,
        command: Some("inventory_item.count"),
        variant: None,
        rails_route: "POST /api/v1/books/agent/count_inventory",
        rails_scope: "agent:journal",
        mode: VerbMode::Direct,
        dry_run_default: true,
        personal: false,
    },
    VerbMapping {
        verb: "adjust_inventory",
        phase: Some(5),
        status: VerbStatus::Carried,
        command: Some("inventory_item.adjust"),
        variant: None,
        rails_route: "POST /api/v1/books/agent/adjust_inventory",
        rails_scope: "agent:journal",
        mode: VerbMode::Direct,
        dry_run_default: true,
        personal: false,
    },
    VerbMapping {
        verb: "get_clearing_candidates",
        phase: Some(2),
        status: VerbStatus::Carried,
        command: Some("clearing.candidates"),
        variant: None,
        rails_route: "GET /api/v1/books/agent/clearing_candidates",
        rails_scope: "agent:read",
        mode: VerbMode::Read,
        dry_run_default: false,
        personal: false,
    },
    VerbMapping {
        verb: "settle_clearing",
        phase: Some(2),
        status: VerbStatus::Carried,
        command: Some("clearing.settle"),
        variant: None,
        rails_route: "POST /api/v1/books/agent/settle_clearing",
        rails_scope: "agent:journal",
        mode: VerbMode::Direct,
        dry_run_default: false,
        personal: false,
    },
    VerbMapping {
        verb: "get_match_candidates",
        phase: Some(2),
        status: VerbStatus::Carried,
        command: Some("bank_transaction.match_candidates"),
        variant: None,
        rails_route: "GET /api/v1/books/agent/match_candidates",
        rails_scope: "agent:read",
        mode: VerbMode::Read,
        dry_run_default: false,
        personal: false,
    },
    VerbMapping {
        verb: "match_transaction",
        phase: Some(2),
        status: VerbStatus::Carried,
        command: Some("bank_transaction.match"),
        variant: None,
        rails_route: "POST /api/v1/books/agent/match_transaction",
        rails_scope: "agent:categorize",
        mode: VerbMode::Specialized,
        dry_run_default: false,
        personal: false,
    },
    VerbMapping {
        verb: "transfer_link",
        phase: Some(2),
        status: VerbStatus::Carried,
        command: Some("proposal.create"),
        variant: Some("transfer_link"),
        rails_route: "POST /api/v1/books/agent/transfer_link",
        rails_scope: "agent:categorize",
        mode: VerbMode::Direct,
        dry_run_default: true,
        personal: false,
    },
    VerbMapping {
        verb: "propose_journal_entry",
        phase: Some(1),
        status: VerbStatus::Carried,
        command: Some("proposal.create"),
        variant: Some("journal_entry"),
        rails_route: "POST /api/v1/books/agent/propose_journal_entry",
        rails_scope: "agent:journal",
        mode: VerbMode::Proposal,
        dry_run_default: false,
        personal: false,
    },
    VerbMapping {
        verb: "propose_reversal",
        phase: Some(1),
        status: VerbStatus::Carried,
        command: Some("proposal.create"),
        variant: Some("reversal"),
        rails_route: "POST /api/v1/books/agent/propose_reversal",
        rails_scope: "agent:journal",
        mode: VerbMode::Proposal,
        dry_run_default: false,
        personal: false,
    },
    VerbMapping {
        verb: "propose_closing_entry",
        phase: Some(1),
        status: VerbStatus::Carried,
        command: Some("proposal.create"),
        variant: Some("closing_entry"),
        rails_route: "POST /api/v1/books/agent/propose_closing_entry",
        rails_scope: "agent:journal",
        mode: VerbMode::Proposal,
        dry_run_default: false,
        personal: false,
    },
    VerbMapping {
        verb: "get_close_readiness",
        phase: Some(1),
        status: VerbStatus::Carried,
        command: Some("report.close_readiness"),
        variant: None,
        rails_route: "GET /api/v1/books/agent/close_readiness",
        rails_scope: "agent:read",
        mode: VerbMode::Read,
        dry_run_default: false,
        personal: false,
    },
    VerbMapping {
        verb: "get_reconciliation_status",
        phase: Some(2),
        status: VerbStatus::Carried,
        command: Some("reconciliation.status"),
        variant: None,
        rails_route: "GET /api/v1/books/agent/reconciliation_status",
        rails_scope: "agent:read",
        mode: VerbMode::Read,
        dry_run_default: false,
        personal: false,
    },
    VerbMapping {
        verb: "get_lineage",
        phase: Some(1),
        status: VerbStatus::Carried,
        command: Some("ledger.lineage"),
        variant: None,
        rails_route: "GET /api/v1/books/agent/lineage",
        rails_scope: "agent:read",
        mode: VerbMode::Read,
        dry_run_default: false,
        personal: false,
    },
    VerbMapping {
        verb: "import_transactions",
        phase: Some(2),
        status: VerbStatus::Carried,
        command: None,
        variant: None,
        rails_route: "POST /api/v1/books/agent/import_transactions",
        rails_scope: "agent:import",
        mode: VerbMode::Direct,
        dry_run_default: false,
        personal: false,
    },
    VerbMapping {
        verb: "dedupe_feeds",
        phase: Some(2),
        status: VerbStatus::Carried,
        command: None,
        variant: None,
        rails_route: "POST /api/v1/books/agent/dedupe_feeds",
        rails_scope: "agent:import",
        mode: VerbMode::Direct,
        dry_run_default: true,
        personal: false,
    },
    VerbMapping {
        verb: "ignore_pre_ledger",
        phase: Some(2),
        status: VerbStatus::Carried,
        command: None,
        variant: None,
        rails_route: "POST /api/v1/books/agent/ignore_pre_ledger",
        rails_scope: "agent:import",
        mode: VerbMode::Direct,
        dry_run_default: true,
        personal: false,
    },
    VerbMapping {
        verb: "check_invariants",
        phase: Some(1),
        status: VerbStatus::Carried,
        command: Some("ledger.check_invariants"),
        variant: None,
        rails_route: "GET /api/v1/books/agent/check_invariants",
        rails_scope: "agent:read",
        mode: VerbMode::Read,
        dry_run_default: false,
        personal: false,
    },
    VerbMapping {
        verb: "apply_vendor_payment",
        phase: Some(4),
        status: VerbStatus::Carried,
        command: Some("vendor_payment.apply"),
        variant: None,
        rails_route: "POST /api/v1/books/agent/apply_vendor_payment",
        rails_scope: "agent:settle",
        mode: VerbMode::Direct,
        dry_run_default: true,
        personal: false,
    },
    VerbMapping {
        verb: "list_customer_invoices",
        phase: Some(3),
        status: VerbStatus::Carried,
        command: Some("invoice.list"),
        variant: None,
        rails_route: "GET /api/v1/books/agent/customer_invoices",
        rails_scope: "agent:read",
        mode: VerbMode::Read,
        dry_run_default: false,
        personal: false,
    },
    VerbMapping {
        verb: "get_contact_statement",
        phase: Some(3),
        status: VerbStatus::Carried,
        command: Some("report.contact_statement"),
        variant: None,
        rails_route: "GET /api/v1/books/agent/contact_statement",
        rails_scope: "agent:read",
        mode: VerbMode::Read,
        dry_run_default: false,
        personal: false,
    },
    VerbMapping {
        verb: "send_contact_statement",
        phase: Some(3),
        status: VerbStatus::Carried,
        command: Some("contact_statement.send"),
        variant: None,
        rails_route: "POST /api/v1/books/agent/send_contact_statement",
        rails_scope: "agent:settle",
        mode: VerbMode::Direct,
        dry_run_default: true,
        personal: false,
    },
    VerbMapping {
        verb: "post_invoice",
        phase: Some(3),
        status: VerbStatus::Carried,
        command: Some("proposal.create"),
        variant: Some("invoice_post"),
        rails_route: "POST /api/v1/books/agent/post_invoice",
        rails_scope: "agent:journal",
        mode: VerbMode::Direct,
        dry_run_default: true,
        personal: false,
    },
    VerbMapping {
        verb: "apply_customer_payment",
        phase: Some(3),
        status: VerbStatus::Carried,
        command: Some("payment.apply"),
        variant: None,
        rails_route: "POST /api/v1/books/agent/apply_customer_payment",
        rails_scope: "agent:settle",
        mode: VerbMode::Direct,
        dry_run_default: true,
        personal: false,
    },
    VerbMapping {
        verb: "get_ar_aging",
        phase: Some(3),
        status: VerbStatus::Carried,
        command: Some("report.ar_aging"),
        variant: None,
        rails_route: "GET /api/v1/books/agent/ar_aging",
        rails_scope: "agent:read",
        mode: VerbMode::Read,
        dry_run_default: false,
        personal: false,
    },
    VerbMapping {
        verb: "propose_vendor_workflow",
        phase: None,
        status: VerbStatus::NotCarriedPayvy,
        command: None,
        variant: None,
        rails_route: "POST /api/v1/books/agent/propose_vendor_workflow",
        rails_scope: "agent:configure",
        mode: VerbMode::Proposal,
        dry_run_default: false,
        personal: false,
    },
    VerbMapping {
        verb: "approve_bill_for_payment",
        phase: None,
        status: VerbStatus::NotCarriedPayvy,
        command: None,
        variant: None,
        rails_route: "POST /api/v1/books/agent/approve_bill_for_payment",
        rails_scope: "agent:settle",
        mode: VerbMode::Direct,
        dry_run_default: true,
        personal: false,
    },
    VerbMapping {
        verb: "attach_feed",
        phase: Some(2),
        status: VerbStatus::Carried,
        command: None,
        variant: None,
        rails_route: "POST /api/v1/books/agent/attach_feed",
        rails_scope: "agent:import",
        mode: VerbMode::Direct,
        dry_run_default: true,
        personal: false,
    },
    VerbMapping {
        verb: "convert_invoice_document",
        phase: None,
        status: VerbStatus::NotCarriedPayvy,
        command: None,
        variant: None,
        rails_route: "POST /api/v1/books/agent/convert_invoice_document",
        rails_scope: "agent:allocate",
        mode: VerbMode::Direct,
        dry_run_default: true,
        personal: false,
    },
    VerbMapping {
        verb: "review_document",
        phase: None,
        status: VerbStatus::NotCarriedPayvy,
        command: None,
        variant: None,
        rails_route: "POST /api/v1/books/agent/review_document",
        rails_scope: "agent:allocate",
        mode: VerbMode::Direct,
        dry_run_default: true,
        personal: false,
    },
    VerbMapping {
        verb: "list_proposals",
        phase: Some(5),
        status: VerbStatus::Carried,
        command: Some("proposal.list"),
        variant: None,
        rails_route: "GET /api/v1/books/agent/proposals",
        rails_scope: "agent:read",
        mode: VerbMode::Read,
        dry_run_default: false,
        personal: false,
    },
    VerbMapping {
        verb: "get_agent_activity",
        phase: Some(5),
        status: VerbStatus::Carried,
        command: None,
        variant: None,
        rails_route: "GET /api/v1/books/agent/activity",
        rails_scope: "agent:read",
        mode: VerbMode::Read,
        dry_run_default: false,
        personal: false,
    },
    VerbMapping {
        verb: "list_loans",
        phase: Some(5),
        status: VerbStatus::Carried,
        command: Some("loan.list"),
        variant: None,
        rails_route: "GET /api/v1/books/agent/loans",
        rails_scope: "agent:read",
        mode: VerbMode::Read,
        dry_run_default: false,
        personal: false,
    },
    VerbMapping {
        verb: "get_vendor",
        phase: Some(4),
        status: VerbStatus::Carried,
        command: Some("vendor.get"),
        variant: None,
        rails_route: "GET /api/v1/books/agent/vendor",
        rails_scope: "agent:read",
        mode: VerbMode::Read,
        dry_run_default: false,
        personal: false,
    },
    VerbMapping {
        verb: "find_contacts",
        phase: Some(3),
        status: VerbStatus::Carried,
        command: Some("contact.duplicates"),
        variant: None,
        rails_route: "GET /api/v1/books/agent/contacts",
        rails_scope: "agent:read",
        mode: VerbMode::Read,
        dry_run_default: false,
        personal: false,
    },
    VerbMapping {
        verb: "merge_contacts",
        phase: Some(3),
        status: VerbStatus::Carried,
        command: Some("contact.merge"),
        variant: None,
        rails_route: "POST /api/v1/books/agent/merge_contacts",
        rails_scope: "agent:configure",
        mode: VerbMode::Direct,
        dry_run_default: true,
        personal: false,
    },
    VerbMapping {
        verb: "acknowledge_transactions",
        phase: Some(2),
        status: VerbStatus::Carried,
        command: Some("bank_transaction.acknowledge_provider"),
        variant: None,
        rails_route: "POST /api/v1/books/agent/acknowledge_transactions",
        rails_scope: "agent:categorize",
        mode: VerbMode::Direct,
        dry_run_default: true,
        personal: false,
    },
    VerbMapping {
        verb: "get_loan",
        phase: Some(5),
        status: VerbStatus::Carried,
        command: Some("loan.get"),
        variant: None,
        rails_route: "GET /api/v1/books/agent/loan",
        rails_scope: "agent:read",
        mode: VerbMode::Read,
        dry_run_default: false,
        personal: false,
    },
    VerbMapping {
        verb: "scan_loan_payments",
        phase: Some(5),
        status: VerbStatus::Carried,
        command: Some("loan.scan_payments"),
        variant: None,
        rails_route: "POST /api/v1/books/agent/scan_loan_payments",
        rails_scope: "agent:categorize",
        mode: VerbMode::Direct,
        dry_run_default: true,
        personal: false,
    },
    VerbMapping {
        verb: "record_loan_payment",
        phase: Some(5),
        status: VerbStatus::Carried,
        command: Some("loan.record_payment"),
        variant: None,
        rails_route: "POST /api/v1/books/agent/record_loan_payment",
        rails_scope: "agent:categorize",
        mode: VerbMode::Direct,
        dry_run_default: true,
        personal: false,
    },
    VerbMapping {
        verb: "list_owner_inbox",
        phase: Some(2),
        status: VerbStatus::Carried,
        command: None,
        variant: None,
        rails_route: "GET /api/books/owner_ledger/inbox",
        rails_scope: "agent:read",
        mode: VerbMode::Read,
        dry_run_default: false,
        personal: true,
    },
    VerbMapping {
        verb: "get_entity_balances",
        phase: Some(5),
        status: VerbStatus::Carried,
        command: None,
        variant: None,
        rails_route: "GET /api/books/owner_ledger/entity_balances",
        rails_scope: "agent:read",
        mode: VerbMode::Read,
        dry_run_default: false,
        personal: true,
    },
    VerbMapping {
        verb: "get_owner_suggestion",
        phase: Some(2),
        status: VerbStatus::Carried,
        command: None,
        variant: None,
        rails_route: "GET /api/books/transactions/:id/owner_suggestion",
        rails_scope: "agent:read",
        mode: VerbMode::Read,
        dry_run_default: false,
        personal: true,
    },
    VerbMapping {
        verb: "allocate_transaction",
        phase: Some(2),
        status: VerbStatus::Carried,
        command: None,
        variant: None,
        rails_route: "POST /api/books/transactions/:id/allocate",
        rails_scope: "agent:allocate",
        mode: VerbMode::Direct,
        dry_run_default: false,
        personal: true,
    },
    VerbMapping {
        verb: "bulk_allocate_transactions",
        phase: Some(2),
        status: VerbStatus::Carried,
        command: None,
        variant: None,
        rails_route: "POST /api/books/transactions/bulk_allocate",
        rails_scope: "agent:allocate",
        mode: VerbMode::Direct,
        dry_run_default: false,
        personal: true,
    },
    VerbMapping {
        verb: "unresolve_transaction",
        phase: Some(2),
        status: VerbStatus::Carried,
        command: None,
        variant: None,
        rails_route: "POST /api/books/transactions/:id/unresolve",
        rails_scope: "agent:allocate",
        mode: VerbMode::Direct,
        dry_run_default: false,
        personal: true,
    },
    VerbMapping {
        verb: "reconcile_stripe_feed",
        phase: Some(2),
        status: VerbStatus::Carried,
        command: None,
        variant: None,
        rails_route: "POST /api/v1/books/agent/reconcile_stripe_feed",
        rails_scope: "agent:categorize",
        mode: VerbMode::Direct,
        dry_run_default: false,
        personal: false,
    },
    VerbMapping {
        verb: "draft_reconciliation",
        phase: Some(2),
        status: VerbStatus::Carried,
        command: Some("reconciliation.draft"),
        variant: None,
        rails_route: "POST /api/v1/books/agent/draft_reconciliation",
        rails_scope: "agent:categorize",
        mode: VerbMode::Direct,
        dry_run_default: true,
        personal: false,
    },
];

pub fn all() -> &'static [VerbMapping] {
    VERB_MAP
}

pub fn find_by_verb(verb: &str) -> Option<&'static VerbMapping> {
    VERB_MAP.iter().find(|m| m.verb == verb)
}

pub fn for_command(command: &str) -> impl Iterator<Item = &'static VerbMapping> {
    VERB_MAP.iter().filter(move |m| m.command == Some(command))
}

pub fn is_closed_phase(phase: u8) -> bool {
    CLOSED_PHASES.contains(&phase)
}

/// Resolves whether an MCP `tools/call` runs in preview (dry-run) mode.
///
/// - Read commands never mutate and always return `Ok(false)` unless `preview`
///   and `dry_run` are both provided with conflicting booleans.
/// - Mutating commands honor explicit `preview` or `dry_run` (refusing when
///   both are passed with conflicting values), falling back to the verb's
///   `dry_run_default`.
pub fn resolve_preview_mode(
    tier: RiskTier,
    dry_run_default: bool,
    preview: Option<bool>,
    dry_run: Option<bool>,
) -> Result<bool, &'static str> {
    if let (Some(p), Some(d)) = (preview, dry_run)
        && p != d
    {
        return Err("preview and dry_run cannot disagree; pass only one or matching booleans");
    }
    if tier == RiskTier::Read {
        return Ok(false);
    }
    Ok(preview.or(dry_run).unwrap_or(dry_run_default))
}

/// Renders the Markdown documentation table (`docs/mcp-verbs.md`) directly from
/// [`VERB_MAP`].
pub fn render_markdown() -> String {
    let mut out = String::with_capacity(8192);
    out.push_str("<!-- Generated from crates/visibooks-domain/src/verb_map.rs. Do not edit by hand. -->\n");
    out.push_str(
        "<!-- Regenerate with: cargo run -p visibooks-domain --example gen_mcp_verbs > docs/mcp-verbs.md -->\n\n",
    );
    out.push_str("# MCP Verb Map\n\n");
    out.push_str(
        "Every legacy Rails `tools.ts` MCP verb mapped to its VisiBooks rebuild command by phase (issue #38).\n\n",
    );
    out.push_str("## MCP conventions\n\n");
    out.push_str(
        "- **Tool names:** `tools/list` advertises every mapped command under its Rails verb name (for example `get_snapshot`). `tools/call` accepts both the Rails verb name and the generated `<area>_<verb>` command name (for example `report_snapshot`). Commands not in this table continue to appear under their generated `<area>_<verb>` name.\n",
    );
    out.push_str(
        "- **`entity` argument:** In Rails, API keys could span multiple entities, so every tool accepted an `entity` parameter. In VisiBooks, every agent key is scoped to a single company; the MCP server accepts and ignores `entity` on mapped Rails verbs.\n",
    );
    out.push_str(
        "- **Dry-run defaults:** Mutating verbs marked `yes` under **Dry run default** run in preview mode when neither `dry_run` nor `preview` is passed. Pass `dry_run: false` (or `preview: false`) to execute.\n",
    );
    out.push_str(
        "- **Adapted inputs:** `propose_journal_entry`, `propose_reversal`, `propose_closing_entry`, `categorize_transactions`, `propose_automation`, `transfer_link`, and `post_invoice` adapt their flat Rails inputs into `proposal.create` (`journal_entry`, `reversal`, `closing_entry`, `categorization`, `automation`, `transfer_link`, and `invoice_post` kinds). `get_close_readiness` requires `period_id` because close readiness is evaluated per accounting period in the rebuild.\n\n",
    );

    out.push_str("## Phase summary\n\n");
    out.push_str("| Phase | Verbs | Mapped | Closed |\n");
    out.push_str("|---|---:|---:|---|\n");
    let mut total_verbs = 0usize;
    let mut total_mapped = 0usize;
    for phase in 0..=5u8 {
        let count = VERB_MAP
            .iter()
            .filter(|m| m.status == VerbStatus::Carried && m.phase == Some(phase))
            .count();
        let mapped = VERB_MAP
            .iter()
            .filter(|m| m.status == VerbStatus::Carried && m.phase == Some(phase) && m.command.is_some())
            .count();
        let closed = if is_closed_phase(phase) { "yes" } else { "no" };
        let _ = writeln!(out, "| Phase {phase} | {count} | {mapped} | {closed} |");
        total_verbs += count;
        total_mapped += mapped;
    }
    let payvy_count = VERB_MAP
        .iter()
        .filter(|m| m.status == VerbStatus::NotCarriedPayvy)
        .count();
    let _ = writeln!(out, "| Not carried (Payvy) | {payvy_count} | 0 | n/a |");
    total_verbs += payvy_count;
    let _ = writeln!(out, "| **Total** | **{total_verbs}** | **{total_mapped}** | |\n");

    out.push_str("## Verb table\n\n");
    out.push_str("| Verb | Phase | Status | Rebuild command | Mode | Dry run default | Rails scope | Rails route |\n");
    out.push_str("|---|---|---|---|---|---|---|---|\n");
    for m in VERB_MAP {
        let phase_cell = match m.phase {
            Some(p) => format!("{p}"),
            None => "Not carried (Payvy)".to_owned(),
        };
        let cmd_cell = match (m.command, m.variant) {
            (Some(cmd), Some(var)) => format!("`{cmd}` (`{var}`)"),
            (Some(cmd), None) => format!("`{cmd}`"),
            (None, _) => "—".to_owned(),
        };
        let dry_run_cell = if m.dry_run_default { "yes" } else { "" };
        let route_cell = if m.personal {
            format!("`{}` (personal ledger)", m.rails_route)
        } else {
            format!("`{}`", m.rails_route)
        };
        let _ = writeln!(
            out,
            "| `{}` | {} | `{}` | {} | `{}` | {} | `{}` | {} |",
            m.verb,
            phase_cell,
            m.status.as_str(),
            cmd_cell,
            m.mode.as_str(),
            dry_run_cell,
            m.rails_scope,
            route_cell,
        );
    }

    out
}

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, HashSet};
    use std::path::Path;

    use proptest::prelude::*;

    use super::*;
    use crate::commands;
    use crate::permissions::{self, Permission};

    #[test]
    fn verb_map_matches_issue_38_inventory_counts() {
        assert_eq!(
            VERB_MAP.len(),
            61,
            "issue #38 inventories 60 tools.ts verbs + draft_reconciliation from #60"
        );

        let count_phase = |p: u8| {
            VERB_MAP
                .iter()
                .filter(|m| m.status == VerbStatus::Carried && m.phase == Some(p))
                .count()
        };
        assert_eq!(count_phase(0), 1);
        assert_eq!(count_phase(1), 8);
        assert_eq!(count_phase(2), 21);
        assert_eq!(count_phase(3), 8);
        assert_eq!(count_phase(4), 2);
        assert_eq!(count_phase(5), 15);

        let payvy = VERB_MAP
            .iter()
            .filter(|m| m.status == VerbStatus::NotCarriedPayvy)
            .count();
        assert_eq!(payvy, 6);

        let personal = VERB_MAP.iter().filter(|m| m.personal).count();
        assert_eq!(personal, 6, "six owner-ledger verbs run in the personal workspace");

        for m in VERB_MAP {
            assert!(!m.verb.is_empty());
            assert!(
                m.verb
                    .chars()
                    .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_'),
                "verb {} must be lowercase snake_case",
                m.verb
            );
            match m.status {
                VerbStatus::Carried => {
                    let p = m
                        .phase
                        .unwrap_or_else(|| panic!("carried verb {} must have a phase", m.verb));
                    assert!(p <= 5, "verb {} has invalid phase {p}", m.verb);
                }
                VerbStatus::NotCarriedPayvy => {
                    assert!(m.phase.is_none(), "Payvy verb {} must have phase None", m.verb);
                    assert!(m.command.is_none(), "Payvy verb {} must have command None", m.verb);
                }
            }
            if m.mode == VerbMode::Read {
                assert!(!m.dry_run_default, "read verb {} cannot default to dry_run", m.verb);
            }
        }
    }

    #[test]
    fn every_closed_phase_verb_maps_to_an_existing_registry_command() {
        for m in VERB_MAP {
            if m.status == VerbStatus::Carried && m.phase.is_some_and(is_closed_phase) {
                let cmd = m.command.unwrap_or_else(|| {
                    panic!(
                        "carried verb `{}` in closed phase {:?} has no rebuild command",
                        m.verb, m.phase
                    )
                });
                assert!(
                    commands::find(cmd).is_some(),
                    "verb `{}` maps to unknown command `{cmd}`",
                    m.verb
                );
            }
        }
    }

    #[test]
    fn every_mapped_command_exists_and_is_agent_callable() {
        for m in VERB_MAP {
            let Some(cmd) = m.command else {
                continue;
            };
            let spec =
                commands::find(cmd).unwrap_or_else(|| panic!("verb `{}` maps to non-existent command `{cmd}`", m.verb));
            assert!(
                !spec.person_only,
                "verb `{}` maps to person_only command `{cmd}`",
                m.verb
            );
            assert!(
                permissions::is_agent_scope(spec.permission),
                "verb `{}` maps to command `{cmd}` requiring non-agent permission {:?}",
                m.verb,
                spec.permission
            );
            if m.mode == VerbMode::Read {
                assert_eq!(
                    spec.tier,
                    RiskTier::Read,
                    "read verb `{}` must map to a Read-tier command, got {:?}",
                    m.verb,
                    spec.tier
                );
                assert_eq!(
                    spec.permission,
                    Permission::Read,
                    "read verb `{}` must require Permission::Read",
                    m.verb
                );
            } else {
                assert_ne!(
                    spec.tier,
                    RiskTier::Read,
                    "mutating verb `{}` cannot map to a Read-tier command",
                    m.verb
                );
            }
        }
    }

    #[test]
    fn no_two_verbs_map_ambiguously() {
        let mut seen_verbs: HashSet<&str> = HashSet::new();
        let mut by_command: HashMap<&str, Vec<&VerbMapping>> = HashMap::new();
        let mut seen_pairs: HashSet<(&str, Option<&str>)> = HashSet::new();

        for m in VERB_MAP {
            assert!(seen_verbs.insert(m.verb), "duplicate verb `{}` in VERB_MAP", m.verb);
            if let Some(cmd) = m.command {
                assert!(
                    seen_pairs.insert((cmd, m.variant)),
                    "ambiguous mapping: multiple verbs map to ({cmd}, {:?})",
                    m.variant
                );
                by_command.entry(cmd).or_default().push(m);
            } else {
                assert!(
                    m.variant.is_none(),
                    "unmapped verb `{}` should not carry a variant",
                    m.verb
                );
            }
        }

        // If a command is shared by multiple verbs, every one of them must
        // carry a non-empty disambiguating variant (never mixing None + Some).
        for (cmd, rows) in by_command {
            if rows.len() > 1 {
                for r in rows {
                    let v = r.variant.unwrap_or_else(|| {
                        panic!(
                            "command `{cmd}` is mapped by multiple verbs; `{}` must specify a variant",
                            r.verb
                        )
                    });
                    assert!(!v.is_empty(), "empty variant for verb `{}`", r.verb);
                }
            }
        }

        // No Rails verb name may collide with the generated `<area>_<verb>` name
        // of a different registry command.
        for spec in commands::all() {
            let generated = spec.name.replace('.', "_");
            if let Some(m) = find_by_verb(&generated) {
                assert_eq!(
                    m.command,
                    Some(spec.name),
                    "Rails verb `{}` collides with generated tool name of `{}`",
                    m.verb,
                    spec.name
                );
            }
        }
    }

    #[test]
    fn resolve_preview_mode_honors_dry_run_default_and_overrides() {
        // Non-read command with dry_run_default = true defaults to preview.
        assert_eq!(resolve_preview_mode(RiskTier::Routine, true, None, None), Ok(true));
        assert_eq!(
            resolve_preview_mode(RiskTier::Routine, true, None, Some(false)),
            Ok(false)
        );
        assert_eq!(
            resolve_preview_mode(RiskTier::Routine, true, Some(false), None),
            Ok(false)
        );
        assert_eq!(
            resolve_preview_mode(RiskTier::Routine, true, Some(true), Some(true)),
            Ok(true)
        );
        assert_eq!(resolve_preview_mode(RiskTier::Confirmed, true, None, None), Ok(true));

        // Non-read command with dry_run_default = false defaults to commit.
        assert_eq!(resolve_preview_mode(RiskTier::Routine, false, None, None), Ok(false));
        assert_eq!(
            resolve_preview_mode(RiskTier::Routine, false, None, Some(true)),
            Ok(true)
        );
        assert_eq!(
            resolve_preview_mode(RiskTier::Routine, false, Some(true), None),
            Ok(true)
        );

        // Conflicting preview and dry_run are rejected.
        assert!(resolve_preview_mode(RiskTier::Routine, true, Some(true), Some(false)).is_err());
        assert!(resolve_preview_mode(RiskTier::Routine, false, Some(false), Some(true)).is_err());
        assert!(resolve_preview_mode(RiskTier::Read, false, Some(true), Some(false)).is_err());

        // Read commands never enter preview mode.
        assert_eq!(resolve_preview_mode(RiskTier::Read, false, None, None), Ok(false));
        assert_eq!(resolve_preview_mode(RiskTier::Read, false, Some(true), None), Ok(false));
    }

    proptest! {
        #[test]
        fn preview_mode_resolution_matches_contract(
            tier_idx in 0u8..3,
            dry_run_default in any::<bool>(),
            preview in prop::option::of(any::<bool>()),
            dry_run in prop::option::of(any::<bool>()),
        ) {
            let tier = match tier_idx {
                0 => RiskTier::Read,
                1 => RiskTier::Routine,
                _ => RiskTier::Confirmed,
            };
            let res = resolve_preview_mode(tier, dry_run_default, preview, dry_run);
            if let (Some(p), Some(d)) = (preview, dry_run)
                && p != d
            {
                prop_assert!(res.is_err());
            } else if tier == RiskTier::Read {
                prop_assert_eq!(res, Ok(false));
            } else {
                let expected = preview.or(dry_run).unwrap_or(dry_run_default);
                prop_assert_eq!(res, Ok(expected));
            }
        }
    }

    #[test]
    fn mcp_verbs_doc_is_up_to_date() {
        let doc_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/mcp-verbs.md");
        let expected = render_markdown();
        if std::env::var_os("UPDATE_DOCS").is_some() {
            std::fs::write(&doc_path, &expected)
                .unwrap_or_else(|e| panic!("failed to write {}: {e}", doc_path.display()));
            return;
        }
        let actual = std::fs::read_to_string(&doc_path).unwrap_or_else(|e| {
            panic!(
                "missing or unreadable {}: {e}\nGenerate it with: cargo run -p visibooks-domain --example gen_mcp_verbs > docs/mcp-verbs.md",
                doc_path.display()
            )
        });
        assert_eq!(
            actual, expected,
            "docs/mcp-verbs.md is stale. Regenerate it with:\n  cargo run -p visibooks-domain --example gen_mcp_verbs > docs/mcp-verbs.md"
        );
    }
}
