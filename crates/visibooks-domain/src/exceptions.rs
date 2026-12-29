//! Exceptions queue, dismissals/snoozes, sightings, health score, trends,
//! process insights, and weekly health digest rules (issue #108).
//!
//! Pure domain rules: no I/O, no clock, and no database.
//!
//! Reuses existing domain results directly:
//! - Overdue AR from [`crate::ar_aging::ArAgingReport`]
//! - Feed health from [`crate::feed_health`] (`BalanceDriftItem`,
//!   `BalanceCheckUnavailableItem`, `DisconnectedFeedItem`)
//! - Out-of-sync fixed assets from [`crate::fixed_asset::AssetEconomics`]
//! - Missing receipt backup from [`crate::receipt_coverage::MissingReceiptException`]
//!
//! Unbuilt categories / consumers:
//! - Weekly health digest payload is consumed by `digest.send_weekly_health`
//!   and `WeeklyHealthDigestWorker` (#111/#126).

use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;

use chrono::{DateTime, Duration, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

use crate::Cents;
use crate::ar_aging::ArAgingReport;
use crate::balance_check::{BalanceCheckEvaluation, NEXT_STEP_BALANCE_CHECK_MISMATCH, WHY_BALANCE_CHECK_MISMATCH};
use crate::feed_health::{
    BalanceCheckUnavailableItem, BalanceDriftItem, DisconnectedFeedItem, NEXT_STEP_BALANCE_CHECK_UNAVAILABLE,
    NEXT_STEP_BANK_BALANCE_DRIFT, NEXT_STEP_DISCONNECTED_FEED, WHY_BALANCE_CHECK_UNAVAILABLE, WHY_BANK_BALANCE_DRIFT,
    WHY_DISCONNECTED_FEED,
};
use crate::invariants::Severity as InvariantSeverity;
use crate::receipt_coverage::MissingReceiptException;

/// Schema version returned in `meta.schema_version` for exception reports.
pub const EXCEPTIONS_SCHEMA_VERSION: u32 = 2;

/// Default snooze length in calendar days when `snooze_until` is omitted.
pub const DEFAULT_SNOOZE_DAYS: i64 = 7;

/// Maximum character length of a dismissal reason.
pub const MAX_REASON_CHARS: usize = 2_000;

/// Overdue AR invoices older than this many days escalate from `warning` to `critical`.
pub const OVERDUE_AR_CRITICAL_AFTER_DAYS: i64 = 30;

/// Bills due within this many days (inclusive of `as_of`) appear under `bills_due_soon`.
pub const BILLS_DUE_SOON_WINDOW_DAYS: i64 = 7;

/// Draft journal entries older than this many days appear under `draft_journal_entries`.
pub const DRAFT_JE_STALE_AFTER_DAYS: i64 = 3;

/// Valid window bounds for `report.exception_trends` and `report.process_insights`.
pub const MIN_TREND_DAYS: i64 = 7;
pub const MAX_TREND_DAYS: i64 = 90;
pub const DEFAULT_TREND_DAYS: i64 = 30;

/// A sighting whose `last_seen_at` is at least this many days before `as_of` is
/// treated as resolved for `resolution_velocity`.
pub const RESOLVED_SIGHTING_AGE_DAYS: i64 = 2;

/// Health score penalty per critical, warning, and info item.
pub const SCORE_PENALTY_CRITICAL: i32 = 15;
pub const SCORE_PENALTY_WARNING: i32 = 5;
pub const SCORE_PENALTY_INFO: i32 = 1;

// ── Core enums ───────────────────────────────────────────────────────────────

/// Severity tier of an exception item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExceptionSeverity {
    Critical,
    Warning,
    Info,
}

impl ExceptionSeverity {
    pub const fn as_str(self) -> &'static str {
        match self {
            ExceptionSeverity::Critical => "critical",
            ExceptionSeverity::Warning => "warning",
            ExceptionSeverity::Info => "info",
        }
    }

    pub const fn rank(self) -> u8 {
        match self {
            ExceptionSeverity::Critical => 0,
            ExceptionSeverity::Warning => 1,
            ExceptionSeverity::Info => 2,
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "critical" => Some(ExceptionSeverity::Critical),
            "warning" => Some(ExceptionSeverity::Warning),
            "info" => Some(ExceptionSeverity::Info),
            _ => None,
        }
    }
}

impl fmt::Display for ExceptionSeverity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Canonical exception categories supported by VisiBooks.
///
/// Retired Rails categories (payroll and Payvy vendor anomalies) are excluded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExceptionCategory {
    OverdueAr,
    BillsDueSoon,
    OverdueBills,
    BankBalanceDrift,
    BalanceCheckUnavailable,
    DisconnectedFeed,
    PendingBankTxn,
    DraftJournalEntries,
    OverdueScheduledInvoices,
    OverdueScheduledEntries,
    InvalidatedReconciliations,
    OutOfSyncAssets,
    MissingReceiptBackup,
    BalanceCheckMismatch,
}

impl ExceptionCategory {
    pub const ALL: &'static [ExceptionCategory] = &[
        ExceptionCategory::OverdueAr,
        ExceptionCategory::BillsDueSoon,
        ExceptionCategory::OverdueBills,
        ExceptionCategory::BankBalanceDrift,
        ExceptionCategory::BalanceCheckUnavailable,
        ExceptionCategory::DisconnectedFeed,
        ExceptionCategory::PendingBankTxn,
        ExceptionCategory::DraftJournalEntries,
        ExceptionCategory::OverdueScheduledInvoices,
        ExceptionCategory::OverdueScheduledEntries,
        ExceptionCategory::InvalidatedReconciliations,
        ExceptionCategory::OutOfSyncAssets,
        ExceptionCategory::MissingReceiptBackup,
        ExceptionCategory::BalanceCheckMismatch,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            ExceptionCategory::OverdueAr => "overdue_ar",
            ExceptionCategory::BillsDueSoon => "bills_due_soon",
            ExceptionCategory::OverdueBills => "overdue_bills",
            ExceptionCategory::BankBalanceDrift => "bank_balance_drift",
            ExceptionCategory::BalanceCheckUnavailable => "balance_check_unavailable",
            ExceptionCategory::DisconnectedFeed => "disconnected_feed",
            ExceptionCategory::PendingBankTxn => "pending_bank_txn",
            ExceptionCategory::DraftJournalEntries => "draft_journal_entries",
            ExceptionCategory::OverdueScheduledInvoices => "overdue_scheduled_invoices",
            ExceptionCategory::OverdueScheduledEntries => "overdue_scheduled_entries",
            ExceptionCategory::InvalidatedReconciliations => "invalidated_reconciliations",
            ExceptionCategory::OutOfSyncAssets => "out_of_sync_assets",
            ExceptionCategory::MissingReceiptBackup => "missing_receipt_backup",
            ExceptionCategory::BalanceCheckMismatch => "balance_check_mismatch",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "overdue_ar" => Some(ExceptionCategory::OverdueAr),
            "bills_due_soon" => Some(ExceptionCategory::BillsDueSoon),
            "overdue_bills" => Some(ExceptionCategory::OverdueBills),
            "bank_balance_drift" => Some(ExceptionCategory::BankBalanceDrift),
            "balance_check_unavailable" => Some(ExceptionCategory::BalanceCheckUnavailable),
            "disconnected_feed" => Some(ExceptionCategory::DisconnectedFeed),
            "pending_bank_txn" => Some(ExceptionCategory::PendingBankTxn),
            "draft_journal_entries" => Some(ExceptionCategory::DraftJournalEntries),
            "overdue_scheduled_invoices" => Some(ExceptionCategory::OverdueScheduledInvoices),
            "overdue_scheduled_entries" => Some(ExceptionCategory::OverdueScheduledEntries),
            "invalidated_reconciliations" => Some(ExceptionCategory::InvalidatedReconciliations),
            "out_of_sync_assets" => Some(ExceptionCategory::OutOfSyncAssets),
            "missing_receipt_backup" => Some(ExceptionCategory::MissingReceiptBackup),
            "balance_check_mismatch" => Some(ExceptionCategory::BalanceCheckMismatch),
            _ => None,
        }
    }

    /// Categories representing broken accounting truth that require a non-blank
    /// `reason` when permanently dismissed (`action = "dismissed"`).
    pub const fn requires_reason_on_dismiss(self) -> bool {
        matches!(
            self,
            ExceptionCategory::InvalidatedReconciliations | ExceptionCategory::OutOfSyncAssets
        )
    }

    /// Human-readable label matching Rails' `cat.tr("_", " ").capitalize`.
    pub fn label(self) -> String {
        humanize_category_name(self.as_str())
    }

    /// Actionable guidance with real VisiBooks command names.
    pub fn guidance(self) -> ExceptionGuidance {
        match self {
            ExceptionCategory::OverdueAr => ExceptionGuidance {
                why: "Unpaid invoices past their due date reduce cash flow predictability and may indicate collection risk.",
                next_step: "Review the customer's outstanding invoices and send a payment reminder.",
                suggested_actions: &[
                    SuggestedAction {
                        label: "Send reminder",
                        command: "invoice.send_reminder",
                        description: "Email a payment reminder for an overdue invoice",
                    },
                    SuggestedAction {
                        label: "Send statement",
                        command: "contact_statement.send",
                        description: "Email a customer statement showing all open invoices",
                    },
                    SuggestedAction {
                        label: "View invoices",
                        command: "invoice.list",
                        description: "List invoices for this customer",
                    },
                ],
            },
            ExceptionCategory::BillsDueSoon => ExceptionGuidance {
                why: "Bills approaching their due date need to be scheduled for payment to avoid late fees and maintain vendor relationships.",
                next_step: "Review the bill and schedule or record a payment.",
                suggested_actions: &[
                    SuggestedAction {
                        label: "Record payment",
                        command: "vendor_payment.record",
                        description: "Record a vendor payment for this bill",
                    },
                    SuggestedAction {
                        label: "View bill",
                        command: "bill.get",
                        description: "Inspect the bill details and remaining balance",
                    },
                ],
            },
            ExceptionCategory::OverdueBills => ExceptionGuidance {
                why: "Overdue bills may incur late fees and damage vendor relationships. They also indicate a cash management gap.",
                next_step: "Pay the bill immediately or contact the vendor to negotiate terms.",
                suggested_actions: &[
                    SuggestedAction {
                        label: "Record payment",
                        command: "vendor_payment.record",
                        description: "Record a vendor payment for this overdue bill",
                    },
                    SuggestedAction {
                        label: "Void bill",
                        command: "bill.void",
                        description: "Void the bill if it is no longer applicable",
                    },
                    SuggestedAction {
                        label: "View bill",
                        command: "bill.get",
                        description: "Inspect the bill details",
                    },
                ],
            },
            ExceptionCategory::BankBalanceDrift => ExceptionGuidance {
                why: WHY_BANK_BALANCE_DRIFT,
                next_step: NEXT_STEP_BANK_BALANCE_DRIFT,
                suggested_actions: &[
                    SuggestedAction {
                        label: "Inspect feed health",
                        command: "report.feed_health",
                        description: "View balance drift breakdown for this feed account",
                    },
                    SuggestedAction {
                        label: "Review account activity",
                        command: "report.account_activity",
                        description: "Compare recent posted ledger activity against the bank statement",
                    },
                    SuggestedAction {
                        label: "Review bank inbox",
                        command: "bank_transaction.list",
                        description: "Inspect recent imported transactions on this feed",
                    },
                ],
            },
            ExceptionCategory::BalanceCheckUnavailable => ExceptionGuidance {
                why: WHY_BALANCE_CHECK_UNAVAILABLE,
                next_step: NEXT_STEP_BALANCE_CHECK_UNAVAILABLE,
                suggested_actions: &[
                    SuggestedAction {
                        label: "Reconnect feed",
                        command: "connection.rotate_credentials",
                        description: "Update the connection credentials with balances permission",
                    },
                    SuggestedAction {
                        label: "Inspect feed health",
                        command: "report.feed_health",
                        description: "Review feed health diagnostics",
                    },
                ],
            },
            ExceptionCategory::DisconnectedFeed => ExceptionGuidance {
                why: WHY_DISCONNECTED_FEED,
                next_step: NEXT_STEP_DISCONNECTED_FEED,
                suggested_actions: &[
                    SuggestedAction {
                        label: "Reconnect feed",
                        command: "connection.rotate_credentials",
                        description: "Reconnect the broken or stalled bank connection",
                    },
                    SuggestedAction {
                        label: "List connections",
                        command: "connection.list",
                        description: "Review connection status and last sync timestamps",
                    },
                ],
            },
            ExceptionCategory::PendingBankTxn => ExceptionGuidance {
                why: "Uncategorized bank transactions prevent accurate reporting and may hide discrepancies.",
                next_step: "Categorize or match the pending transactions in the account.",
                suggested_actions: &[
                    SuggestedAction {
                        label: "Open inbox",
                        command: "bank_transaction.list",
                        description: "List pending bank transactions for this feed account",
                    },
                    SuggestedAction {
                        label: "Categorize transaction",
                        command: "bank_transaction.categorize",
                        description: "Categorize a pending bank transaction to the ledger",
                    },
                ],
            },
            ExceptionCategory::DraftJournalEntries => ExceptionGuidance {
                why: "Stale draft entries may represent incomplete work that should be posted or deleted to keep the ledger clean.",
                next_step: "Review the draft entry and either post or discard it.",
                suggested_actions: &[
                    SuggestedAction {
                        label: "Review entry",
                        command: "journal.get",
                        description: "Inspect the draft journal entry lines",
                    },
                    SuggestedAction {
                        label: "Post entry",
                        command: "journal.post",
                        description: "Post the draft entry to the ledger",
                    },
                    SuggestedAction {
                        label: "Delete draft",
                        command: "journal.delete",
                        description: "Delete the draft entry if it is no longer needed",
                    },
                ],
            },
            ExceptionCategory::OverdueScheduledInvoices => ExceptionGuidance {
                why: "Overdue scheduled invoices indicate billing plan execution has stalled, which may delay revenue recognition.",
                next_step: "Post the scheduled invoice or skip it if no longer applicable.",
                suggested_actions: &[
                    SuggestedAction {
                        label: "Post invoice",
                        command: "scheduled_invoice.post",
                        description: "Post this overdue scheduled invoice now",
                    },
                    SuggestedAction {
                        label: "Skip",
                        command: "scheduled_invoice.skip",
                        description: "Skip this scheduled invoice if it is no longer applicable",
                    },
                    SuggestedAction {
                        label: "View billing plan",
                        command: "billing_plan.get",
                        description: "Inspect the parent billing plan and schedule",
                    },
                ],
            },
            ExceptionCategory::OverdueScheduledEntries => ExceptionGuidance {
                why: "Overdue scheduled entries mean recurring journal postings are behind, which may cause period-end reporting gaps.",
                next_step: "Post the scheduled entry or skip it if no longer applicable.",
                suggested_actions: &[
                    SuggestedAction {
                        label: "Post entry",
                        command: "recurring.post_scheduled",
                        description: "Post this overdue scheduled journal entry now",
                    },
                    SuggestedAction {
                        label: "Skip",
                        command: "recurring.skip",
                        description: "Skip this scheduled entry if it is no longer applicable",
                    },
                    SuggestedAction {
                        label: "View recurring entry",
                        command: "recurring.get",
                        description: "Inspect the recurring journal entry template",
                    },
                ],
            },
            ExceptionCategory::InvalidatedReconciliations => ExceptionGuidance {
                why: "Previously trusted cleared balances may no longer be reliable. This is a trust breach that can affect audit readiness.",
                next_step: "Open the reconciliation and re-validate or re-complete it.",
                suggested_actions: &[
                    SuggestedAction {
                        label: "Restart reconciliation",
                        command: "reconciliation.restart",
                        description: "Re-open the invalidated reconciliation for re-validation",
                    },
                    SuggestedAction {
                        label: "View reconciliation",
                        command: "reconciliation.get",
                        description: "Inspect invalidation reasons and cleared lines",
                    },
                ],
            },
            ExceptionCategory::OutOfSyncAssets => ExceptionGuidance {
                why: "Depreciation postings no longer match the asset schedule, so net book value may be wrong on the balance sheet.",
                next_step: "Review the fixed asset schedule and post any missing depreciation entries.",
                suggested_actions: &[
                    SuggestedAction {
                        label: "Review asset",
                        command: "fixed_asset.get",
                        description: "Inspect the fixed asset and its depreciation schedule",
                    },
                    SuggestedAction {
                        label: "Post depreciation",
                        command: "fixed_asset.post_depreciation",
                        description: "Post due depreciation entries to bring the asset back in sync",
                    },
                ],
            },
            ExceptionCategory::MissingReceiptBackup => ExceptionGuidance {
                why: "Higher-risk expense transactions without receipt backup weaken audit support and make later categorization review harder.",
                next_step: "Open the transaction, attach the receipt or backup, and finish categorization if needed.",
                suggested_actions: &[
                    SuggestedAction {
                        label: "List receipts",
                        command: "receipt.list",
                        description: "Review uploaded receipt documents available to attach",
                    },
                    SuggestedAction {
                        label: "View transaction",
                        command: "bank_transaction.get",
                        description: "Inspect the transaction needing receipt backup",
                    },
                ],
            },
            ExceptionCategory::BalanceCheckMismatch => ExceptionGuidance {
                why: WHY_BALANCE_CHECK_MISMATCH,
                next_step: NEXT_STEP_BALANCE_CHECK_MISMATCH,
                suggested_actions: &[
                    SuggestedAction {
                        label: "List balance checks",
                        command: "balance_check.list",
                        description: "Inspect recorded statement and feed balance checks",
                    },
                    SuggestedAction {
                        label: "Review account activity",
                        command: "report.account_activity",
                        description: "Compare posted ledger lines against the bank statement",
                    },
                    SuggestedAction {
                        label: "Dismiss exception",
                        command: "exception_dismissal.create",
                        description: "Dismiss or snooze this balance check mismatch",
                    },
                ],
            },
        }
    }
}

impl fmt::Display for ExceptionCategory {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Humanizes any snake_case category identifier (including historical ones from
/// imported snapshots): `"overdue_ar"` -> `"Overdue ar"`.
pub fn humanize_category_name(category: &str) -> String {
    let spaced = category.replace('_', " ");
    let mut chars = spaced.chars();
    match chars.next() {
        None => String::new(),
        Some(first) => {
            let mut out = first.to_uppercase().collect::<String>();
            out.push_str(chars.as_str());
            out
        }
    }
}

/// Canonical resource type identifiers attached to exceptions, sightings, and dismissals.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExceptionResourceType {
    Contact,
    Bill,
    FeedAccount,
    Connection,
    JournalEntry,
    ScheduledInvoice,
    ScheduledEntry,
    Reconciliation,
    FixedAsset,
    ImportedTransaction,
    Invoice,
    Payment,
    VendorPayment,
    BalanceCheck,
}

impl ExceptionResourceType {
    pub const fn as_str(self) -> &'static str {
        match self {
            ExceptionResourceType::Contact => "contact",
            ExceptionResourceType::Bill => "bill",
            ExceptionResourceType::FeedAccount => "feed_account",
            ExceptionResourceType::Connection => "connection",
            ExceptionResourceType::JournalEntry => "journal_entry",
            ExceptionResourceType::ScheduledInvoice => "scheduled_invoice",
            ExceptionResourceType::ScheduledEntry => "scheduled_entry",
            ExceptionResourceType::Reconciliation => "reconciliation",
            ExceptionResourceType::FixedAsset => "fixed_asset",
            ExceptionResourceType::ImportedTransaction => "imported_transaction",
            ExceptionResourceType::Invoice => "invoice",
            ExceptionResourceType::Payment => "payment",
            ExceptionResourceType::VendorPayment => "vendor_payment",
            ExceptionResourceType::BalanceCheck => "balance_check",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "contact" => Some(ExceptionResourceType::Contact),
            "bill" => Some(ExceptionResourceType::Bill),
            "feed_account" => Some(ExceptionResourceType::FeedAccount),
            "connection" => Some(ExceptionResourceType::Connection),
            "journal_entry" => Some(ExceptionResourceType::JournalEntry),
            "scheduled_invoice" => Some(ExceptionResourceType::ScheduledInvoice),
            "scheduled_entry" => Some(ExceptionResourceType::ScheduledEntry),
            "reconciliation" => Some(ExceptionResourceType::Reconciliation),
            "fixed_asset" => Some(ExceptionResourceType::FixedAsset),
            "imported_transaction" => Some(ExceptionResourceType::ImportedTransaction),
            "invoice" => Some(ExceptionResourceType::Invoice),
            "payment" => Some(ExceptionResourceType::Payment),
            "vendor_payment" => Some(ExceptionResourceType::VendorPayment),
            "balance_check" => Some(ExceptionResourceType::BalanceCheck),
            _ => None,
        }
    }

    /// Maps a legacy Rails polymorphic `resource_type` class name to the
    /// canonical VisiBooks resource type and its Rails `import_id_map` table.
    pub fn from_rails_type(raw: &str) -> Option<(Self, &'static str)> {
        match raw.trim() {
            "Books::Contact" => Some((ExceptionResourceType::Contact, "books_contacts")),
            "Books::Bill" => Some((ExceptionResourceType::Bill, "books_bills")),
            "Books::FeedAccount" => Some((ExceptionResourceType::FeedAccount, "books_feed_accounts")),
            "Books::Connection" => Some((ExceptionResourceType::Connection, "books_connections")),
            "Books::JournalEntry" => Some((ExceptionResourceType::JournalEntry, "books_journal_entries")),
            "Books::ScheduledInvoice" => Some((ExceptionResourceType::ScheduledInvoice, "books_scheduled_invoices")),
            "Books::ScheduledEntry" => Some((ExceptionResourceType::ScheduledEntry, "books_scheduled_entries")),
            "Books::Reconciliation" => Some((ExceptionResourceType::Reconciliation, "books_reconciliations")),
            "Books::FixedAsset" => Some((ExceptionResourceType::FixedAsset, "books_fixed_assets")),
            "Books::ImportedTransaction" => Some((
                ExceptionResourceType::ImportedTransaction,
                "books_imported_transactions",
            )),
            "Books::Invoice" => Some((ExceptionResourceType::Invoice, "books_invoices")),
            "Books::Payment" => Some((ExceptionResourceType::Payment, "books_payments")),
            "Books::VendorPayment" => Some((ExceptionResourceType::VendorPayment, "books_vendor_payments")),
            _ => None,
        }
    }
}

impl fmt::Display for ExceptionResourceType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Action recorded on an exception dismissal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DismissalAction {
    Snoozed,
    Dismissed,
}

impl DismissalAction {
    pub const fn as_str(self) -> &'static str {
        match self {
            DismissalAction::Snoozed => "snoozed",
            DismissalAction::Dismissed => "dismissed",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "snoozed" => Some(DismissalAction::Snoozed),
            "dismissed" => Some(DismissalAction::Dismissed),
            _ => None,
        }
    }

    /// Maps the Rails `books_exception_dismissals.action` integer enum (`0 = snoozed`, `1 = dismissed`).
    pub const fn from_rails_enum(v: i32) -> Option<Self> {
        match v {
            0 => Some(DismissalAction::Snoozed),
            1 => Some(DismissalAction::Dismissed),
            _ => None,
        }
    }
}

impl fmt::Display for DismissalAction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One suggested action referencing a real registered VisiBooks command.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct SuggestedAction {
    pub label: &'static str,
    pub command: &'static str,
    pub description: &'static str,
}

/// Explanatory guidance attached to every exception item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct ExceptionGuidance {
    pub why: &'static str,
    pub next_step: &'static str,
    pub suggested_actions: &'static [SuggestedAction],
}

// ── Dismissal validation ─────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum DismissalError {
    #[error("unknown exception category: {0}")]
    UnknownCategory(String),
    #[error("unknown resource_type: {0}")]
    UnknownResourceType(String),
    #[error("resource_type and resource_id must either both be provided or both be omitted")]
    MismatchedResourcePair,
    #[error("a reason is required when dismissing {0}")]
    ReasonRequired(String),
    #[error("reason cannot exceed {MAX_REASON_CHARS} characters")]
    ReasonTooLong,
    #[error("snooze_until cannot be set when action is dismissed")]
    SnoozeUntilOnDismissed,
    #[error("snooze_until ({0}) cannot be in the past")]
    SnoozeUntilInPast(NaiveDate),
}

impl DismissalError {
    pub const fn code(&self) -> &'static str {
        match self {
            DismissalError::UnknownCategory(_) => "unknown_category",
            DismissalError::UnknownResourceType(_) => "unknown_resource_type",
            DismissalError::MismatchedResourcePair => "mismatched_resource_pair",
            DismissalError::ReasonRequired(_) => "reason_required",
            DismissalError::ReasonTooLong => "reason_too_long",
            DismissalError::SnoozeUntilOnDismissed => "snooze_until_not_allowed",
            DismissalError::SnoozeUntilInPast(_) => "snooze_until_in_past",
        }
    }

    pub const fn is_refusal(&self) -> bool {
        matches!(
            self,
            DismissalError::ReasonRequired(_) | DismissalError::SnoozeUntilInPast(_)
        )
    }
}

/// Validated dismissal payload ready for persistence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedDismissal {
    pub category: ExceptionCategory,
    pub resource_type: Option<ExceptionResourceType>,
    pub resource_id: Option<Uuid>,
    pub action: DismissalAction,
    pub reason: Option<String>,
    pub snooze_until: Option<NaiveDate>,
}

/// Validates input to `exception_dismissal.create` against `today` (from `cx.now`).
pub fn validate_dismissal(
    raw_category: &str,
    raw_resource_type: Option<&str>,
    resource_id: Option<Uuid>,
    action: DismissalAction,
    raw_reason: Option<&str>,
    raw_snooze_until: Option<NaiveDate>,
    today: NaiveDate,
) -> Result<ValidatedDismissal, DismissalError> {
    let category = ExceptionCategory::parse(raw_category)
        .ok_or_else(|| DismissalError::UnknownCategory(raw_category.to_owned()))?;

    let (resource_type, resource_id) = match (raw_resource_type, resource_id) {
        (Some(rt), Some(rid)) => {
            let parsed =
                ExceptionResourceType::parse(rt).ok_or_else(|| DismissalError::UnknownResourceType(rt.to_owned()))?;
            (Some(parsed), Some(rid))
        }
        (None, None) => (None, None),
        _ => return Err(DismissalError::MismatchedResourcePair),
    };

    let reason = raw_reason.map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned);
    if let Some(ref r) = reason
        && r.chars().count() > MAX_REASON_CHARS
    {
        return Err(DismissalError::ReasonTooLong);
    }

    if action == DismissalAction::Dismissed && category.requires_reason_on_dismiss() && reason.is_none() {
        return Err(DismissalError::ReasonRequired(
            humanize_category_name(category.as_str()).to_lowercase(),
        ));
    }

    let snooze_until = match action {
        DismissalAction::Snoozed => {
            let until = raw_snooze_until.unwrap_or_else(|| today + Duration::days(DEFAULT_SNOOZE_DAYS));
            if until < today {
                return Err(DismissalError::SnoozeUntilInPast(until));
            }
            Some(until)
        }
        DismissalAction::Dismissed => {
            if raw_snooze_until.is_some() {
                return Err(DismissalError::SnoozeUntilOnDismissed);
            }
            None
        }
    };

    Ok(ValidatedDismissal {
        category,
        resource_type,
        resource_id,
        action,
        reason,
        snooze_until,
    })
}

/// True iff a dismissal record is active on `as_of`: either permanently
/// `dismissed`, or `snoozed` with `snooze_until >= as_of`.
pub fn is_dismissal_active(action: DismissalAction, snooze_until: Option<NaiveDate>, as_of: NaiveDate) -> bool {
    match action {
        DismissalAction::Dismissed => true,
        DismissalAction::Snoozed => snooze_until.is_some_and(|d| d >= as_of),
    }
}

/// Key uniquely identifying an exception target for dismissal and sighting lookup.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ExceptionKey {
    pub category: String,
    pub resource_type: Option<String>,
    pub resource_id: Option<Uuid>,
}

impl ExceptionKey {
    pub fn for_resource(category: ExceptionCategory, resource_type: ExceptionResourceType, resource_id: Uuid) -> Self {
        Self {
            category: category.as_str().to_owned(),
            resource_type: Some(resource_type.as_str().to_owned()),
            resource_id: Some(resource_id),
        }
    }

    pub fn category_wide(category: ExceptionCategory) -> Self {
        Self {
            category: category.as_str().to_owned(),
            resource_type: None,
            resource_id: None,
        }
    }
}

// ── Inputs for exception evaluation ──────────────────────────────────────────

/// Open payable bill input (loaded via `store::bills`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BillExceptionInput {
    pub id: Uuid,
    pub bill_number: Option<String>,
    pub due_date: NaiveDate,
    pub balance_due_cents: Cents,
    /// ISO currency of `balance_due_cents`.
    pub currency: String,
}

/// Pending bank transaction count grouped by feed account.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingBankTxnGroupInput {
    pub feed_account_id: Uuid,
    pub feed_account_name: String,
    pub account_id: Option<Uuid>,
    pub pending_count: i64,
}

/// Draft journal entry older than 3 days.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StaleDraftJournalEntryInput {
    pub id: Uuid,
    pub entry_date: NaiveDate,
    pub created_at: DateTime<Utc>,
}

/// Overdue pending scheduled invoice (`scheduled_date <= as_of`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OverdueScheduledInvoiceInput {
    pub id: Uuid,
    pub billing_plan_id: Uuid,
    pub scheduled_date: NaiveDate,
    pub amount_cents: Cents,
    /// ISO currency of `amount_cents` (the billing plan's currency).
    pub currency: String,
}

/// Overdue pending scheduled recurring journal entry (`scheduled_date <= as_of`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OverdueScheduledEntryInput {
    pub id: Uuid,
    pub recurring_entry_id: Uuid,
    pub scheduled_date: NaiveDate,
}

/// Invalidated bank reconciliation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvalidatedReconciliationInput {
    pub id: Uuid,
    pub account_name: Option<String>,
    pub end_date: NaiveDate,
}

/// Active fixed asset whose `depreciation_status == OutOfSync`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutOfSyncAssetInput {
    pub id: Uuid,
    pub name: String,
    pub net_book_value_cents: Cents,
}

/// Sighting timestamps loaded from `exception_sightings`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SightingTimestamps {
    pub first_seen_at: DateTime<Utc>,
    pub last_seen_at: DateTime<Utc>,
}

/// Full raw inputs gathered by the store layer for [`build_exceptions_report`].
pub struct ExceptionsInputs<'a> {
    pub as_of: NaiveDate,
    pub now: DateTime<Utc>,
    /// The company's functional (base) currency.
    pub functional_currency: &'a str,
    /// Computed AR aging report as of `as_of` (reused from `domain::ar_aging`).
    pub ar_aging: &'a ArAgingReport,
    /// Contacts with a pending `stripe_connect` customer payment (excluded from `overdue_ar`).
    pub pending_stripe_contact_ids: &'a HashSet<Uuid>,
    /// All open payable bills as of `as_of` across currencies.
    pub open_bills: &'a [BillExceptionInput],
    /// Already-evaluated bank balance drift items (reused from `domain::feed_health`).
    pub bank_balance_drift: &'a [BalanceDriftItem],
    /// Already-evaluated balance-check-unavailable items (reused from `domain::feed_health`).
    pub balance_check_unavailable: &'a [BalanceCheckUnavailableItem],
    /// Already-evaluated disconnected/stalled feed items (reused from `domain::feed_health`).
    pub disconnected_feeds: &'a [DisconnectedFeedItem],
    /// Pending imported transactions grouped by feed account.
    pub pending_bank_txns: &'a [PendingBankTxnGroupInput],
    /// Draft journal entries older than 3 days.
    pub stale_draft_entries: &'a [StaleDraftJournalEntryInput],
    /// Pending scheduled invoices with `scheduled_date <= as_of`.
    pub overdue_scheduled_invoices: &'a [OverdueScheduledInvoiceInput],
    /// Pending scheduled recurring entries with `scheduled_date <= as_of`.
    pub overdue_scheduled_entries: &'a [OverdueScheduledEntryInput],
    /// Invalidated bank reconciliations.
    pub invalidated_reconciliations: &'a [InvalidatedReconciliationInput],
    /// Active fixed assets whose depreciation is out of sync as of `as_of`.
    pub out_of_sync_assets: &'a [OutOfSyncAssetInput],
    /// Active dismissal keys as of `as_of`.
    pub active_dismissals: &'a HashSet<ExceptionKey>,
    /// Existing sighting timestamps keyed by `(category, resource_type, resource_id)`.
    pub sightings: &'a HashMap<ExceptionKey, SightingTimestamps>,
    /// High-risk uncovered bank/card transactions from `domain::receipt_coverage`.
    pub missing_receipt_backup: &'a [MissingReceiptException],
    /// Recorded statement/feed balance checks disagreeing with the ledger as of `check_date <= as_of`.
    pub balance_check_mismatches: &'a [BalanceCheckEvaluation],
}

// ── Output models for `report.exceptions` ────────────────────────────────────

/// One prioritized exception item returned by `report.exceptions`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ExceptionItem {
    pub category: ExceptionCategory,
    pub severity: ExceptionSeverity,
    pub title: String,
    pub amount_cents: Option<Cents>,
    /// ISO currency of `amount_cents` when it is not the company's functional
    /// currency by construction (AR, bills, scheduled invoices). `None` means
    /// the amount is in the functional (ledger) currency.
    pub currency: Option<String>,
    pub due_date: Option<NaiveDate>,
    pub age_days: Option<i64>,
    pub count: Option<i64>,
    pub resource_type: ExceptionResourceType,
    pub resource_id: Uuid,
    pub first_seen_at: Option<DateTime<Utc>>,
    pub last_seen_at: Option<DateTime<Utc>>,
    pub exception_age_days: Option<i64>,
    pub why: &'static str,
    pub next_step: &'static str,
    pub suggested_actions: &'static [SuggestedAction],
}

impl ExceptionItem {
    pub fn key(&self) -> ExceptionKey {
        ExceptionKey::for_resource(self.category, self.resource_type, self.resource_id)
    }

    /// The item's amount when it may be summed with other functional-currency
    /// amounts; `None` for items without an amount or in a foreign currency.
    /// Totals never add cents of different currencies together.
    pub fn functional_amount(&self, functional_currency: &str) -> Option<Cents> {
        match &self.currency {
            Some(c) if !c.eq_ignore_ascii_case(functional_currency) => None,
            _ => self.amount_cents,
        }
    }
}

/// Counts of active exceptions by severity.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExceptionsSummary {
    pub critical_count: i32,
    pub warning_count: i32,
    pub info_count: i32,
    pub total_count: i32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ExceptionsMeta {
    pub as_of: NaiveDate,
    pub generated_at: DateTime<Utc>,
    pub schema_version: u32,
    /// The company's functional (base) currency; totals only sum amounts in it.
    pub functional_currency: String,
}

/// Complete output of `report.exceptions`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ExceptionsReport {
    pub items: Vec<ExceptionItem>,
    pub summary: ExceptionsSummary,
    pub meta: ExceptionsMeta,
}

/// Pure exceptions queue builder: produces all active items across implemented
/// categories, filters active dismissals, enriches sightings and guidance,
/// sorts deterministically by `(severity, due_date, -age_days)`, and tallies
/// summary counts.
pub fn build_exceptions_report(inputs: &ExceptionsInputs<'_>) -> ExceptionsReport {
    let mut items = Vec::new();
    let as_of = inputs.as_of;

    // 1. Overdue AR (one item per customer and currency)
    append_overdue_ar_items(&mut items, inputs.ar_aging, inputs.pending_stripe_contact_ids, as_of);

    // 2. Bills due soon (as_of <= due_date <= as_of + 7 days) & 3. Overdue bills (due_date < as_of)
    let due_soon_end = as_of + Duration::days(BILLS_DUE_SOON_WINDOW_DAYS);
    for bill in inputs.open_bills {
        if bill.balance_due_cents <= Cents::ZERO {
            continue;
        }
        let label = bill
            .bill_number
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| bill.id.to_string());

        let bill_currency = Some(bill.currency.to_ascii_uppercase());
        if bill.due_date < as_of {
            let age = (as_of - bill.due_date).num_days();
            items.push(with_currency(
                bill_currency,
                make_item(
                    ExceptionCategory::OverdueBills,
                    ExceptionSeverity::Critical,
                    format!("Bill {label} overdue by {age} days"),
                    Some(bill.balance_due_cents),
                    Some(bill.due_date),
                    Some(age),
                    None,
                    ExceptionResourceType::Bill,
                    bill.id,
                ),
            ));
        } else if bill.due_date <= due_soon_end {
            items.push(with_currency(
                bill_currency,
                make_item(
                    ExceptionCategory::BillsDueSoon,
                    ExceptionSeverity::Warning,
                    format!("Bill {label} due {}", bill.due_date),
                    Some(bill.balance_due_cents),
                    Some(bill.due_date),
                    None,
                    None,
                    ExceptionResourceType::Bill,
                    bill.id,
                ),
            ));
        }
    }

    // 4. Bank balance drift (reuses domain::feed_health::evaluate_bank_balance_drift)
    for drift in inputs.bank_balance_drift {
        items.push(make_item(
            ExceptionCategory::BankBalanceDrift,
            ExceptionSeverity::Warning,
            drift.title.clone(),
            Some(drift.drift_abs_cents),
            None,
            None,
            None,
            ExceptionResourceType::FeedAccount,
            drift.feed_account_id,
        ));
    }

    // 5. Balance check unavailable (reuses domain::feed_health::evaluate_balance_check_unavailable)
    for unavail in inputs.balance_check_unavailable {
        items.push(make_item(
            ExceptionCategory::BalanceCheckUnavailable,
            ExceptionSeverity::Warning,
            unavail.title.clone(),
            None,
            None,
            None,
            None,
            ExceptionResourceType::FeedAccount,
            unavail.feed_account_id,
        ));
    }

    // 6. Disconnected / stalled bank feeds (reuses domain::feed_health::evaluate_disconnected_feeds)
    for feed in inputs.disconnected_feeds {
        let severity = match feed.severity {
            InvariantSeverity::Critical => ExceptionSeverity::Critical,
            InvariantSeverity::Warning => ExceptionSeverity::Warning,
        };
        items.push(make_item(
            ExceptionCategory::DisconnectedFeed,
            severity,
            feed.title.clone(),
            None,
            None,
            feed.age_days,
            None,
            ExceptionResourceType::Connection,
            feed.connection_id,
        ));
    }

    // 7. Pending bank transactions (grouped by feed account)
    for grp in inputs.pending_bank_txns {
        if grp.pending_count <= 0 {
            continue;
        }
        let plural = if grp.pending_count == 1 { "" } else { "s" };
        items.push(make_item(
            ExceptionCategory::PendingBankTxn,
            ExceptionSeverity::Info,
            format!(
                "{} pending transaction{plural} in {}",
                grp.pending_count, grp.feed_account_name
            ),
            None,
            None,
            None,
            Some(grp.pending_count),
            ExceptionResourceType::FeedAccount,
            grp.feed_account_id,
        ));
    }

    // 8. Draft journal entries older than 3 days
    for draft in inputs.stale_draft_entries {
        let age = (as_of - draft.created_at.date_naive()).num_days().max(0);
        items.push(make_item(
            ExceptionCategory::DraftJournalEntries,
            ExceptionSeverity::Info,
            format!("Draft journal entry {} from {}", draft.id, draft.entry_date),
            None,
            None,
            Some(age),
            None,
            ExceptionResourceType::JournalEntry,
            draft.id,
        ));
    }

    // 9. Overdue scheduled invoices
    for si in inputs.overdue_scheduled_invoices {
        let age = (as_of - si.scheduled_date).num_days().max(0);
        items.push(with_currency(
            Some(si.currency.to_ascii_uppercase()),
            make_item(
                ExceptionCategory::OverdueScheduledInvoices,
                ExceptionSeverity::Warning,
                format!("Scheduled invoice overdue since {}", si.scheduled_date),
                Some(si.amount_cents),
                Some(si.scheduled_date),
                Some(age),
                None,
                ExceptionResourceType::ScheduledInvoice,
                si.id,
            ),
        ));
    }

    // 10. Overdue scheduled recurring journal entries
    for se in inputs.overdue_scheduled_entries {
        let age = (as_of - se.scheduled_date).num_days().max(0);
        items.push(make_item(
            ExceptionCategory::OverdueScheduledEntries,
            ExceptionSeverity::Warning,
            format!("Scheduled entry overdue since {}", se.scheduled_date),
            None,
            Some(se.scheduled_date),
            Some(age),
            None,
            ExceptionResourceType::ScheduledEntry,
            se.id,
        ));
    }

    // 11. Invalidated reconciliations
    for recon in inputs.invalidated_reconciliations {
        let title = match recon.account_name.as_deref().filter(|s| !s.trim().is_empty()) {
            Some(acct) => format!("Reconciliation for {acct} ({}) has been invalidated", recon.end_date),
            None => format!("Reconciliation {} has been invalidated", recon.id),
        };
        items.push(make_item(
            ExceptionCategory::InvalidatedReconciliations,
            ExceptionSeverity::Critical,
            title,
            None,
            None,
            None,
            None,
            ExceptionResourceType::Reconciliation,
            recon.id,
        ));
    }

    // 12. Out-of-sync fixed assets
    for asset in inputs.out_of_sync_assets {
        items.push(make_item(
            ExceptionCategory::OutOfSyncAssets,
            ExceptionSeverity::Warning,
            format!("Fixed asset '{}' depreciation is out of sync", asset.name),
            Some(asset.net_book_value_cents),
            None,
            None,
            None,
            ExceptionResourceType::FixedAsset,
            asset.id,
        ));
    }

    // 13. Missing receipt backup (reuses domain::receipt_coverage; never critical)
    for missing in inputs.missing_receipt_backup {
        let severity = match missing.severity {
            ExceptionSeverity::Critical | ExceptionSeverity::Warning => ExceptionSeverity::Warning,
            ExceptionSeverity::Info => ExceptionSeverity::Info,
        };
        items.push(make_item(
            ExceptionCategory::MissingReceiptBackup,
            severity,
            missing.title.clone(),
            Some(missing.amount_cents),
            Some(missing.posted_on),
            Some(missing.age_days),
            None,
            ExceptionResourceType::ImportedTransaction,
            missing.transaction_id,
        ));
    }

    // 14. Recorded statement / feed balance check mismatches
    for mismatch in inputs.balance_check_mismatches {
        if mismatch.matches || mismatch.check_date > as_of {
            continue;
        }
        let age = (as_of - mismatch.check_date).num_days().max(0);
        items.push(make_item(
            ExceptionCategory::BalanceCheckMismatch,
            ExceptionSeverity::Warning,
            mismatch.title.clone(),
            Some(mismatch.difference_abs_cents),
            Some(mismatch.check_date),
            Some(age),
            None,
            ExceptionResourceType::BalanceCheck,
            mismatch.id,
        ));
    }

    // Filter out actively dismissed / snoozed items (either resource-specific or category-wide).
    items.retain(|item| {
        let specific = item.key();
        let broad = ExceptionKey::category_wide(item.category);
        !inputs.active_dismissals.contains(&specific) && !inputs.active_dismissals.contains(&broad)
    });

    // Attach existing sighting metadata (read-only; sightings are written by `health_snapshot.capture`).
    for item in &mut items {
        if let Some(sighting) = inputs.sightings.get(&item.key()) {
            item.first_seen_at = Some(sighting.first_seen_at);
            item.last_seen_at = Some(sighting.last_seen_at);
            let age = (as_of - sighting.first_seen_at.date_naive()).num_days().max(0);
            item.exception_age_days = Some(age);
        }
    }

    // Sort by severity, due date ascending (nulls last), age descending, then deterministic tie-breakers.
    let sentinel_date = NaiveDate::from_ymd_opt(9999, 12, 31).expect("valid sentinel date");
    items.sort_by(|a, b| {
        a.severity
            .rank()
            .cmp(&b.severity.rank())
            .then_with(|| {
                a.due_date
                    .unwrap_or(sentinel_date)
                    .cmp(&b.due_date.unwrap_or(sentinel_date))
            })
            .then_with(|| Reverse(a.age_days.unwrap_or(0)).cmp(&Reverse(b.age_days.unwrap_or(0))))
            .then_with(|| a.category.cmp(&b.category))
            .then_with(|| a.resource_id.cmp(&b.resource_id))
    });

    let mut summary = ExceptionsSummary::default();
    for item in &items {
        match item.severity {
            ExceptionSeverity::Critical => summary.critical_count += 1,
            ExceptionSeverity::Warning => summary.warning_count += 1,
            ExceptionSeverity::Info => summary.info_count += 1,
        }
    }
    summary.total_count = summary.critical_count + summary.warning_count + summary.info_count;

    ExceptionsReport {
        items,
        summary,
        meta: ExceptionsMeta {
            as_of,
            generated_at: inputs.now,
            schema_version: EXCEPTIONS_SCHEMA_VERSION,
            functional_currency: inputs.functional_currency.to_ascii_uppercase(),
        },
    }
}

fn with_currency(currency: Option<String>, mut item: ExceptionItem) -> ExceptionItem {
    item.currency = currency;
    item
}

#[allow(clippy::too_many_arguments)]
fn make_item(
    category: ExceptionCategory,
    severity: ExceptionSeverity,
    title: String,
    amount_cents: Option<Cents>,
    due_date: Option<NaiveDate>,
    age_days: Option<i64>,
    count: Option<i64>,
    resource_type: ExceptionResourceType,
    resource_id: Uuid,
) -> ExceptionItem {
    let guidance = category.guidance();
    ExceptionItem {
        category,
        severity,
        title,
        amount_cents,
        currency: None,
        due_date,
        age_days,
        count,
        resource_type,
        resource_id,
        first_seen_at: None,
        last_seen_at: None,
        exception_age_days: None,
        why: guidance.why,
        next_step: guidance.next_step,
        suggested_actions: guidance.suggested_actions,
    }
}

fn append_overdue_ar_items(
    items: &mut Vec<ExceptionItem>,
    ar_aging: &ArAgingReport,
    pending_stripe_contact_ids: &HashSet<Uuid>,
    as_of: NaiveDate,
) {
    struct ContactGroup {
        name: String,
        total_due: Cents,
        oldest_due: NaiveDate,
        count: i64,
    }

    // One item per (customer, currency): cents of different currencies are
    // never added together.
    let mut by_contact: BTreeMap<(Uuid, String), ContactGroup> = BTreeMap::new();
    for group in &ar_aging.currencies {
        for inv in &group.invoices {
            if inv.balance_due_cents <= Cents::ZERO || inv.due_date >= as_of {
                continue;
            }
            if pending_stripe_contact_ids.contains(&inv.contact_id) {
                continue;
            }
            by_contact
                .entry((inv.contact_id, group.currency.to_ascii_uppercase()))
                .and_modify(|acc| {
                    acc.total_due = Cents(acc.total_due.0.saturating_add(inv.balance_due_cents.0));
                    if inv.due_date < acc.oldest_due {
                        acc.oldest_due = inv.due_date;
                    }
                    acc.count += 1;
                })
                .or_insert_with(|| ContactGroup {
                    name: inv.contact_name.clone(),
                    total_due: inv.balance_due_cents,
                    oldest_due: inv.due_date,
                    count: 1,
                });
        }
    }

    for ((contact_id, currency), grp) in by_contact {
        let max_age = (as_of - grp.oldest_due).num_days();
        let severity = if max_age > OVERDUE_AR_CRITICAL_AFTER_DAYS {
            ExceptionSeverity::Critical
        } else {
            ExceptionSeverity::Warning
        };
        let plural = if grp.count == 1 { "" } else { "s" };
        items.push(with_currency(
            Some(currency),
            make_item(
                ExceptionCategory::OverdueAr,
                severity,
                format!("{} has {} overdue invoice{plural}", grp.name, grp.count),
                Some(grp.total_due),
                Some(grp.oldest_due),
                Some(max_age),
                Some(grp.count),
                ExceptionResourceType::Contact,
                contact_id,
            ),
        ));
    }
}

// ── Health score & snapshot derivation ───────────────────────────────────────

/// Computes the deterministic health score:
/// `max(0, 100 - 15*critical - 5*warning - 1*info)`.
pub fn compute_health_score(critical: i32, warning: i32, info: i32) -> i32 {
    let c = critical.max(0).saturating_mul(SCORE_PENALTY_CRITICAL);
    let w = warning.max(0).saturating_mul(SCORE_PENALTY_WARNING);
    let i = info.max(0).saturating_mul(SCORE_PENALTY_INFO);
    100i32
        .saturating_sub(c)
        .saturating_sub(w)
        .saturating_sub(i)
        .clamp(0, 100)
}

/// Snapshot metrics derived purely from an [`ExceptionsReport`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HealthSnapshotData {
    pub snapshot_date: NaiveDate,
    pub health_score: i32,
    pub critical_count: i32,
    pub warning_count: i32,
    pub info_count: i32,
    pub total_count: i32,
    pub category_counts: BTreeMap<String, i32>,
    pub overdue_ar_total_cents: Cents,
}

/// Builds a daily snapshot record from an evaluated [`ExceptionsReport`].
pub fn build_snapshot_data(report: &ExceptionsReport, snapshot_date: NaiveDate) -> HealthSnapshotData {
    let mut category_counts: BTreeMap<String, i32> = BTreeMap::new();
    let mut overdue_ar_total: i64 = 0;

    for item in &report.items {
        *category_counts.entry(item.category.as_str().to_owned()).or_insert(0) += 1;
        if item.category == ExceptionCategory::OverdueAr
            && let Some(amt) = item.functional_amount(&report.meta.functional_currency)
        {
            overdue_ar_total = overdue_ar_total.saturating_add(amt.0);
        }
    }

    let health_score = compute_health_score(
        report.summary.critical_count,
        report.summary.warning_count,
        report.summary.info_count,
    );

    HealthSnapshotData {
        snapshot_date,
        health_score,
        critical_count: report.summary.critical_count,
        warning_count: report.summary.warning_count,
        info_count: report.summary.info_count,
        total_count: report.summary.total_count,
        category_counts,
        overdue_ar_total_cents: Cents(overdue_ar_total.max(0)),
    }
}

// ── Trends, Digest, and Process Insights ─────────────────────────────────────

/// Sighting row passed into trends & process insights computations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SightingRecord {
    pub category: String,
    pub resource_type: Option<String>,
    pub resource_id: Option<Uuid>,
    pub first_seen_at: DateTime<Utc>,
    pub last_seen_at: DateTime<Utc>,
}

/// Direction indicator for health and category trends.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrendDirection {
    Improving,
    Worsening,
    Stable,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HealthTimelinePoint {
    pub date: NaiveDate,
    pub health_score: i32,
    pub critical: i32,
    pub warning: i32,
    pub info: i32,
    pub total: i32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CategoryTrend {
    pub category: String,
    pub label: String,
    pub start_count: i32,
    pub end_count: i32,
    pub delta: i32,
    pub trend: TrendDirection,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RepeatOffender {
    pub category: String,
    pub resource_type: Option<String>,
    pub resource_id: Option<Uuid>,
    pub first_seen_at: DateTime<Utc>,
    pub last_seen_at: DateTime<Utc>,
    pub duration_days: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct EarlyWarning {
    pub category: String,
    pub trend: [i32; 3],
    pub delta: i32,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CategoryDelta {
    pub category: String,
    pub delta: i32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BiggestDriver {
    pub category: String,
    pub count: i32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WeeklyTrendDigest {
    pub period_start: NaiveDate,
    pub period_end: NaiveDate,
    pub health_start: i32,
    pub health_end: i32,
    pub health_delta: i32,
    pub direction: TrendDirection,
    pub improvements: Vec<CategoryDelta>,
    pub deteriorations: Vec<CategoryDelta>,
    pub overdue_ar_delta_cents: Cents,
    pub biggest_driver: Option<BiggestDriver>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TrendSummary {
    pub direction: TrendDirection,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub health_start: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub health_end: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub health_delta: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recent_avg: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prior_avg: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub period_days: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub biggest_driver: Option<BiggestDriver>,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TrendMeta {
    pub as_of: NaiveDate,
    pub period_days: i64,
    pub generated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ExceptionTrendsReport {
    pub health_timeline: Vec<HealthTimelinePoint>,
    pub category_trends: Vec<CategoryTrend>,
    pub repeat_offenders: Vec<RepeatOffender>,
    pub early_warnings: Vec<EarlyWarning>,
    pub digest: Option<WeeklyTrendDigest>,
    pub summary: TrendSummary,
    pub meta: TrendMeta,
}

/// Validates a requested `days` window (7..=90, defaulting to 30).
pub fn validate_trend_days(days: Option<i64>) -> Result<i64, String> {
    let d = days.unwrap_or(DEFAULT_TREND_DAYS);
    if !(MIN_TREND_DAYS..=MAX_TREND_DAYS).contains(&d) {
        return Err(format!("days must be between {MIN_TREND_DAYS} and {MAX_TREND_DAYS}"));
    }
    Ok(d)
}

/// Pure trend computation over chronological `snapshots` (ascending by
/// `snapshot_date`) and `sightings` seen within the lookback window.
pub fn compute_exception_trends(
    snapshots: &[HealthSnapshotData],
    sightings: &[SightingRecord],
    days: i64,
    as_of: NaiveDate,
    now: DateTime<Utc>,
) -> ExceptionTrendsReport {
    let mut sorted_snaps: Vec<&HealthSnapshotData> = snapshots.iter().collect();
    sorted_snaps.sort_by_key(|s| s.snapshot_date);

    let health_timeline: Vec<HealthTimelinePoint> = sorted_snaps
        .iter()
        .map(|s| HealthTimelinePoint {
            date: s.snapshot_date,
            health_score: s.health_score,
            critical: s.critical_count,
            warning: s.warning_count,
            info: s.info_count,
            total: s.total_count,
        })
        .collect();

    let category_trends = compute_category_trends(&sorted_snaps);
    let repeat_offenders = compute_repeat_offenders(sightings);
    let early_warnings = compute_early_warnings(&sorted_snaps);
    let digest = compute_weekly_trend_digest(&sorted_snaps);
    let summary = compute_trend_summary(&sorted_snaps, days);

    ExceptionTrendsReport {
        health_timeline,
        category_trends,
        repeat_offenders,
        early_warnings,
        digest,
        summary,
        meta: TrendMeta {
            as_of,
            period_days: days,
            generated_at: now,
        },
    }
}

fn compute_category_trends(snapshots: &[&HealthSnapshotData]) -> Vec<CategoryTrend> {
    if snapshots.len() < 2 {
        return Vec::new();
    }
    let first = snapshots.first().expect("len >= 2");
    let last = snapshots.last().expect("len >= 2");

    let mut all_cats: Vec<&String> = first
        .category_counts
        .keys()
        .chain(last.category_counts.keys())
        .collect();
    all_cats.sort();
    all_cats.dedup();

    all_cats
        .into_iter()
        .map(|cat| {
            let start_count = *first.category_counts.get(cat).unwrap_or(&0);
            let end_count = *last.category_counts.get(cat).unwrap_or(&0);
            let delta = end_count - start_count;
            let trend = if delta < 0 {
                TrendDirection::Improving
            } else if delta > 0 {
                TrendDirection::Worsening
            } else {
                TrendDirection::Stable
            };
            CategoryTrend {
                category: cat.clone(),
                label: humanize_category_name(cat),
                start_count,
                end_count,
                delta,
                trend,
            }
        })
        .collect()
}

fn compute_repeat_offenders(sightings: &[SightingRecord]) -> Vec<RepeatOffender> {
    let mut items: Vec<(i64, RepeatOffender)> = sightings
        .iter()
        .map(|s| {
            let secs = (s.last_seen_at - s.first_seen_at).num_seconds();
            let duration_days = (s.last_seen_at.date_naive() - s.first_seen_at.date_naive())
                .num_days()
                .max(0);
            (
                secs,
                RepeatOffender {
                    category: s.category.clone(),
                    resource_type: s.resource_type.clone(),
                    resource_id: s.resource_id,
                    first_seen_at: s.first_seen_at,
                    last_seen_at: s.last_seen_at,
                    duration_days,
                },
            )
        })
        .collect();

    items.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| a.1.category.cmp(&b.1.category))
            .then_with(|| a.1.resource_id.cmp(&b.1.resource_id))
    });

    items.into_iter().take(10).map(|(_, o)| o).collect()
}

fn compute_early_warnings(snapshots: &[&HealthSnapshotData]) -> Vec<EarlyWarning> {
    if snapshots.len() < 3 {
        return Vec::new();
    }
    let recent = &snapshots[snapshots.len() - 3..];
    let mut all_cats: Vec<&String> = recent.iter().flat_map(|s| s.category_counts.keys()).collect();
    all_cats.sort();
    all_cats.dedup();

    let mut warnings = Vec::new();
    for cat in all_cats {
        let c0 = *recent[0].category_counts.get(cat).unwrap_or(&0);
        let c1 = *recent[1].category_counts.get(cat).unwrap_or(&0);
        let c2 = *recent[2].category_counts.get(cat).unwrap_or(&0);
        if c0 < c1 && c1 < c2 {
            let delta = c2 - c0;
            warnings.push(EarlyWarning {
                category: cat.clone(),
                trend: [c0, c1, c2],
                delta,
                message: format!("{} rising: +{delta} over the last 3 days", humanize_category_name(cat)),
            });
        }
    }

    warnings.sort_by(|a, b| b.delta.cmp(&a.delta).then_with(|| a.category.cmp(&b.category)));
    warnings
}

fn find_biggest_driver(snapshots: &[&HealthSnapshotData]) -> Option<BiggestDriver> {
    let last = snapshots.last()?;
    last.category_counts
        .iter()
        .filter(|&(_, &c)| c > 0)
        .max_by(|(cat_a, count_a), (cat_b, count_b)| count_a.cmp(count_b).then_with(|| cat_b.cmp(cat_a)))
        .map(|(cat, &count)| BiggestDriver {
            category: cat.clone(),
            count,
        })
}

fn compute_weekly_trend_digest(snapshots: &[&HealthSnapshotData]) -> Option<WeeklyTrendDigest> {
    let start_idx = snapshots.len().saturating_sub(7);
    let week = &snapshots[start_idx..];
    if week.len() < 2 {
        return None;
    }

    let first = week.first().expect("len >= 2");
    let last = week.last().expect("len >= 2");
    let delta = last.health_score - first.health_score;

    let mut all_cats: Vec<&String> = first
        .category_counts
        .keys()
        .chain(last.category_counts.keys())
        .collect();
    all_cats.sort();
    all_cats.dedup();

    let mut improvements = Vec::new();
    let mut deteriorations = Vec::new();
    for cat in all_cats {
        let start_c = *first.category_counts.get(cat).unwrap_or(&0);
        let end_c = *last.category_counts.get(cat).unwrap_or(&0);
        let d = end_c - start_c;
        if d < 0 {
            improvements.push(CategoryDelta {
                category: cat.clone(),
                delta: d,
            });
        } else if d > 0 {
            deteriorations.push(CategoryDelta {
                category: cat.clone(),
                delta: d,
            });
        }
    }

    improvements.sort_by(|a, b| a.delta.cmp(&b.delta).then_with(|| a.category.cmp(&b.category)));
    improvements.truncate(3);

    deteriorations.sort_by(|a, b| b.delta.cmp(&a.delta).then_with(|| a.category.cmp(&b.category)));
    deteriorations.truncate(3);

    let ar_delta = Cents(
        last.overdue_ar_total_cents
            .0
            .saturating_sub(first.overdue_ar_total_cents.0),
    );
    let direction = if delta > 3 {
        TrendDirection::Improving
    } else if delta < -3 {
        TrendDirection::Worsening
    } else {
        TrendDirection::Stable
    };

    Some(WeeklyTrendDigest {
        period_start: first.snapshot_date,
        period_end: last.snapshot_date,
        health_start: first.health_score,
        health_end: last.health_score,
        health_delta: delta,
        direction,
        improvements,
        deteriorations,
        overdue_ar_delta_cents: ar_delta,
        biggest_driver: find_biggest_driver(snapshots),
    })
}

fn round1(value: f64) -> f64 {
    (value * 10.0).round() / 10.0
}

fn compute_trend_summary(snapshots: &[&HealthSnapshotData], days: i64) -> TrendSummary {
    if snapshots.len() < 2 {
        return TrendSummary {
            direction: TrendDirection::Unknown,
            health_start: None,
            health_end: None,
            health_delta: None,
            recent_avg: None,
            prior_avg: None,
            period_days: None,
            biggest_driver: None,
            message: "Not enough data yet".to_owned(),
        };
    }

    let first_score = snapshots.first().expect("len >= 2").health_score;
    let last_score = snapshots.last().expect("len >= 2").health_score;
    let delta = last_score - first_score;

    let recent_start = snapshots.len().saturating_sub(7);
    let recent = &snapshots[recent_start..];
    let prior_len = snapshots.len().saturating_sub(7).max(1);
    let prior = &snapshots[..prior_len];

    let recent_avg = round1(recent.iter().map(|s| f64::from(s.health_score)).sum::<f64>() / recent.len() as f64);
    let prior_avg = round1(prior.iter().map(|s| f64::from(s.health_score)).sum::<f64>() / prior.len() as f64);

    let direction = if delta > 5 {
        TrendDirection::Improving
    } else if delta < -5 {
        TrendDirection::Worsening
    } else {
        TrendDirection::Stable
    };

    let biggest_driver = find_biggest_driver(snapshots);
    let base = match direction {
        TrendDirection::Improving => format!("Health improved by {delta} points over the last {days} days."),
        TrendDirection::Worsening => format!("Health declined by {} points over the last {days} days.", delta.abs()),
        TrendDirection::Stable | TrendDirection::Unknown => {
            format!("Health has been stable over the last {days} days.")
        }
    };
    let message = match &biggest_driver {
        Some(drv) => {
            let label = drv.category.replace('_', " ");
            format!("{base} Biggest driver: {label} ({}).", drv.count)
        }
        None => base,
    };

    TrendSummary {
        direction,
        health_start: Some(first_score),
        health_end: Some(last_score),
        health_delta: Some(delta),
        recent_avg: Some(recent_avg),
        prior_avg: Some(prior_avg),
        period_days: Some(days),
        biggest_driver,
        message,
    }
}

// ── Health digest (`report.health_digest`) ───────────────────────────────────

/// One top category driver shown in `report.health_digest` and weekly digests.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HealthDriver {
    pub category: ExceptionCategory,
    pub label: String,
    pub count: i32,
    pub severity: ExceptionSeverity,
    pub total_cents: Cents,
}

/// Complete output of `report.health_digest`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct HealthDigestReport {
    pub health_score: i32,
    pub summary: ExceptionsSummary,
    pub drivers: Vec<HealthDriver>,
    pub early_warnings: Vec<EarlyWarning>,
    pub digest: Option<WeeklyTrendDigest>,
    pub health_timeline: Vec<HealthTimelinePoint>,
    pub meta: TrendMeta,
}

/// Extracts the top `limit` category drivers from an [`ExceptionsReport`],
/// ranked by worst severity in the category then descending item count.
pub fn compute_top_drivers(report: &ExceptionsReport, limit: usize) -> Vec<HealthDriver> {
    let mut grouped: BTreeMap<ExceptionCategory, (i32, ExceptionSeverity, i64)> = BTreeMap::new();
    for item in &report.items {
        let amt = item
            .functional_amount(&report.meta.functional_currency)
            .map_or(0, |c| c.0);
        grouped
            .entry(item.category)
            .and_modify(|(count, worst_sev, total)| {
                *count += 1;
                if item.severity.rank() < worst_sev.rank() {
                    *worst_sev = item.severity;
                }
                *total = total.saturating_add(amt);
            })
            .or_insert((1, item.severity, amt));
    }

    let mut drivers: Vec<HealthDriver> = grouped
        .into_iter()
        .map(|(category, (count, severity, total))| HealthDriver {
            category,
            label: category.label(),
            count,
            severity,
            total_cents: Cents(total),
        })
        .collect();

    drivers.sort_by(|a, b| {
        a.severity
            .rank()
            .cmp(&b.severity.rank())
            .then_with(|| b.count.cmp(&a.count))
            .then_with(|| a.category.cmp(&b.category))
    });
    drivers.truncate(limit);
    drivers
}

/// Pure builder for `report.health_digest` (no side effects).
pub fn compute_health_digest(exceptions: &ExceptionsReport, trends: &ExceptionTrendsReport) -> HealthDigestReport {
    let health_score = compute_health_score(
        exceptions.summary.critical_count,
        exceptions.summary.warning_count,
        exceptions.summary.info_count,
    );
    HealthDigestReport {
        health_score,
        summary: exceptions.summary,
        drivers: compute_top_drivers(exceptions, 5),
        early_warnings: trends.early_warnings.clone(),
        digest: trends.digest.clone(),
        health_timeline: trends.health_timeline.clone(),
        meta: trends.meta.clone(),
    }
}

// ── Process insights (`report.process_insights`) ─────────────────────────────

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CommonIssueInsight {
    pub category: String,
    pub label: String,
    pub total_appearances: i32,
    pub days_present: i32,
    pub days_in_period: i32,
    pub frequency_pct: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ResolutionVelocityInsight {
    pub category: String,
    pub label: String,
    pub resolved_count: i32,
    pub avg_resolution_days: f64,
    pub min_days: i64,
    pub max_days: i64,
    pub median_days: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RepeatOffenderCategoryInsight {
    pub category: String,
    pub label: String,
    pub days_present: i32,
    pub days_in_period: i32,
    pub persistence_pct: f64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UnresolvedDollarDriver {
    pub category: ExceptionCategory,
    pub label: String,
    pub total_cents: Cents,
    pub count: i32,
    pub severity: ExceptionSeverity,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ProcessInsightsReport {
    pub most_common_issues: Vec<CommonIssueInsight>,
    pub resolution_velocity: Vec<ResolutionVelocityInsight>,
    pub repeat_offender_categories: Vec<RepeatOffenderCategoryInsight>,
    pub unresolved_dollar_drivers: Vec<UnresolvedDollarDriver>,
    pub meta: TrendMeta,
}

/// Pure computation for `report.process_insights`.
pub fn compute_process_insights(
    snapshots: &[HealthSnapshotData],
    sightings: &[SightingRecord],
    exceptions: &ExceptionsReport,
    days: i64,
    as_of: NaiveDate,
    now: DateTime<Utc>,
) -> ProcessInsightsReport {
    let days_in_period = i32::try_from(snapshots.len()).unwrap_or(i32::MAX);

    // 1. Most common issues + 3. Repeat offender categories from snapshots.
    let mut totals: BTreeMap<&str, i32> = BTreeMap::new();
    let mut appearances: BTreeMap<&str, i32> = BTreeMap::new();
    for snap in snapshots {
        for (cat, &count) in &snap.category_counts {
            if count <= 0 {
                continue;
            }
            *totals.entry(cat.as_str()).or_insert(0) += count;
            *appearances.entry(cat.as_str()).or_insert(0) += 1;
        }
    }

    let mut most_common_issues: Vec<CommonIssueInsight> = if snapshots.is_empty() {
        Vec::new()
    } else {
        totals
            .iter()
            .map(|(&cat, &total_appearances)| {
                let days_present = *appearances.get(cat).unwrap_or(&0);
                CommonIssueInsight {
                    category: cat.to_owned(),
                    label: humanize_category_name(cat),
                    total_appearances,
                    days_present,
                    days_in_period,
                    frequency_pct: round1(f64::from(days_present) * 100.0 / f64::from(days_in_period)),
                }
            })
            .collect()
    };
    most_common_issues.sort_by(|a, b| {
        b.total_appearances
            .cmp(&a.total_appearances)
            .then_with(|| a.category.cmp(&b.category))
    });
    most_common_issues.truncate(5);

    let mut repeat_offender_categories: Vec<RepeatOffenderCategoryInsight> = if snapshots.is_empty() {
        Vec::new()
    } else {
        appearances
            .iter()
            .map(|(&cat, &days_present)| RepeatOffenderCategoryInsight {
                category: cat.to_owned(),
                label: humanize_category_name(cat),
                days_present,
                days_in_period,
                persistence_pct: round1(f64::from(days_present) * 100.0 / f64::from(days_in_period)),
            })
            .collect()
    };
    repeat_offender_categories.sort_by(|a, b| {
        b.days_present
            .cmp(&a.days_present)
            .then_with(|| a.category.cmp(&b.category))
    });
    repeat_offender_categories.truncate(5);

    // 2. Resolution velocity: sightings first seen within the period whose
    //    `last_seen_at` is at least 2 days before `now` (stopped appearing).
    let period_cutoff = now - Duration::days(days);
    let resolved_cutoff = now - Duration::days(RESOLVED_SIGHTING_AGE_DAYS);
    let mut by_category: BTreeMap<&str, Vec<i64>> = BTreeMap::new();
    for s in sightings {
        if s.first_seen_at >= period_cutoff && s.last_seen_at < resolved_cutoff {
            let dur = (s.last_seen_at.date_naive() - s.first_seen_at.date_naive())
                .num_days()
                .max(0);
            by_category.entry(s.category.as_str()).or_default().push(dur);
        }
    }

    let mut resolution_velocity: Vec<ResolutionVelocityInsight> = by_category
        .into_iter()
        .map(|(cat, mut durations)| {
            durations.sort_unstable();
            let resolved_count = i32::try_from(durations.len()).unwrap_or(i32::MAX);
            let sum: i64 = durations.iter().sum();
            let avg = round1(sum as f64 / durations.len() as f64);
            let min_days = *durations.first().unwrap_or(&0);
            let max_days = *durations.last().unwrap_or(&0);
            let mid = durations.len() / 2;
            let median_days = if durations.len() % 2 == 1 {
                durations[mid] as f64
            } else {
                round1((durations[mid - 1] + durations[mid]) as f64 / 2.0)
            };
            ResolutionVelocityInsight {
                category: cat.to_owned(),
                label: humanize_category_name(cat),
                resolved_count,
                avg_resolution_days: avg,
                min_days,
                max_days,
                median_days,
            }
        })
        .collect();
    resolution_velocity.sort_by(|a, b| {
        b.avg_resolution_days
            .total_cmp(&a.avg_resolution_days)
            .then_with(|| a.category.cmp(&b.category))
    });

    // 4. Unresolved dollar drivers (current exceptions with positive amount_cents).
    let mut dollar_by_cat: BTreeMap<ExceptionCategory, (i64, i32, ExceptionSeverity)> = BTreeMap::new();
    for item in &exceptions.items {
        let Some(amt) = item.functional_amount(&exceptions.meta.functional_currency) else {
            continue;
        };
        if amt <= Cents::ZERO {
            continue;
        }
        dollar_by_cat
            .entry(item.category)
            .and_modify(|(total, count, worst_sev)| {
                *total = total.saturating_add(amt.0);
                *count += 1;
                if item.severity.rank() < worst_sev.rank() {
                    *worst_sev = item.severity;
                }
            })
            .or_insert((amt.0, 1, item.severity));
    }

    let mut unresolved_dollar_drivers: Vec<UnresolvedDollarDriver> = dollar_by_cat
        .into_iter()
        .map(|(category, (total, count, severity))| UnresolvedDollarDriver {
            category,
            label: category.label(),
            total_cents: Cents(total),
            count,
            severity,
        })
        .collect();
    unresolved_dollar_drivers.sort_by(|a, b| {
        b.total_cents
            .cmp(&a.total_cents)
            .then_with(|| a.category.cmp(&b.category))
    });
    unresolved_dollar_drivers.truncate(5);

    ProcessInsightsReport {
        most_common_issues,
        resolution_velocity,
        repeat_offender_categories,
        unresolved_dollar_drivers,
        meta: TrendMeta {
            as_of,
            period_days: days,
            generated_at: now,
        },
    }
}

// ── Weekly health digest payload ─────────────────────────────────────────────

/// Top suggested action surfaced in the weekly health digest payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DigestSuggestedAction {
    pub label: &'static str,
    pub command: &'static str,
    pub description: &'static str,
    pub category: ExceptionCategory,
    pub category_label: String,
}

/// Pure data payload consumed by `digest.send_weekly_health` and
/// `WeeklyHealthDigestWorker` (#111 / #126).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct WeeklyHealthDigestPayload {
    pub company_name: String,
    pub generated_at: DateTime<Utc>,
    pub health_score: i32,
    pub direction: TrendDirection,
    pub health_delta: i32,
    pub summary: ExceptionsSummary,
    pub drivers: Vec<HealthDriver>,
    pub improvements: Vec<CategoryDelta>,
    pub deteriorations: Vec<CategoryDelta>,
    pub early_warnings: Vec<EarlyWarning>,
    pub suggested_actions: Vec<DigestSuggestedAction>,
    pub overdue_ar_delta_cents: Cents,
    pub subject_line: String,
}

/// Builds the structured weekly health digest payload for a company without
/// duplicating health scoring, driver ranking, or subject-line logic.
pub fn build_weekly_health_digest(
    company_name: impl Into<String>,
    exceptions: &ExceptionsReport,
    trends_7d: &ExceptionTrendsReport,
    now: DateTime<Utc>,
) -> WeeklyHealthDigestPayload {
    let health_score = compute_health_score(
        exceptions.summary.critical_count,
        exceptions.summary.warning_count,
        exceptions.summary.info_count,
    );
    let digest = trends_7d.digest.as_ref();
    let direction = digest.map_or(TrendDirection::Stable, |d| d.direction);
    let health_delta = digest.map_or(0, |d| d.health_delta);
    let improvements = digest.map_or_else(Vec::new, |d| d.improvements.clone());
    let deteriorations = digest.map_or_else(Vec::new, |d| d.deteriorations.clone());
    let overdue_ar_delta_cents = digest.map_or(Cents::ZERO, |d| d.overdue_ar_delta_cents);

    let mut seen: HashSet<(ExceptionCategory, &'static str)> = HashSet::new();
    let mut suggested_actions = Vec::new();
    'outer: for item in &exceptions.items {
        for action in item.suggested_actions {
            if seen.insert((item.category, action.command)) {
                suggested_actions.push(DigestSuggestedAction {
                    label: action.label,
                    command: action.command,
                    description: action.description,
                    category: item.category,
                    category_label: item.category.label(),
                });
                if suggested_actions.len() >= 3 {
                    break 'outer;
                }
            }
        }
    }

    let status_label = match direction {
        TrendDirection::Improving => "improving",
        TrendDirection::Worsening => "attention needed",
        TrendDirection::Stable | TrendDirection::Unknown => {
            if health_score >= 90 {
                "all clear"
            } else {
                "steady"
            }
        }
    };
    let subject_line = format!("Books Health Weekly: {health_score}, {status_label}");

    WeeklyHealthDigestPayload {
        company_name: company_name.into(),
        generated_at: now,
        health_score,
        direction,
        health_delta,
        summary: exceptions.summary,
        drivers: compute_top_drivers(exceptions, 3),
        improvements,
        deteriorations,
        early_warnings: trends_7d.early_warnings.clone(),
        suggested_actions,
        overdue_ar_delta_cents,
        subject_line,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use proptest::prelude::*;

    use crate::ar_aging::{
        AgingDateBasis, ArAgingCurrencyGroup, ArAgingCurrencyTotals, ArAgingInvoiceRow, ArAgingReport,
    };

    fn d(y: i32, m: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, day).unwrap()
    }

    #[test]
    fn foreign_currency_amounts_never_enter_functional_totals() {
        let item = |currency: &str, cents: i64| {
            with_currency(
                Some(currency.to_owned()),
                make_item(
                    ExceptionCategory::OverdueAr,
                    ExceptionSeverity::Warning,
                    "Northwind LLC has 1 overdue invoice".into(),
                    Some(Cents(cents)),
                    Some(d(2026, 6, 1)),
                    Some(14),
                    Some(1),
                    ExceptionResourceType::Contact,
                    Uuid::from_u128(7),
                ),
            )
        };
        let report = ExceptionsReport {
            items: vec![item("USD", 10_000), item("EUR", 5_000)],
            summary: ExceptionsSummary {
                critical_count: 0,
                warning_count: 2,
                info_count: 0,
                total_count: 2,
            },
            meta: ExceptionsMeta {
                as_of: d(2026, 6, 15),
                generated_at: Utc.with_ymd_and_hms(2026, 6, 15, 12, 0, 0).unwrap(),
                schema_version: EXCEPTIONS_SCHEMA_VERSION,
                functional_currency: "USD".into(),
            },
        };
        assert_eq!(
            build_snapshot_data(&report, d(2026, 6, 15)).overdue_ar_total_cents,
            Cents(10_000)
        );
        let drivers = compute_top_drivers(&report, 5);
        assert_eq!(drivers.len(), 1);
        assert_eq!(drivers[0].total_cents, Cents(10_000));
    }

    fn ts(y: i32, m: u32, day: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(y, m, day, 12, 0, 0).unwrap()
    }

    fn empty_ar_report(as_of: NaiveDate) -> ArAgingReport {
        ArAgingReport {
            as_of,
            date_basis: AgingDateBasis::DueDate,
            invoice_count: 0,
            without_ledger_entry: 0,
            issue_date_collapsed: false,
            issue_date_top_share: 0.0,
            currencies: Vec::new(),
            control_tie_out: None,
            warnings: Vec::new(),
        }
    }

    #[test]
    fn every_suggested_action_references_a_real_command() {
        for &cat in ExceptionCategory::ALL {
            let g = cat.guidance();
            assert!(!g.why.is_empty(), "{cat}: why must not be empty");
            assert!(!g.next_step.is_empty(), "{cat}: next_step must not be empty");
            assert!(
                !g.suggested_actions.is_empty(),
                "{cat}: suggested_actions must not be empty"
            );
            for action in g.suggested_actions {
                assert!(
                    crate::commands::find(action.command).is_some(),
                    "{cat}: suggested action command `{}` is not in the command registry",
                    action.command
                );
            }
        }
    }

    #[test]
    fn health_score_table_driven() {
        let cases = [
            (0, 0, 0, 100),
            (1, 0, 0, 85),
            (0, 1, 0, 95),
            (0, 0, 1, 99),
            (2, 3, 4, 51),
            (6, 2, 0, 0),
            (100, 100, 100, 0),
            (i32::MAX, 0, 0, 0),
            (-5, -2, -1, 100),
        ];
        for (c, w, i, expected) in cases {
            assert_eq!(
                compute_health_score(c, w, i),
                expected,
                "score({c}, {w}, {i}) != {expected}"
            );
        }
    }

    proptest! {
        #[test]
        fn health_score_is_bounded_and_monotone(
            c in 0i32..50,
            w in 0i32..50,
            i in 0i32..50,
        ) {
            let base = compute_health_score(c, w, i);
            prop_assert!((0..=100).contains(&base));
            prop_assert!(compute_health_score(c + 1, w, i) <= base);
            prop_assert!(compute_health_score(c, w + 1, i) <= base);
            prop_assert!(compute_health_score(c, w, i + 1) <= base);
        }
    }

    #[test]
    fn dismissal_validation_rules() {
        let today = d(2026, 6, 15);
        let id = Uuid::new_v4();

        // Default snooze = 7 days
        let snooze = validate_dismissal(
            "overdue_ar",
            Some("contact"),
            Some(id),
            DismissalAction::Snoozed,
            None,
            None,
            today,
        )
        .unwrap();
        assert_eq!(snooze.snooze_until, Some(d(2026, 6, 22)));

        // Past snooze_until refused
        let past = validate_dismissal(
            "overdue_ar",
            Some("contact"),
            Some(id),
            DismissalAction::Snoozed,
            None,
            Some(d(2026, 6, 14)),
            today,
        );
        assert_eq!(past.unwrap_err().code(), "snooze_until_in_past");

        // Reason required for invalidated_reconciliations and out_of_sync_assets when dismissed
        for cat in ["invalidated_reconciliations", "out_of_sync_assets"] {
            let err =
                validate_dismissal(cat, None, None, DismissalAction::Dismissed, Some("   "), None, today).unwrap_err();
            assert_eq!(err.code(), "reason_required");

            // Snoozing them without a reason is allowed (matches Rails)
            assert!(validate_dismissal(cat, None, None, DismissalAction::Snoozed, None, None, today).is_ok());

            // Dismissing with a reason succeeds
            let ok = validate_dismissal(
                cat,
                None,
                None,
                DismissalAction::Dismissed,
                Some("Verified with bank statement"),
                None,
                today,
            )
            .unwrap();
            assert_eq!(ok.reason.as_deref(), Some("Verified with bank statement"));
        }

        // Mismatched resource pair rejected
        let mismatch = validate_dismissal(
            "overdue_bills",
            Some("bill"),
            None,
            DismissalAction::Dismissed,
            None,
            None,
            today,
        );
        assert_eq!(mismatch.unwrap_err().code(), "mismatched_resource_pair");

        // Active check for snoozed vs dismissed
        assert!(is_dismissal_active(DismissalAction::Dismissed, None, today));
        assert!(is_dismissal_active(DismissalAction::Snoozed, Some(today), today));
        assert!(!is_dismissal_active(
            DismissalAction::Snoozed,
            Some(d(2026, 6, 14)),
            today
        ));
    }

    #[test]
    fn exceptions_grouping_severity_sorting_dismissals_and_sightings() {
        let today = d(2026, 6, 15);
        let now = ts(2026, 6, 15);
        let cust_old = Uuid::new_v4();
        let cust_recent = Uuid::new_v4();
        let cust_stripe_pending = Uuid::new_v4();
        let bill_overdue = Uuid::new_v4();
        let bill_soon = Uuid::new_v4();
        let feed_id = Uuid::new_v4();
        let conn_broken = Uuid::new_v4();
        let conn_stalled = Uuid::new_v4();

        let ar_report = ArAgingReport {
            as_of: today,
            date_basis: AgingDateBasis::DueDate,
            invoice_count: 4,
            without_ledger_entry: 0,
            issue_date_collapsed: false,
            issue_date_top_share: 0.0,
            currencies: vec![ArAgingCurrencyGroup {
                currency: "USD".into(),
                totals: ArAgingCurrencyTotals::default(),
                customers: Vec::new(),
                invoices: vec![
                    ArAgingInvoiceRow {
                        invoice_id: Uuid::new_v4(),
                        invoice_number: Some("INV-001".into()),
                        contact_id: cust_old,
                        contact_name: "Northwind LLC".into(),
                        issue_date: d(2026, 4, 1),
                        due_date: d(2026, 5, 1), // 45 days overdue -> critical
                        currency: "USD".into(),
                        total_cents: Cents(50_000),
                        applied_payment_cents: Cents::ZERO,
                        applied_credit_cents: Cents::ZERO,
                        balance_due_cents: Cents(50_000),
                        days_past_due: 45,
                        bucket: crate::ar_aging::AgingBucket::Days31To60,
                        gl_recorded: true,
                        journal_entry_id: None,
                    },
                    ArAgingInvoiceRow {
                        invoice_id: Uuid::new_v4(),
                        invoice_number: Some("INV-002".into()),
                        contact_id: cust_recent,
                        contact_name: "Harbor Supply".into(),
                        issue_date: d(2026, 5, 25),
                        due_date: d(2026, 6, 5), // 10 days overdue -> warning
                        currency: "USD".into(),
                        total_cents: Cents(10_000),
                        applied_payment_cents: Cents::ZERO,
                        applied_credit_cents: Cents::ZERO,
                        balance_due_cents: Cents(10_000),
                        days_past_due: 10,
                        bucket: crate::ar_aging::AgingBucket::Days1To30,
                        gl_recorded: true,
                        journal_entry_id: None,
                    },
                    ArAgingInvoiceRow {
                        invoice_id: Uuid::new_v4(),
                        invoice_number: Some("INV-003".into()),
                        contact_id: cust_recent,
                        contact_name: "Harbor Supply".into(),
                        issue_date: d(2026, 6, 1),
                        due_date: d(2026, 6, 10), // grouped with INV-002
                        currency: "USD".into(),
                        total_cents: Cents(20_000),
                        applied_payment_cents: Cents::ZERO,
                        applied_credit_cents: Cents::ZERO,
                        balance_due_cents: Cents(20_000),
                        days_past_due: 5,
                        bucket: crate::ar_aging::AgingBucket::Days1To30,
                        gl_recorded: true,
                        journal_entry_id: None,
                    },
                    ArAgingInvoiceRow {
                        invoice_id: Uuid::new_v4(),
                        invoice_number: Some("INV-004".into()),
                        contact_id: cust_stripe_pending,
                        contact_name: "Pending Stripe Co".into(),
                        issue_date: d(2026, 5, 1),
                        due_date: d(2026, 5, 10),
                        currency: "USD".into(),
                        total_cents: Cents(25_000),
                        applied_payment_cents: Cents::ZERO,
                        applied_credit_cents: Cents::ZERO,
                        balance_due_cents: Cents(25_000),
                        days_past_due: 36,
                        bucket: crate::ar_aging::AgingBucket::Days31To60,
                        gl_recorded: true,
                        journal_entry_id: None,
                    },
                ],
                unapplied_payments: Vec::new(),
                unapplied_credit_notes: Vec::new(),
            }],
            control_tie_out: None,
            warnings: Vec::new(),
        };

        let pending_stripe: HashSet<Uuid> = [cust_stripe_pending].into_iter().collect();
        let open_bills = vec![
            BillExceptionInput {
                id: bill_overdue,
                bill_number: Some("BILL-10".into()),
                due_date: d(2026, 6, 10),
                balance_due_cents: Cents(30_000),
                currency: "USD".into(),
            },
            BillExceptionInput {
                id: bill_soon,
                bill_number: Some("BILL-11".into()),
                due_date: d(2026, 6, 18),
                balance_due_cents: Cents(15_000),
                currency: "USD".into(),
            },
        ];
        let disconnected = vec![
            DisconnectedFeedItem {
                connection_id: conn_broken,
                name: "Primary Checking".into(),
                provider: crate::connection::Provider::StripeFc,
                status: crate::connection::ConnectionStatus::Error,
                severity: InvariantSeverity::Critical,
                broken: true,
                stalled: false,
                last_synced_at: Some(ts(2026, 6, 5)),
                last_error: Some("token expired".into()),
                age_days: Some(10),
                title: "Stripe connection needs reconnecting".into(),
            },
            DisconnectedFeedItem {
                connection_id: conn_stalled,
                name: "Savings Feed".into(),
                provider: crate::connection::Provider::Mercury,
                status: crate::connection::ConnectionStatus::Active,
                severity: InvariantSeverity::Warning,
                broken: false,
                stalled: true,
                last_synced_at: Some(ts(2026, 6, 1)),
                last_error: None,
                age_days: Some(14),
                title: "Mercury feed hasn't synced in 14 days".into(),
            },
        ];
        let pending_bank = vec![PendingBankTxnGroupInput {
            feed_account_id: feed_id,
            feed_account_name: "Checking 1234".into(),
            account_id: None,
            pending_count: 3,
        }];

        let mut sightings = HashMap::new();
        sightings.insert(
            ExceptionKey::for_resource(
                ExceptionCategory::OverdueBills,
                ExceptionResourceType::Bill,
                bill_overdue,
            ),
            SightingTimestamps {
                first_seen_at: ts(2026, 6, 11),
                last_seen_at: now,
            },
        );

        let dismissals = HashSet::new();
        let report = build_exceptions_report(&ExceptionsInputs {
            as_of: today,
            now,
            functional_currency: "USD",
            ar_aging: &ar_report,
            pending_stripe_contact_ids: &pending_stripe,
            open_bills: &open_bills,
            bank_balance_drift: &[],
            balance_check_unavailable: &[],
            disconnected_feeds: &disconnected,
            pending_bank_txns: &pending_bank,
            stale_draft_entries: &[],
            overdue_scheduled_invoices: &[],
            overdue_scheduled_entries: &[],
            invalidated_reconciliations: &[],
            out_of_sync_assets: &[],
            active_dismissals: &dismissals,
            sightings: &sightings,
            missing_receipt_backup: &[],
            balance_check_mismatches: &[],
        });

        // Pending Stripe contact excluded; Harbor Supply grouped to 1 item ($300)
        let ar_items: Vec<&ExceptionItem> = report
            .items
            .iter()
            .filter(|i| i.category == ExceptionCategory::OverdueAr)
            .collect();
        assert_eq!(ar_items.len(), 2);
        assert_eq!(ar_items[0].resource_id, cust_old);
        assert_eq!(ar_items[0].severity, ExceptionSeverity::Critical);
        assert_eq!(ar_items[1].resource_id, cust_recent);
        assert_eq!(ar_items[1].severity, ExceptionSeverity::Warning);
        assert_eq!(ar_items[1].count, Some(2));
        assert_eq!(ar_items[1].amount_cents, Some(Cents(30_000)));

        // Severity ordering: critical (3) before warning (3) before info (1)
        let ranks: Vec<u8> = report.items.iter().map(|i| i.severity.rank()).collect();
        let mut sorted = ranks.clone();
        sorted.sort();
        assert_eq!(ranks, sorted);
        assert_eq!(report.summary.critical_count, 3);
        assert_eq!(report.summary.warning_count, 3);
        assert_eq!(report.summary.info_count, 1);
        assert_eq!(report.summary.total_count, 7);

        // Sighting age attached
        let bill_item = report.items.iter().find(|i| i.resource_id == bill_overdue).unwrap();
        assert_eq!(bill_item.exception_age_days, Some(4));

        // Dismissing hides matching item
        let active_dismissals: HashSet<ExceptionKey> = [ExceptionKey::for_resource(
            ExceptionCategory::OverdueBills,
            ExceptionResourceType::Bill,
            bill_overdue,
        )]
        .into_iter()
        .collect();
        let filtered = build_exceptions_report(&ExceptionsInputs {
            as_of: today,
            now,
            functional_currency: "USD",
            ar_aging: &ar_report,
            pending_stripe_contact_ids: &pending_stripe,
            open_bills: &open_bills,
            bank_balance_drift: &[],
            balance_check_unavailable: &[],
            disconnected_feeds: &disconnected,
            pending_bank_txns: &pending_bank,
            stale_draft_entries: &[],
            overdue_scheduled_invoices: &[],
            overdue_scheduled_entries: &[],
            invalidated_reconciliations: &[],
            out_of_sync_assets: &[],
            active_dismissals: &active_dismissals,
            sightings: &sightings,
            missing_receipt_backup: &[],
            balance_check_mismatches: &[],
        });
        assert_eq!(filtered.summary.total_count, 6);
        assert!(filtered.items.iter().all(|i| i.resource_id != bill_overdue));
    }

    #[test]
    fn early_warnings_detect_strictly_increasing_three_day_trends() {
        let today = d(2026, 6, 15);
        let now = ts(2026, 6, 15);
        let snaps = vec![
            HealthSnapshotData {
                snapshot_date: d(2026, 6, 13),
                health_score: 90,
                critical_count: 0,
                warning_count: 2,
                info_count: 0,
                total_count: 2,
                category_counts: BTreeMap::from([("pending_bank_txn".into(), 1), ("overdue_ar".into(), 2)]),
                overdue_ar_total_cents: Cents(10_000),
            },
            HealthSnapshotData {
                snapshot_date: d(2026, 6, 14),
                health_score: 85,
                critical_count: 0,
                warning_count: 3,
                info_count: 0,
                total_count: 3,
                category_counts: BTreeMap::from([("pending_bank_txn".into(), 2), ("overdue_ar".into(), 2)]),
                overdue_ar_total_cents: Cents(10_000),
            },
            HealthSnapshotData {
                snapshot_date: d(2026, 6, 15),
                health_score: 80,
                critical_count: 0,
                warning_count: 4,
                info_count: 0,
                total_count: 4,
                category_counts: BTreeMap::from([("pending_bank_txn".into(), 4), ("overdue_ar".into(), 2)]),
                overdue_ar_total_cents: Cents(10_000),
            },
        ];

        let trends = compute_exception_trends(&snaps, &[], 30, today, now);
        assert_eq!(trends.early_warnings.len(), 1);
        assert_eq!(trends.early_warnings[0].category, "pending_bank_txn");
        assert_eq!(trends.early_warnings[0].trend, [1, 2, 4]);
        assert_eq!(trends.early_warnings[0].delta, 3);
    }

    #[test]
    fn weekly_health_digest_payload_builds_subject_and_top_actions() {
        let today = d(2026, 6, 15);
        let now = ts(2026, 6, 15);
        let ar = empty_ar_report(today);
        let empty_uuids = HashSet::new();
        let empty_keys = HashSet::new();
        let empty_map = HashMap::new();
        let empty_exceptions = build_exceptions_report(&ExceptionsInputs {
            as_of: today,
            now,
            functional_currency: "USD",
            ar_aging: &ar,
            pending_stripe_contact_ids: &empty_uuids,
            open_bills: &[],
            bank_balance_drift: &[],
            balance_check_unavailable: &[],
            disconnected_feeds: &[],
            pending_bank_txns: &[],
            stale_draft_entries: &[],
            overdue_scheduled_invoices: &[],
            overdue_scheduled_entries: &[],
            invalidated_reconciliations: &[],
            out_of_sync_assets: &[],
            active_dismissals: &empty_keys,
            sightings: &empty_map,
            missing_receipt_backup: &[],
            balance_check_mismatches: &[],
        });
        let trends = compute_exception_trends(&[], &[], 7, today, now);
        let payload = build_weekly_health_digest("Northwind LLC", &empty_exceptions, &trends, now);
        assert_eq!(payload.health_score, 100);
        assert_eq!(payload.subject_line, "Books Health Weekly: 100, all clear");
    }

    #[test]
    fn missing_receipt_backup_integrates_with_ranking_dismissals_sightings_and_health_score() {
        let today = d(2026, 7, 20);
        let now = ts(2026, 7, 20);
        let ar = empty_ar_report(today);
        let empty_uuids = HashSet::new();
        let txn_info = Uuid::new_v4();
        let txn_warn = Uuid::new_v4();
        let conn_broken = Uuid::new_v4();

        let missing = vec![
            MissingReceiptException {
                transaction_id: txn_info,
                severity: ExceptionSeverity::Info,
                title: "Receipt missing for Northwind Depot".into(),
                amount_cents: Cents(14_200),
                posted_on: d(2026, 7, 15),
                age_days: 5,
            },
            MissingReceiptException {
                transaction_id: txn_warn,
                // Even if a caller passed Critical, build_exceptions_report caps at Warning.
                severity: ExceptionSeverity::Critical,
                title: "Receipt missing for Harbor Supply".into(),
                amount_cents: Cents(85_000),
                posted_on: d(2026, 7, 1),
                age_days: 19,
            },
        ];
        let disconnected = vec![DisconnectedFeedItem {
            connection_id: conn_broken,
            name: "Primary Settlement Feed".into(),
            provider: crate::connection::Provider::StripeBalance,
            status: crate::connection::ConnectionStatus::Error,
            severity: InvariantSeverity::Critical,
            broken: true,
            stalled: false,
            last_synced_at: Some(ts(2026, 7, 10)),
            last_error: Some("token expired".into()),
            age_days: Some(10),
            title: "Stripe connection needs reconnecting".into(),
        }];

        let mut sightings = HashMap::new();
        sightings.insert(
            ExceptionKey::for_resource(
                ExceptionCategory::MissingReceiptBackup,
                ExceptionResourceType::ImportedTransaction,
                txn_warn,
            ),
            SightingTimestamps {
                first_seen_at: ts(2026, 7, 16),
                last_seen_at: now,
            },
        );
        let dismissals = HashSet::new();

        let report = build_exceptions_report(&ExceptionsInputs {
            as_of: today,
            now,
            functional_currency: "USD",
            ar_aging: &ar,
            pending_stripe_contact_ids: &empty_uuids,
            open_bills: &[],
            bank_balance_drift: &[],
            balance_check_unavailable: &[],
            disconnected_feeds: &disconnected,
            pending_bank_txns: &[],
            stale_draft_entries: &[],
            overdue_scheduled_invoices: &[],
            overdue_scheduled_entries: &[],
            invalidated_reconciliations: &[],
            out_of_sync_assets: &[],
            active_dismissals: &dismissals,
            sightings: &sightings,
            missing_receipt_backup: &missing,
            balance_check_mismatches: &[],
        });

        assert_eq!(report.summary.critical_count, 1);
        assert_eq!(report.summary.warning_count, 1);
        assert_eq!(report.summary.info_count, 1);
        // Critical broken feed ranks first, warning receipt second, info receipt third.
        assert_eq!(report.items[0].category, ExceptionCategory::DisconnectedFeed);
        assert_eq!(report.items[1].category, ExceptionCategory::MissingReceiptBackup);
        assert_eq!(report.items[1].severity, ExceptionSeverity::Warning);
        assert_eq!(
            report.items[1].resource_type,
            ExceptionResourceType::ImportedTransaction
        );
        assert_eq!(report.items[1].resource_id, txn_warn);
        assert_eq!(report.items[1].exception_age_days, Some(4));
        assert_eq!(report.items[2].category, ExceptionCategory::MissingReceiptBackup);
        assert_eq!(report.items[2].severity, ExceptionSeverity::Info);
        assert_eq!(report.items[2].resource_id, txn_info);

        // Health score: 100 - 15 (critical feed) - 5 (warning receipt) - 1 (info receipt) = 79.
        let snap = build_snapshot_data(&report, today);
        assert_eq!(snap.health_score, 79);
        assert_eq!(snap.category_counts.get("missing_receipt_backup"), Some(&2));

        // Info-only gap lowers score by 1, never like a 15-point critical ledger error.
        let info_only_score = compute_health_score(0, 0, 1);
        assert_eq!(info_only_score, 99);
    }
}
