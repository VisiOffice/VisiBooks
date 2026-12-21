<!-- Generated from crates/visibooks-domain/src/verb_map.rs. Do not edit by hand. -->
<!-- Regenerate with: cargo run -p visibooks-domain --example gen_mcp_verbs > docs/mcp-verbs.md -->

# MCP Verb Map

Every legacy Rails `tools.ts` MCP verb mapped to its VisiBooks rebuild command by phase (issue #38).

## MCP conventions

- **Tool names:** `tools/list` advertises every mapped command under its Rails verb name (for example `get_snapshot`). `tools/call` accepts both the Rails verb name and the generated `<area>_<verb>` command name (for example `report_snapshot`). Commands not in this table continue to appear under their generated `<area>_<verb>` name.
- **`entity` argument:** In Rails, API keys could span multiple entities, so every tool accepted an `entity` parameter. In VisiBooks, every agent key is scoped to a single company; the MCP server accepts and ignores `entity` on mapped Rails verbs.
- **Dry-run defaults:** Mutating verbs marked `yes` under **Dry run default** run in preview mode when neither `dry_run` nor `preview` is passed. Pass `dry_run: false` (or `preview: false`) to execute.
- **Adapted inputs:** `propose_journal_entry`, `propose_reversal`, `propose_closing_entry`, `categorize_transactions`, `propose_automation`, `transfer_link`, and `post_invoice` adapt their flat Rails inputs into `proposal.create` (`journal_entry`, `reversal`, `closing_entry`, `categorization`, `automation`, `transfer_link`, and `invoice_post` kinds). `get_close_readiness` requires `period_id` because close readiness is evaluated per accounting period in the rebuild.

## Phase summary

| Phase | Verbs | Mapped | Closed |
|---|---:|---:|---|
| Phase 0 | 1 | 1 | yes |
| Phase 1 | 8 | 8 | yes |
| Phase 2 | 21 | 11 | no |
| Phase 3 | 8 | 8 | no |
| Phase 4 | 2 | 2 | no |
| Phase 5 | 15 | 13 | no |
| Not carried (Payvy) | 6 | 0 | n/a |
| **Total** | **61** | **43** | |

## Verb table

| Verb | Phase | Status | Rebuild command | Mode | Dry run default | Rails scope | Rails route |
|---|---|---|---|---|---|---|---|
| `list_entities` | 0 | `carried` | `company.get` | `read` |  | `agent:read` | `GET /api/v1/books/agent/entities` |
| `get_snapshot` | 1 | `carried` | `report.snapshot` | `read` |  | `agent:read` | `GET /api/v1/books/agent/snapshot` |
| `list_pending_transactions` | 2 | `carried` | `bank_transaction.list` | `read` |  | `agent:read` | `GET /api/v1/books/agent/pending_transactions` |
| `get_business_context` | 5 | `carried` | `business_context.get_context` | `read` |  | `agent:context` | `GET /api/v1/books/agent/business_context` |
| `ask_owner` | 5 | `carried` | `business_context.ask` | `direct` |  | `agent:context` | `POST /api/v1/books/agent/ask_owner` |
| `record_owner_decision` | 5 | `carried` | `business_context.record_decision` | `direct` |  | `agent:context` | `POST /api/v1/books/agent/record_owner_decision` |
| `list_invoice_documents` | Not carried (Payvy) | `not_carried_payvy` | — | `read` |  | `agent:read` | `GET /api/v1/books/agent/invoice_documents` |
| `allocate_invoice_document` | Not carried (Payvy) | `not_carried_payvy` | — | `direct` |  | `agent:allocate` | `POST /api/v1/books/agent/allocate_invoice_document` |
| `get_account_activity` | 1 | `carried` | `report.account_activity` | `read` |  | `agent:read` | `GET /api/v1/books/agent/account_activity` |
| `categorize_transactions` | 2 | `carried` | `proposal.create` (`categorization`) | `specialized` | yes | `agent:categorize` | `POST /api/v1/books/agent/categorize_transactions` |
| `propose_automation` | 2 | `carried` | `proposal.create` (`automation`) | `proposal` |  | `agent:categorize` | `POST /api/v1/books/agent/propose_automation` |
| `create_item` | 5 | `carried` | `inventory_item.create` | `direct` |  | `agent:configure` | `POST /api/v1/books/agent/create_item` |
| `get_inventory_on_hand` | 5 | `carried` | `inventory_item.on_hand` | `read` |  | `agent:read` | `GET /api/v1/books/agent/inventory_on_hand` |
| `issue_to_job` | 5 | `carried` | `inventory_item.issue` | `direct` | yes | `agent:journal` | `POST /api/v1/books/agent/issue_to_job` |
| `count_inventory` | 5 | `carried` | `inventory_item.count` | `direct` | yes | `agent:journal` | `POST /api/v1/books/agent/count_inventory` |
| `adjust_inventory` | 5 | `carried` | `inventory_item.adjust` | `direct` | yes | `agent:journal` | `POST /api/v1/books/agent/adjust_inventory` |
| `get_clearing_candidates` | 2 | `carried` | `clearing.candidates` | `read` |  | `agent:read` | `GET /api/v1/books/agent/clearing_candidates` |
| `settle_clearing` | 2 | `carried` | `clearing.settle` | `direct` |  | `agent:journal` | `POST /api/v1/books/agent/settle_clearing` |
| `get_match_candidates` | 2 | `carried` | `bank_transaction.match_candidates` | `read` |  | `agent:read` | `GET /api/v1/books/agent/match_candidates` |
| `match_transaction` | 2 | `carried` | `bank_transaction.match` | `specialized` |  | `agent:categorize` | `POST /api/v1/books/agent/match_transaction` |
| `transfer_link` | 2 | `carried` | `proposal.create` (`transfer_link`) | `direct` | yes | `agent:categorize` | `POST /api/v1/books/agent/transfer_link` |
| `propose_journal_entry` | 1 | `carried` | `proposal.create` (`journal_entry`) | `proposal` |  | `agent:journal` | `POST /api/v1/books/agent/propose_journal_entry` |
| `propose_reversal` | 1 | `carried` | `proposal.create` (`reversal`) | `proposal` |  | `agent:journal` | `POST /api/v1/books/agent/propose_reversal` |
| `propose_closing_entry` | 1 | `carried` | `proposal.create` (`closing_entry`) | `proposal` |  | `agent:journal` | `POST /api/v1/books/agent/propose_closing_entry` |
| `get_close_readiness` | 1 | `carried` | `report.close_readiness` | `read` |  | `agent:read` | `GET /api/v1/books/agent/close_readiness` |
| `get_reconciliation_status` | 2 | `carried` | `reconciliation.status` | `read` |  | `agent:read` | `GET /api/v1/books/agent/reconciliation_status` |
| `get_lineage` | 1 | `carried` | `ledger.lineage` | `read` |  | `agent:read` | `GET /api/v1/books/agent/lineage` |
| `import_transactions` | 2 | `carried` | — | `direct` |  | `agent:import` | `POST /api/v1/books/agent/import_transactions` |
| `dedupe_feeds` | 2 | `carried` | — | `direct` | yes | `agent:import` | `POST /api/v1/books/agent/dedupe_feeds` |
| `ignore_pre_ledger` | 2 | `carried` | — | `direct` | yes | `agent:import` | `POST /api/v1/books/agent/ignore_pre_ledger` |
| `check_invariants` | 1 | `carried` | `ledger.check_invariants` | `read` |  | `agent:read` | `GET /api/v1/books/agent/check_invariants` |
| `apply_vendor_payment` | 4 | `carried` | `vendor_payment.apply` | `direct` | yes | `agent:settle` | `POST /api/v1/books/agent/apply_vendor_payment` |
| `list_customer_invoices` | 3 | `carried` | `invoice.list` | `read` |  | `agent:read` | `GET /api/v1/books/agent/customer_invoices` |
| `get_contact_statement` | 3 | `carried` | `report.contact_statement` | `read` |  | `agent:read` | `GET /api/v1/books/agent/contact_statement` |
| `send_contact_statement` | 3 | `carried` | `contact_statement.send` | `direct` | yes | `agent:settle` | `POST /api/v1/books/agent/send_contact_statement` |
| `post_invoice` | 3 | `carried` | `proposal.create` (`invoice_post`) | `direct` | yes | `agent:journal` | `POST /api/v1/books/agent/post_invoice` |
| `apply_customer_payment` | 3 | `carried` | `payment.apply` | `direct` | yes | `agent:settle` | `POST /api/v1/books/agent/apply_customer_payment` |
| `get_ar_aging` | 3 | `carried` | `report.ar_aging` | `read` |  | `agent:read` | `GET /api/v1/books/agent/ar_aging` |
| `propose_vendor_workflow` | Not carried (Payvy) | `not_carried_payvy` | — | `proposal` |  | `agent:configure` | `POST /api/v1/books/agent/propose_vendor_workflow` |
| `approve_bill_for_payment` | Not carried (Payvy) | `not_carried_payvy` | — | `direct` | yes | `agent:settle` | `POST /api/v1/books/agent/approve_bill_for_payment` |
| `attach_feed` | 2 | `carried` | — | `direct` | yes | `agent:import` | `POST /api/v1/books/agent/attach_feed` |
| `convert_invoice_document` | Not carried (Payvy) | `not_carried_payvy` | — | `direct` | yes | `agent:allocate` | `POST /api/v1/books/agent/convert_invoice_document` |
| `review_document` | Not carried (Payvy) | `not_carried_payvy` | — | `direct` | yes | `agent:allocate` | `POST /api/v1/books/agent/review_document` |
| `list_proposals` | 5 | `carried` | `proposal.list` | `read` |  | `agent:read` | `GET /api/v1/books/agent/proposals` |
| `get_agent_activity` | 5 | `carried` | — | `read` |  | `agent:read` | `GET /api/v1/books/agent/activity` |
| `list_loans` | 5 | `carried` | `loan.list` | `read` |  | `agent:read` | `GET /api/v1/books/agent/loans` |
| `get_vendor` | 4 | `carried` | `vendor.get` | `read` |  | `agent:read` | `GET /api/v1/books/agent/vendor` |
| `find_contacts` | 3 | `carried` | `contact.duplicates` | `read` |  | `agent:read` | `GET /api/v1/books/agent/contacts` |
| `merge_contacts` | 3 | `carried` | `contact.merge` | `direct` | yes | `agent:configure` | `POST /api/v1/books/agent/merge_contacts` |
| `acknowledge_transactions` | 2 | `carried` | `bank_transaction.acknowledge_provider` | `direct` | yes | `agent:categorize` | `POST /api/v1/books/agent/acknowledge_transactions` |
| `get_loan` | 5 | `carried` | `loan.get` | `read` |  | `agent:read` | `GET /api/v1/books/agent/loan` |
| `scan_loan_payments` | 5 | `carried` | `loan.scan_payments` | `direct` | yes | `agent:categorize` | `POST /api/v1/books/agent/scan_loan_payments` |
| `record_loan_payment` | 5 | `carried` | `loan.record_payment` | `direct` | yes | `agent:categorize` | `POST /api/v1/books/agent/record_loan_payment` |
| `list_owner_inbox` | 2 | `carried` | — | `read` |  | `agent:read` | `GET /api/books/owner_ledger/inbox` (personal ledger) |
| `get_entity_balances` | 5 | `carried` | — | `read` |  | `agent:read` | `GET /api/books/owner_ledger/entity_balances` (personal ledger) |
| `get_owner_suggestion` | 2 | `carried` | — | `read` |  | `agent:read` | `GET /api/books/transactions/:id/owner_suggestion` (personal ledger) |
| `allocate_transaction` | 2 | `carried` | — | `direct` |  | `agent:allocate` | `POST /api/books/transactions/:id/allocate` (personal ledger) |
| `bulk_allocate_transactions` | 2 | `carried` | — | `direct` |  | `agent:allocate` | `POST /api/books/transactions/bulk_allocate` (personal ledger) |
| `unresolve_transaction` | 2 | `carried` | — | `direct` |  | `agent:allocate` | `POST /api/books/transactions/:id/unresolve` (personal ledger) |
| `reconcile_stripe_feed` | 2 | `carried` | — | `direct` |  | `agent:categorize` | `POST /api/v1/books/agent/reconcile_stripe_feed` |
| `draft_reconciliation` | 2 | `carried` | `reconciliation.draft` | `direct` | yes | `agent:categorize` | `POST /api/v1/books/agent/draft_reconciliation` |
