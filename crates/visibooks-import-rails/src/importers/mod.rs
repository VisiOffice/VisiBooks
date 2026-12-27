//! Per-table importers. Later issues add one [`TableImporter`] per Rails table
//! and register it in [`default_importers`] in dependency order.

pub mod accounts;
pub mod adjustment_requests;
pub mod agent_keys;
pub mod agent_proposals;
pub mod agent_sessions;
pub mod attachments;
pub mod bill_sequences;
pub mod billing_plans;
pub mod bills;
pub mod business_contexts;
pub mod clearing_settlements;
pub mod company_policies;
pub mod connections;
pub mod contacts;
pub mod credit_notes;
pub mod csv_uploads;
pub mod debit_notes;
pub mod events;
pub mod exceptions;
pub mod feed_csv_uploads;
pub mod feed_overlap_decisions;
pub mod fixed_assets;
pub mod grants;
pub mod imported_transactions;
pub mod inventory;
pub mod invoice_sequences;
pub mod invoices;
pub mod journal_entries;
pub mod loan_payments;
pub mod loans;
pub mod merchant_mappings;
pub mod opening_balance_versions;
pub mod payments;
pub mod payvy_receipts;
pub mod people;
pub mod periods;
pub mod receipt_documents;
pub mod reconciliations;
pub mod recurring;
pub mod reminders;
pub mod rules;
pub mod segments;
pub mod sender_addresses;
pub mod services;
pub mod settings;
pub mod statement_schedules;
pub mod tax_documents;
pub mod tax_rates;
pub mod transaction_matches;
pub mod vendor_payments;

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use crate::ImportContext;
use crate::blobs::BlobCopier;
use crate::report::TableOutcome;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Imports one Rails table for a single company.
///
/// Implementations read exclusively from `cx.rails_tx` (which is opened with
/// `SET TRANSACTION READ ONLY`) and write into VisiBooks through `cx.target_tx`
/// (which is RLS-scoped to `cx.company_id`).
pub trait TableImporter: Send + Sync {
    /// Rails source table name (e.g. `"users"`, `"memberships"`, `"books_accounts"`).
    fn table_name(&self) -> &'static str;

    /// Runs the idempotent import for this table within the company's transaction.
    fn import<'a>(&'a self, cx: &'a mut ImportContext) -> BoxFuture<'a, anyhow::Result<TableOutcome>>;
}

/// Ordered list of table importers run after the company row itself is imported.
///
/// Runs without blob copying configured (attachments are flagged
/// `blob_copy_unconfigured` and CSV uploads are imported as metadata rows).
pub fn default_importers() -> Vec<Box<dyn TableImporter>> {
    default_importers_with_copier(None)
}

/// Ordered list of table importers configured with an optional [`BlobCopier`]
/// shared by [`csv_uploads::CsvUploadsImporter`] and
/// [`attachments::AttachmentsImporter`].
pub fn default_importers_with_copier(copier: Option<Arc<dyn BlobCopier>>) -> Vec<Box<dyn TableImporter>> {
    let csv_importer = match copier.clone() {
        Some(c) => csv_uploads::CsvUploadsImporter::with_copier(c),
        None => csv_uploads::CsvUploadsImporter::new(),
    };
    let feed_csv_importer = match copier.clone() {
        Some(c) => feed_csv_uploads::FeedCsvUploadsImporter::with_copier(c),
        None => feed_csv_uploads::FeedCsvUploadsImporter::new(),
    };
    let attachments_importer = match copier.clone() {
        Some(c) => attachments::AttachmentsImporter::with_copier(c),
        None => attachments::AttachmentsImporter::new(),
    };
    let escrow_changes_importer = match copier.clone() {
        Some(c) => loan_payments::EscrowChangesImporter::with_copier(c),
        None => loan_payments::EscrowChangesImporter::new(),
    };
    let tax_documents_importer = match copier.clone() {
        Some(c) => tax_documents::TaxDocumentsImporter::with_copier(c),
        None => tax_documents::TaxDocumentsImporter::new(),
    };
    let company_policy_documents_importer = match copier.clone() {
        Some(c) => company_policies::CompanyPolicyDocumentsImporter::with_copier(c),
        None => company_policies::CompanyPolicyDocumentsImporter::new(),
    };
    let receipt_documents_importer = match copier {
        Some(c) => receipt_documents::ReceiptDocumentsImporter::with_copier(c),
        None => receipt_documents::ReceiptDocumentsImporter::new(),
    };
    vec![
        Box::new(people::PeopleImporter),
        Box::new(grants::GrantsImporter),
        Box::new(agent_keys::AgentKeysImporter),
        Box::new(accounts::AccountsImporter),
        Box::new(contacts::ContactsImporter),
        // Keep after accounts (and tax_rates when #69 lands) and before invoices (#70).
        // Tax rates first: services resolve default_tax_rate_id through their id map.
        Box::new(tax_rates::TaxRatesImporter),
        Box::new(services::ServicesImporter),
        Box::new(periods::PeriodsImporter),
        Box::new(csv_importer),
        Box::new(journal_entries::JournalEntriesImporter),
        Box::new(adjustment_requests::AdjustmentRequestsImporter),
        Box::new(attachments_importer),
        Box::new(settings::SettingsImporter),
        Box::new(opening_balance_versions::OpeningBalanceVersionsImporter),
        Box::new(events::EventsImporter),
        Box::new(segments::SegmentTypesImporter),
        Box::new(segments::SegmentsImporter),
        Box::new(segments::AccountSegmentRequirementsImporter),
        Box::new(segments::LineSegmentsImporter),
        Box::new(recurring::RecurringEntriesImporter),
        Box::new(recurring::RuleVersionsImporter),
        Box::new(recurring::ScheduledEntriesImporter),
        Box::new(agent_proposals::AgentProposalsImporter),
        Box::new(connections::ConnectionsImporter),
        Box::new(connections::FeedAccountsImporter),
        Box::new(rules::CategorizationRulesImporter),
        Box::new(rules::CategorizationRuleVersionsImporter),
        Box::new(loans::LoansImporter),
        Box::new(loans::LoanSchedulePeriodsImporter),
        Box::new(imported_transactions::ImportedTransactionsImporter),
        Box::new(imported_transactions::TransactionPostingsImporter),
        // Reminder policies & steps before invoices so invoices can resolve reminder_policy_id (#79).
        Box::new(reminders::ReminderPoliciesImporter),
        Box::new(reminders::ReminderStepsImporter),
        Box::new(invoices::InvoicesImporter),
        Box::new(reminders::InvoiceRemindersImporter),
        Box::new(invoice_sequences::InvoiceSequencesImporter),
        Box::new(escrow_changes_importer),
        Box::new(loan_payments::LoanPaymentsImporter),
        Box::new(fixed_assets::FixedAssetsImporter),
        Box::new(fixed_assets::FixedAssetDepreciationsImporter),
        Box::new(fixed_assets::FixedAssetEventsImporter),
        Box::new(feed_csv_importer),
        Box::new(merchant_mappings::MerchantMappingsImporter),
        Box::new(inventory::InventoryItemsImporter),
        Box::new(bills::BillsImporter),
        Box::new(bill_sequences::BillSequencesImporter),
        Box::new(debit_notes::DebitNotesImporter),
        Box::new(debit_notes::DebitNoteApplicationsImporter),
        Box::new(inventory::InventoryMovementsImporter),
        Box::new(transaction_matches::TransactionMatchesImporter),
        Box::new(reconciliations::ReconciliationsImporter),
        Box::new(reconciliations::ReconciliationItemsImporter),
        Box::new(agent_sessions::AgentSessionsImporter),
        Box::new(tax_documents_importer),
        Box::new(business_contexts::BusinessContextsImporter),
        Box::new(feed_overlap_decisions::FeedOverlapDecisionsImporter),
        Box::new(payments::PaymentsImporter),
        Box::new(payments::PaymentApplicationsImporter),
        Box::new(company_policies::CompanyPoliciesImporter),
        Box::new(company_policy_documents_importer),
        Box::new(vendor_payments::VendorPaymentsImporter),
        Box::new(vendor_payments::BillApplicationsImporter),
        Box::new(receipt_documents_importer),
        Box::new(credit_notes::CreditNotesImporter),
        Box::new(credit_notes::CreditNoteApplicationsImporter),
        Box::new(clearing_settlements::ClearingSettlementsImporter),
        Box::new(payvy_receipts::PayvyReceiptsImporter),
        Box::new(statement_schedules::StatementSchedulesImporter),
        Box::new(billing_plans::BillingPlansImporter),
        Box::new(billing_plans::BillingPlanSegmentsImporter),
        Box::new(billing_plans::ScheduledInvoicesImporter),
        Box::new(exceptions::ExceptionDismissalsImporter),
        Box::new(exceptions::ExceptionSightingsImporter),
        Box::new(exceptions::HealthSnapshotsImporter),
        Box::new(sender_addresses::ContactSenderAddressesImporter),
    ]
}
