//! Pure cash-basis accounting transformation (issues #39 and #242).
//!
//! No I/O, no clock, and no database. Turns posted/reversed accrual journal
//! lines plus payment, credit-note, bill, and debit-note applications into
//! balanced cash-basis lines:
//!
//! 1. **Invoice, bill, credit-note, and debit-note posting entries** (and any
//!    reversals of them) are excluded. Unapplied invoices, bills, credit notes,
//!    and debit notes therefore have zero effect on the cash P&L or balance
//!    sheet.
//! 2. **Every other entry's non-AR/AP lines** are kept as-is on their own
//!    `entry_date` (preserving `entry_type` so closing entries stay out of P&L
//!    while closing retained earnings on as-of statements).
//! 3. **Applications** (customer payment applications, credit note applications,
//!    vendor bill applications, and vendor debit note applications, each dated
//!    on its `applied_on` accounting date) bring back the source invoice's or
//!    bill's non-AR/AP lines prorated in exact integer cents via
//!    largest-remainder allocation (no floats), each carrying synthetic lineage
//!    to its source journal line and application. Credit-note and debit-note
//!    applications simultaneously prorate their own note's non-AR/AP lines so
//!    both sides balance directly on `applied_on`.
//! 4. **Voided applications (#242):** An application stays in effect for every
//!    report date on or after `applied_on` and strictly before `voided_on`; on
//!    `voided_on`, an equal-and-opposite reversal is recognised (matching the
//!    one inclusion rule for posted/reversed journal entries) so closed periods
//!    never change when an application is voided later.
//! 5. **The orphan rule (non-negotiable):** AR/AP lines on non-document entries
//!    (such as a bank row categorized directly to A/R or A/P, or an unapplied
//!    or partly applied payment) are never dropped one-sided. Their net
//!    unapplied amount is routed to a synthetic
//!    `"Unapplied payments (customer)"` liability account (`UNAPPLIED-AR`) or
//!    `"Unapplied payments (vendor)"` asset account (`UNAPPLIED-AP`), offset by
//!    each payment/bill application's balancing entry (and restored on
//!    `voided_on`). Wherever every AR/AP movement has an application behind it,
//!    the unapplied bucket nets to zero and is omitted; wherever unapplied or
//!    orphan cash remains, it appears on the synthetic unapplied account so
//!    cash-basis trial balances and balance sheets always tie.

use std::collections::{BTreeMap, HashMap, HashSet};

use chrono::NaiveDate;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::Cents;
use crate::account::{AccountSubType, AccountType, NormalBalance};
use crate::general_ledger::PostedDetailLine;
use crate::ledger::{AccountTotals, EntryStatus, EntryType, LedgerError, PostedLine, Side, TrialBalanceAccount};
use crate::profit_loss::{GroupedPostedLine, ProfitLossAccount};

/// Deterministic synthetic account UUID for unapplied customer payments
/// (liability, credit-normal). Uses RFC 4122 v4 layout with fixed payload so it
/// never collides with UUIDv7 database IDs.
pub const UNAPPLIED_CUSTOMER_PAYMENTS_ACCOUNT_ID: Uuid = Uuid::from_u128(0x0000_0000_0000_4000_8000_0000_0000_0001);

/// Deterministic synthetic account UUID for unapplied vendor prepayments
/// (asset, debit-normal). Uses RFC 4122 v4 layout with fixed payload so it
/// never collides with UUIDv7 database IDs.
pub const UNAPPLIED_VENDOR_PREPAYMENTS_ACCOUNT_ID: Uuid = Uuid::from_u128(0x0000_0000_0000_4000_8000_0000_0000_0002);

/// Synthetic account number for unapplied customer payments.
pub const UNAPPLIED_CUSTOMER_PAYMENTS_NUMBER: &str = "UNAPPLIED-AR";

/// Synthetic account name for unapplied customer payments.
pub const UNAPPLIED_CUSTOMER_PAYMENTS_NAME: &str = "Unapplied payments (customer)";

/// Synthetic account number for unapplied vendor prepayments.
pub const UNAPPLIED_VENDOR_PREPAYMENTS_NUMBER: &str = "UNAPPLIED-AP";

/// Synthetic account name for unapplied vendor prepayments.
pub const UNAPPLIED_VENDOR_PREPAYMENTS_NAME: &str = "Unapplied payments (vendor)";

/// Synthetic journal entry ID used for aggregated per-date unapplied-payments
/// balancing lines in general ledger views.
const UNAPPLIED_SYNTHETIC_ENTRY_NAMESPACE: &[u8] = b"visibooks:cash_basis:unapplied_entry:v1";
const UNAPPLIED_SYNTHETIC_LINE_NAMESPACE: &[u8] = b"visibooks:cash_basis:unapplied_line:v1";
const APPLICATION_SYNTHETIC_LINE_NAMESPACE: &[u8] = b"visibooks:cash_basis:application_line:v1";
const APPLICATION_REVERSAL_SYNTHETIC_LINE_NAMESPACE: &[u8] = b"visibooks:cash_basis:application_reversal_line:v1";

/// Returns the synthetic liability account holding unapplied customer money on
/// cash-basis statements.
pub fn unapplied_customer_payments_account() -> TrialBalanceAccount {
    TrialBalanceAccount {
        id: UNAPPLIED_CUSTOMER_PAYMENTS_ACCOUNT_ID,
        number: UNAPPLIED_CUSTOMER_PAYMENTS_NUMBER.to_owned(),
        name: UNAPPLIED_CUSTOMER_PAYMENTS_NAME.to_owned(),
        account_type: AccountType::Liability,
        normal_balance: NormalBalance::Credit,
        active: true,
    }
}

/// Returns the synthetic asset account holding unapplied vendor prepayments on
/// cash-basis statements.
pub fn unapplied_vendor_prepayments_account() -> TrialBalanceAccount {
    TrialBalanceAccount {
        id: UNAPPLIED_VENDOR_PREPAYMENTS_ACCOUNT_ID,
        number: UNAPPLIED_VENDOR_PREPAYMENTS_NUMBER.to_owned(),
        name: UNAPPLIED_VENDOR_PREPAYMENTS_NAME.to_owned(),
        account_type: AccountType::Asset,
        normal_balance: NormalBalance::Debit,
        active: true,
    }
}

/// Returns a copy of `accounts` with the two synthetic unapplied-payments
/// accounts appended (when not already present).
pub fn accounts_with_synthetic(accounts: &[TrialBalanceAccount]) -> Vec<TrialBalanceAccount> {
    let mut out = accounts.to_vec();
    if !out.iter().any(|a| a.id == UNAPPLIED_CUSTOMER_PAYMENTS_ACCOUNT_ID) {
        out.push(unapplied_customer_payments_account());
    }
    if !out.iter().any(|a| a.id == UNAPPLIED_VENDOR_PREPAYMENTS_ACCOUNT_ID) {
        out.push(unapplied_vendor_prepayments_account());
    }
    out
}

/// Returns a copy of `accounts` with the two synthetic unapplied-payments
/// accounts appended as [`ProfitLossAccount`]s so P&L calculations recognize
/// them (and exclude them as balance-sheet accounts rather than rejecting them
/// as unknown account IDs).
pub fn pl_accounts_with_synthetic(accounts: &[ProfitLossAccount]) -> Vec<ProfitLossAccount> {
    let mut out = accounts.to_vec();
    if !out.iter().any(|a| a.id == UNAPPLIED_CUSTOMER_PAYMENTS_ACCOUNT_ID) {
        out.push(ProfitLossAccount::from(&unapplied_customer_payments_account()));
    }
    if !out.iter().any(|a| a.id == UNAPPLIED_VENDOR_PREPAYMENTS_ACCOUNT_ID) {
        out.push(ProfitLossAccount::from(&unapplied_vendor_prepayments_account()));
    }
    out
}

/// Resolves a synthetic unapplied-payments account by ID or account number
/// (case-insensitive) for cash-basis general ledger and account activity
/// drill-downs.
pub fn resolve_synthetic_account(
    account_id: Option<Uuid>,
    account_number: Option<&str>,
) -> Option<TrialBalanceAccount> {
    if let Some(id) = account_id {
        if id == UNAPPLIED_CUSTOMER_PAYMENTS_ACCOUNT_ID {
            return Some(unapplied_customer_payments_account());
        }
        if id == UNAPPLIED_VENDOR_PREPAYMENTS_ACCOUNT_ID {
            return Some(unapplied_vendor_prepayments_account());
        }
    }
    if let Some(num) = account_number {
        let trimmed = num.trim();
        if trimmed.eq_ignore_ascii_case(UNAPPLIED_CUSTOMER_PAYMENTS_NUMBER) {
            return Some(unapplied_customer_payments_account());
        }
        if trimmed.eq_ignore_ascii_case(UNAPPLIED_VENDOR_PREPAYMENTS_NUMBER) {
            return Some(unapplied_vendor_prepayments_account());
        }
    }
    None
}

/// Returns true if `account_id` is one of the synthetic cash-basis unapplied
/// accounts.
pub const fn is_unapplied_account(account_id: Uuid) -> bool {
    account_id.as_u128() == UNAPPLIED_CUSTOMER_PAYMENTS_ACCOUNT_ID.as_u128()
        || account_id.as_u128() == UNAPPLIED_VENDOR_PREPAYMENTS_ACCOUNT_ID.as_u128()
}

/// Type of application event that synthesized a cash-basis line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CashBasisApplicationKind {
    PaymentApplication,
    CreditNoteApplication,
    BillApplication,
    DebitNoteApplication,
}

impl CashBasisApplicationKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            CashBasisApplicationKind::PaymentApplication => "payment_application",
            CashBasisApplicationKind::CreditNoteApplication => "credit_note_application",
            CashBasisApplicationKind::BillApplication => "bill_application",
            CashBasisApplicationKind::DebitNoteApplication => "debit_note_application",
        }
    }

    const fn is_receivable(self) -> bool {
        matches!(
            self,
            CashBasisApplicationKind::PaymentApplication | CashBasisApplicationKind::CreditNoteApplication
        )
    }
}

/// Persisted provenance attached to every synthetic cash-basis line synthesized
/// from an invoice or bill application.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CashBasisLineage {
    pub source_journal_line_id: Uuid,
    pub source_journal_entry_id: Uuid,
    pub application_type: CashBasisApplicationKind,
    pub application_id: Uuid,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub payment_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub credit_note_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vendor_payment_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub debit_note_id: Option<Uuid>,
    pub applied_amount: Cents,
    pub source_total: Cents,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_reversal: bool,
}

/// Minimal account classification needed by the cash-basis transform.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CashBasisAccountMeta {
    pub id: Uuid,
    pub sub_type: Option<AccountSubType>,
}

/// One accrual journal line loaded via the single report inclusion rule
/// (`status IN ('posted', 'reversed')`, all entry types).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccrualLine {
    pub id: Uuid,
    pub journal_entry_id: Uuid,
    pub reversal_of_id: Option<Uuid>,
    pub account_id: Uuid,
    pub side: Side,
    pub amount: Cents,
    pub entry_date: NaiveDate,
    pub status: EntryStatus,
    pub entry_type: EntryType,
    pub line_memo: Option<String>,
    pub entry_memo: Option<String>,
    pub contact_id: Option<Uuid>,
    pub position: i32,
    /// Whether this individual journal line matches the caller's optional
    /// segment filter (`true` when no segment filter is active).
    pub matches_segment_filter: bool,
    /// Optional segment assignment for P&L `group_by = segment_type`.
    pub group_segment_id: Option<Uuid>,
}

/// One application event (customer payment, credit note, vendor bill payment,
/// or vendor debit note) that triggers cash-basis recognition on `cash_date`
/// (`applied_on`) and, if later voided, an equal-and-opposite reversal on
/// `voided_on`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CashBasisApplication {
    pub kind: CashBasisApplicationKind,
    pub application_id: Uuid,
    /// `payment_id` for [`CashBasisApplicationKind::PaymentApplication`],
    /// `credit_note_id` for [`CashBasisApplicationKind::CreditNoteApplication`],
    /// `vendor_payment_id` for [`CashBasisApplicationKind::BillApplication`], or
    /// `debit_note_id` for [`CashBasisApplicationKind::DebitNoteApplication`].
    pub parent_id: Uuid,
    /// `invoices.journal_entry_id` or `bills.journal_entry_id`.
    pub source_journal_entry_id: Uuid,
    /// Document total (`invoices.total_cents` or `bills.total_cents`).
    pub source_total: Cents,
    /// For credit-note and debit-note applications: the note's posting
    /// `journal_entry_id`, prorated alongside the invoice/bill on `cash_date`
    /// (and reversed on `voided_on`) instead of hitting cash P&L while unapplied.
    pub counterpart_journal_entry_id: Option<Uuid>,
    /// Credit note or debit note total (`credit_notes.total_cents` or
    /// `debit_notes.total_cents`), paired with `counterpart_journal_entry_id`.
    pub counterpart_total: Option<Cents>,
    /// Applied amount (`amount_cents > 0`).
    pub applied_amount: Cents,
    /// Cash-basis recognition date (`applied_on`).
    pub cash_date: NaiveDate,
    /// Accounting date on which the application was voided, if voided.
    /// The application stays active for every report date `< voided_on` and
    /// its reversal is recognised on `voided_on`.
    pub voided_on: Option<NaiveDate>,
}

/// Optional report-level dimension filters applied after proration so prorated
/// amounts always match the unfiltered statement.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct CashBasisFilter {
    pub contact_id: Option<Uuid>,
    pub segment_filtered: bool,
}

/// Complete input to [`transform_to_cash_basis`].
#[derive(Debug, Clone)]
pub struct CashBasisInput {
    pub accounts: Vec<CashBasisAccountMeta>,
    pub lines: Vec<AccrualLine>,
    /// Journal entry IDs created by invoice posting (`invoices.journal_entry_id`).
    pub invoice_entry_ids: HashSet<Uuid>,
    /// Journal entry IDs created by bill posting (`bills.journal_entry_id`).
    pub bill_entry_ids: HashSet<Uuid>,
    /// Journal entry IDs created by credit note posting (`credit_notes.journal_entry_id`).
    pub credit_note_entry_ids: HashSet<Uuid>,
    /// Journal entry IDs created by debit note posting (`debit_notes.journal_entry_id`).
    pub debit_note_entry_ids: HashSet<Uuid>,
    /// Active and voided applications with `applied_on <= cutoff`.
    pub applications: Vec<CashBasisApplication>,
    pub filter: CashBasisFilter,
}

/// One output line in the transformed cash-basis ledger.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CashBasisLine {
    pub id: Uuid,
    pub journal_entry_id: Uuid,
    pub account_id: Uuid,
    pub side: Side,
    pub amount: Cents,
    pub entry_date: NaiveDate,
    pub status: EntryStatus,
    pub entry_type: EntryType,
    pub line_memo: Option<String>,
    pub entry_memo: Option<String>,
    pub contact_id: Option<Uuid>,
    pub group_segment_id: Option<Uuid>,
    pub position: i32,
    pub lineage: Option<CashBasisLineage>,
}

/// Transformed cash-basis ledger produced by [`transform_to_cash_basis`].
#[derive(Debug, Clone)]
pub struct CashBasisLedger {
    pub lines: Vec<CashBasisLine>,
    lineage_by_line_id: HashMap<Uuid, CashBasisLineage>,
}

impl CashBasisLedger {
    /// Looks up synthetic lineage for a cash-basis line by its ID.
    pub fn lineage_for(&self, line_id: Uuid) -> Option<&CashBasisLineage> {
        self.lineage_by_line_id.get(&line_id)
    }

    /// Projects the cash-basis ledger into [`PostedLine`]s through `as_of`
    /// (inclusive), cumulatively netting the synthetic unapplied customer and
    /// vendor accounts so settled split-date payments produce zero unapplied
    /// rows and remaining unapplied/orphan balances appear as a single clean
    /// balance-sheet line.
    ///
    /// Used by `report.trial_balance`, `report.balance_sheet`,
    /// `report.snapshot`, and `trial_balance_ties`.
    pub fn to_as_of_posted_lines(&self, as_of: NaiveDate) -> Result<Vec<PostedLine>, LedgerError> {
        let mut out = Vec::with_capacity(self.lines.len());
        let mut unapplied_ar_net: i128 = 0; // credit - debit
        let mut unapplied_ap_net: i128 = 0; // debit - credit

        for line in &self.lines {
            if line.entry_date > as_of || line.status == EntryStatus::Draft {
                continue;
            }
            if line.account_id == UNAPPLIED_CUSTOMER_PAYMENTS_ACCOUNT_ID {
                match line.side {
                    Side::Credit => unapplied_ar_net += i128::from(line.amount.0),
                    Side::Debit => unapplied_ar_net -= i128::from(line.amount.0),
                }
                continue;
            }
            if line.account_id == UNAPPLIED_VENDOR_PREPAYMENTS_ACCOUNT_ID {
                match line.side {
                    Side::Debit => unapplied_ap_net += i128::from(line.amount.0),
                    Side::Credit => unapplied_ap_net -= i128::from(line.amount.0),
                }
                continue;
            }
            out.push(PostedLine {
                account_id: line.account_id,
                side: line.side,
                amount: line.amount,
                date: line.entry_date,
                status: line.status,
                entry_type: line.entry_type,
            });
        }

        if unapplied_ar_net != 0 {
            let (side, abs) = if unapplied_ar_net > 0 {
                (Side::Credit, unapplied_ar_net)
            } else {
                (Side::Debit, -unapplied_ar_net)
            };
            let amount = i64::try_from(abs).map_err(|_| LedgerError::AmountOverflow)?;
            out.push(PostedLine {
                account_id: UNAPPLIED_CUSTOMER_PAYMENTS_ACCOUNT_ID,
                side,
                amount: Cents(amount),
                date: as_of,
                status: EntryStatus::Posted,
                entry_type: EntryType::Standard,
            });
        }

        if unapplied_ap_net != 0 {
            let (side, abs) = if unapplied_ap_net > 0 {
                (Side::Debit, unapplied_ap_net)
            } else {
                (Side::Credit, -unapplied_ap_net)
            };
            let amount = i64::try_from(abs).map_err(|_| LedgerError::AmountOverflow)?;
            out.push(PostedLine {
                account_id: UNAPPLIED_VENDOR_PREPAYMENTS_ACCOUNT_ID,
                side,
                amount: Cents(amount),
                date: as_of,
                status: EntryStatus::Posted,
                entry_type: EntryType::Standard,
            });
        }

        Ok(out)
    }

    /// Projects all cash-basis lines into [`PostedLine`]s (for P&L, which
    /// filters to revenue/expense accounts in `from..=to`).
    pub fn to_posted_lines(&self) -> Vec<PostedLine> {
        self.lines
            .iter()
            .map(|l| PostedLine {
                account_id: l.account_id,
                side: l.side,
                amount: l.amount,
                date: l.entry_date,
                status: l.status,
                entry_type: l.entry_type,
            })
            .collect()
    }

    /// Projects all cash-basis lines into [`GroupedPostedLine`]s keyed by
    /// either `contact_id` (`group_by_contact == true`) or `group_segment_id`.
    pub fn to_grouped_posted_lines(&self, group_by_contact: bool) -> Vec<GroupedPostedLine> {
        self.lines
            .iter()
            .map(|l| GroupedPostedLine {
                line: PostedLine {
                    account_id: l.account_id,
                    side: l.side,
                    amount: l.amount,
                    date: l.entry_date,
                    status: l.status,
                    entry_type: l.entry_type,
                },
                group_id: if group_by_contact {
                    l.contact_id
                } else {
                    l.group_segment_id
                },
            })
            .collect()
    }

    /// Projects cash-basis lines into [`PostedDetailLine`]s for general ledger
    /// and account activity calculations.
    pub fn to_detail_lines(&self) -> Vec<PostedDetailLine> {
        self.lines
            .iter()
            .map(|l| PostedDetailLine {
                id: l.id,
                journal_entry_id: l.journal_entry_id,
                account_id: l.account_id,
                entry_date: l.entry_date,
                side: l.side,
                amount: l.amount,
                status: l.status,
                entry_type: l.entry_type,
                line_memo: l.line_memo.clone(),
                entry_memo: l.entry_memo.clone(),
                entry_contact_id: l.contact_id,
                position: l.position,
            })
            .collect()
    }

    /// Sums cash-basis debits and credits for `account_id` strictly before
    /// `before_date` (`entry_date < before_date`), matching GL opening balance
    /// rules.
    pub fn opening_totals_before(
        &self,
        account_id: Uuid,
        before_date: NaiveDate,
    ) -> Result<AccountTotals, LedgerError> {
        let mut debit = Cents::ZERO;
        let mut credit = Cents::ZERO;
        for line in &self.lines {
            if line.account_id != account_id || line.entry_date >= before_date || line.status == EntryStatus::Draft {
                continue;
            }
            match line.side {
                Side::Debit => debit = debit.checked_add(line.amount).ok_or(LedgerError::AmountOverflow)?,
                Side::Credit => credit = credit.checked_add(line.amount).ok_or(LedgerError::AmountOverflow)?,
            }
        }
        Ok(AccountTotals {
            account_id,
            debit,
            credit,
        })
    }

    /// Sums cash-basis debits and credits for `account_id` in `from..=to`
    /// (inclusive), optionally excluding closing entries.
    pub fn range_totals(
        &self,
        account_id: Uuid,
        from: NaiveDate,
        to: NaiveDate,
        exclude_closing: bool,
    ) -> Result<AccountTotals, LedgerError> {
        let mut debit = Cents::ZERO;
        let mut credit = Cents::ZERO;
        for line in &self.lines {
            if line.account_id != account_id
                || line.entry_date < from
                || line.entry_date > to
                || line.status == EntryStatus::Draft
                || (exclude_closing && line.entry_type == EntryType::Closing)
            {
                continue;
            }
            match line.side {
                Side::Debit => debit = debit.checked_add(line.amount).ok_or(LedgerError::AmountOverflow)?,
                Side::Credit => credit = credit.checked_add(line.amount).ok_or(LedgerError::AmountOverflow)?,
            }
        }
        Ok(AccountTotals {
            account_id,
            debit,
            credit,
        })
    }
}

/// Allocates `target_total` (in integer cents, `target_total > 0`) across
/// signed `weights` (with `sum(weights) > 0`) using exact integer
/// largest-remainder (Hamilton) proration with zero floating-point arithmetic.
///
/// Guarantees:
/// - `sum(output) == target_total` exactly.
/// - Every element has the same sign as its weight (or is `0`), never flipping
///   debit/credit direction.
/// - Every element is strictly within 1 cent of its exact rational proportion.
/// - When `target_total == sum(weights)`, returns `weights` verbatim.
/// - Ties in remainder break deterministically by original slice index
///   (caller orders lines by `(position, id)`).
pub fn prorate_signed_cents(weights: &[i64], target_total: i64) -> Result<Vec<i64>, LedgerError> {
    if weights.is_empty() {
        return Ok(Vec::new());
    }
    if target_total <= 0 {
        return Ok(vec![0; weights.len()]);
    }

    let total_weight: i128 = weights.iter().map(|&w| i128::from(w)).sum();
    if total_weight <= 0 {
        return Ok(vec![0; weights.len()]);
    }

    let target = i128::from(target_total);
    if target == total_weight {
        return Ok(weights.to_vec());
    }

    let mut quotients: Vec<i64> = Vec::with_capacity(weights.len());
    let mut remainders: Vec<(i128, usize)> = Vec::with_capacity(weights.len());
    let mut sum_q: i128 = 0;

    for (idx, &w) in weights.iter().enumerate() {
        let num = i128::from(w).checked_mul(target).ok_or(LedgerError::AmountOverflow)?;
        let q = num.div_euclid(total_weight);
        let r = num.rem_euclid(total_weight);
        let q_i64 = i64::try_from(q).map_err(|_| LedgerError::AmountOverflow)?;
        quotients.push(q_i64);
        remainders.push((r, idx));
        sum_q += q;
    }

    let extra = target - sum_q;
    debug_assert!(extra >= 0 && (extra as usize) <= weights.len());

    // Largest remainder first; tie-break deterministically by line order.
    remainders.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));

    for &(_, idx) in remainders.iter().take(extra as usize) {
        quotients[idx] = quotients[idx].checked_add(1).ok_or(LedgerError::AmountOverflow)?;
    }

    Ok(quotients)
}

/// Derives a deterministic synthetic UUID from a namespace tag and byte
/// payload using SHA-256 (formatted as an RFC 4122 v5 UUID so it never
/// collides with UUIDv7 database IDs).
fn deterministic_uuid(namespace: &[u8], parts: &[&[u8]]) -> Uuid {
    let mut hasher = Sha256::new();
    hasher.update(namespace);
    for part in parts {
        hasher.update((part.len() as u32).to_be_bytes());
        hasher.update(part);
    }
    let digest = hasher.finalize();
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    // Set version 5 and RFC 4122 variant bits.
    bytes[6] = (bytes[6] & 0x0f) | 0x50;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Uuid::from_bytes(bytes)
}

fn synthetic_application_line_id(kind: CashBasisApplicationKind, application_id: Uuid, source_line_id: Uuid) -> Uuid {
    deterministic_uuid(
        APPLICATION_SYNTHETIC_LINE_NAMESPACE,
        &[
            kind.as_str().as_bytes(),
            application_id.as_bytes(),
            source_line_id.as_bytes(),
        ],
    )
}

fn synthetic_application_reversal_line_id(
    kind: CashBasisApplicationKind,
    application_id: Uuid,
    source_line_id: Uuid,
) -> Uuid {
    deterministic_uuid(
        APPLICATION_REVERSAL_SYNTHETIC_LINE_NAMESPACE,
        &[
            kind.as_str().as_bytes(),
            application_id.as_bytes(),
            source_line_id.as_bytes(),
        ],
    )
}

fn synthetic_unapplied_ids(account_id: Uuid, date: NaiveDate) -> (Uuid, Uuid) {
    let date_str = date.to_string();
    let entry_id = deterministic_uuid(
        UNAPPLIED_SYNTHETIC_ENTRY_NAMESPACE,
        &[account_id.as_bytes(), date_str.as_bytes()],
    );
    let line_id = deterministic_uuid(
        UNAPPLIED_SYNTHETIC_LINE_NAMESPACE,
        &[account_id.as_bytes(), date_str.as_bytes()],
    );
    (entry_id, line_id)
}

fn format_synthetic_memo(
    source_line_memo: Option<&str>,
    source_entry_memo: Option<&str>,
    app: &CashBasisApplication,
    is_reversal: bool,
) -> String {
    let base = source_line_memo
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| source_entry_memo.map(str::trim).filter(|s| !s.is_empty()));
    let tag = if is_reversal {
        "cash basis reversal"
    } else {
        "cash basis"
    };
    let suffix = match app.kind {
        CashBasisApplicationKind::PaymentApplication => format!("{tag} — payment {}", app.parent_id),
        CashBasisApplicationKind::CreditNoteApplication => format!("{tag} — credit note {}", app.parent_id),
        CashBasisApplicationKind::BillApplication => format!("{tag} — vendor payment {}", app.parent_id),
        CashBasisApplicationKind::DebitNoteApplication => format!("{tag} — debit note {}", app.parent_id),
    };
    match base {
        Some(text) => format!("{text} ({suffix})"),
        None => suffix,
    }
}

fn line_matches_filter(contact_id: Option<Uuid>, matches_segment_filter: bool, filter: CashBasisFilter) -> bool {
    if let Some(target_contact) = filter.contact_id
        && contact_id != Some(target_contact)
    {
        return false;
    }
    !filter.segment_filtered || matches_segment_filter
}

fn compute_prorated_weights(
    lines: &[&AccrualLine],
    natural_side: Side,
    applied_amount: Cents,
) -> Result<Option<Vec<i64>>, LedgerError> {
    if lines.is_empty() {
        return Ok(None);
    }
    let weights: Vec<i64> = lines
        .iter()
        .map(|l| {
            if l.side == natural_side {
                l.amount.0
            } else {
                -l.amount.0
            }
        })
        .collect();
    let weight_sum: i128 = weights.iter().map(|&w| i128::from(w)).sum();
    if weight_sum <= 0 {
        return Ok(None);
    }
    prorate_signed_cents(&weights, applied_amount.0).map(Some)
}

#[allow(clippy::too_many_arguments)]
fn emit_prorated_lines(
    lines: &[&AccrualLine],
    allocated: &[i64],
    natural_side: Side,
    app: &CashBasisApplication,
    source_total: Cents,
    filter: CashBasisFilter,
    out_lines: &mut Vec<CashBasisLine>,
    lineage_by_line_id: &mut HashMap<Uuid, CashBasisLineage>,
) -> Result<(), LedgerError> {
    let passes: &[(NaiveDate, bool)] = match app.voided_on {
        Some(raw_void_date) => &[(app.cash_date, false), (raw_void_date.max(app.cash_date), true)],
        None => &[(app.cash_date, false)],
    };

    for &(entry_date, is_reversal) in passes {
        for (src, &prorated) in lines.iter().zip(allocated.iter()) {
            if prorated == 0 {
                continue;
            }
            if !line_matches_filter(src.contact_id, src.matches_segment_filter, filter) {
                continue;
            }

            let forward_side = if prorated > 0 {
                natural_side
            } else {
                natural_side.flip()
            };
            let side = if is_reversal { forward_side.flip() } else { forward_side };
            let abs_amount = prorated.checked_abs().ok_or(LedgerError::AmountOverflow)?;
            let line_id = if is_reversal {
                synthetic_application_reversal_line_id(app.kind, app.application_id, src.id)
            } else {
                synthetic_application_line_id(app.kind, app.application_id, src.id)
            };
            let lineage = CashBasisLineage {
                source_journal_line_id: src.id,
                source_journal_entry_id: src.journal_entry_id,
                application_type: app.kind,
                application_id: app.application_id,
                payment_id: (app.kind == CashBasisApplicationKind::PaymentApplication).then_some(app.parent_id),
                credit_note_id: (app.kind == CashBasisApplicationKind::CreditNoteApplication).then_some(app.parent_id),
                vendor_payment_id: (app.kind == CashBasisApplicationKind::BillApplication).then_some(app.parent_id),
                debit_note_id: (app.kind == CashBasisApplicationKind::DebitNoteApplication).then_some(app.parent_id),
                applied_amount: app.applied_amount,
                source_total,
                is_reversal,
            };
            lineage_by_line_id.insert(line_id, lineage.clone());

            let memo = format_synthetic_memo(src.line_memo.as_deref(), src.entry_memo.as_deref(), app, is_reversal);
            out_lines.push(CashBasisLine {
                id: line_id,
                journal_entry_id: src.journal_entry_id,
                account_id: src.account_id,
                side,
                amount: Cents(abs_amount),
                entry_date,
                status: EntryStatus::Posted,
                entry_type: if is_reversal {
                    EntryType::Reversing
                } else {
                    EntryType::Standard
                },
                line_memo: Some(memo),
                entry_memo: None,
                contact_id: src.contact_id,
                group_segment_id: src.group_segment_id,
                position: src.position,
                lineage: Some(lineage),
            });
        }
    }

    Ok(())
}

/// Single pure domain function turning posted/reversed accrual ledger lines
/// plus applications (active and voided) into a balanced [`CashBasisLedger`].
pub fn transform_to_cash_basis(input: &CashBasisInput) -> Result<CashBasisLedger, LedgerError> {
    let ar_ids: HashSet<Uuid> = input
        .accounts
        .iter()
        .filter(|a| a.sub_type == Some(AccountSubType::AccountsReceivable))
        .map(|a| a.id)
        .collect();
    let ap_ids: HashSet<Uuid> = input
        .accounts
        .iter()
        .filter(|a| a.sub_type == Some(AccountSubType::AccountsPayable))
        .map(|a| a.id)
        .collect();

    let is_doc_entry_id = |je_id: &Uuid| -> bool {
        input.invoice_entry_ids.contains(je_id)
            || input.bill_entry_ids.contains(je_id)
            || input.credit_note_entry_ids.contains(je_id)
            || input.debit_note_entry_ids.contains(je_id)
    };

    // Index all non-draft accrual lines of invoice, bill, credit-note, and
    // debit-note posting entries for proration. Both `Posted` and `Reversed`
    // originals are indexed so a document voided in a later period still
    // supplies its prorated lines for pre-void periods. Reversals of these
    // entries are excluded alongside their originals.
    let mut doc_lines_by_entry: HashMap<Uuid, Vec<&AccrualLine>> = HashMap::new();
    for line in &input.lines {
        if line.status == EntryStatus::Draft {
            continue;
        }
        if is_doc_entry_id(&line.journal_entry_id) {
            doc_lines_by_entry.entry(line.journal_entry_id).or_default().push(line);
        }
    }
    for lines in doc_lines_by_entry.values_mut() {
        lines.sort_by(|a, b| a.position.cmp(&b.position).then_with(|| a.id.cmp(&b.id)));
    }

    let mut out_lines: Vec<CashBasisLine> = Vec::with_capacity(input.lines.len());
    let mut lineage_by_line_id: HashMap<Uuid, CashBasisLineage> = HashMap::new();

    // Per-date net buckets for synthetic unapplied accounts:
    //   unapplied_ar_by_date[date] = credit - debit (positive = customer liability)
    //   unapplied_ap_by_date[date] = debit - credit (positive = vendor prepayment asset)
    let mut unapplied_ar_by_date: BTreeMap<NaiveDate, i128> = BTreeMap::new();
    let mut unapplied_ap_by_date: BTreeMap<NaiveDate, i128> = BTreeMap::new();

    let is_excluded_doc_entry = |line: &AccrualLine| -> bool {
        is_doc_entry_id(&line.journal_entry_id) || line.reversal_of_id.is_some_and(|orig| is_doc_entry_id(&orig))
    };

    // Part 1: Walk every non-document accrual line.
    // - Non-AR/AP lines stay as-is (subject to optional contact/segment filter).
    // - AR/AP lines move into the synthetic Unapplied bucket on their entry_date
    //   (never dropped one-sided!).
    for (idx, line) in input.lines.iter().enumerate() {
        if line.status == EntryStatus::Draft {
            continue;
        }
        if line.amount.is_zero() {
            return Err(LedgerError::ZeroAmount { line: idx });
        }
        if line.amount.is_negative() {
            return Err(LedgerError::NegativeAmount {
                line: idx,
                amount: line.amount,
            });
        }
        if is_excluded_doc_entry(line) {
            continue;
        }

        let is_ar = ar_ids.contains(&line.account_id);
        let is_ap = ap_ids.contains(&line.account_id);

        if is_ar {
            if line_matches_filter(line.contact_id, line.matches_segment_filter, input.filter) {
                let delta = match line.side {
                    Side::Credit => i128::from(line.amount.0),
                    Side::Debit => -i128::from(line.amount.0),
                };
                *unapplied_ar_by_date.entry(line.entry_date).or_insert(0) += delta;
            }
            continue;
        }
        if is_ap {
            if line_matches_filter(line.contact_id, line.matches_segment_filter, input.filter) {
                let delta = match line.side {
                    Side::Debit => i128::from(line.amount.0),
                    Side::Credit => -i128::from(line.amount.0),
                };
                *unapplied_ap_by_date.entry(line.entry_date).or_insert(0) += delta;
            }
            continue;
        }

        if !line_matches_filter(line.contact_id, line.matches_segment_filter, input.filter) {
            continue;
        }

        out_lines.push(CashBasisLine {
            id: line.id,
            journal_entry_id: line.journal_entry_id,
            account_id: line.account_id,
            side: line.side,
            amount: line.amount,
            entry_date: line.entry_date,
            status: line.status,
            entry_type: line.entry_type,
            line_memo: line.line_memo.clone(),
            entry_memo: line.entry_memo.clone(),
            contact_id: line.contact_id,
            group_segment_id: line.group_segment_id,
            position: line.position,
            lineage: None,
        });
    }

    // Part 2 & 3: Synthesize prorated lines from active and voided applications.
    // Every application recognises on `cash_date` (`applied_on`) and, if voided,
    // recognises its equal-and-opposite reversal on `voided_on`.
    // Sort deterministically by (cash_date, kind, application_id).
    let mut apps = input.applications.clone();
    apps.sort_by(|a, b| {
        a.cash_date
            .cmp(&b.cash_date)
            .then_with(|| a.kind.cmp(&b.kind))
            .then_with(|| a.application_id.cmp(&b.application_id))
    });

    for app in &apps {
        if app.applied_amount <= Cents::ZERO {
            continue;
        }

        let Some(source_lines) = doc_lines_by_entry.get(&app.source_journal_entry_id) else {
            continue;
        };

        let is_ar_side = app.kind.is_receivable();
        let non_control_lines: Vec<&AccrualLine> = source_lines
            .iter()
            .copied()
            .filter(|l| {
                if is_ar_side {
                    !ar_ids.contains(&l.account_id)
                } else {
                    !ap_ids.contains(&l.account_id)
                }
            })
            .collect();

        // Source document's natural non-control direction:
        // - Invoice: Credit is positive (+), Debit (e.g. Sales Discounts) is negative (-).
        // - Bill:    Debit is positive (+), Credit (e.g. Purchase Discounts) is negative (-).
        let source_natural = if is_ar_side { Side::Credit } else { Side::Debit };
        let Some(allocated) = compute_prorated_weights(&non_control_lines, source_natural, app.applied_amount)? else {
            continue;
        };

        if let Some(cp_je_id) = app.counterpart_journal_entry_id {
            let Some(cp_lines) = doc_lines_by_entry.get(&cp_je_id) else {
                continue;
            };
            let cp_non_control: Vec<&AccrualLine> = cp_lines
                .iter()
                .copied()
                .filter(|l| {
                    if is_ar_side {
                        !ar_ids.contains(&l.account_id)
                    } else {
                        !ap_ids.contains(&l.account_id)
                    }
                })
                .collect();
            // Counterpart note's natural non-control direction is the opposite of
            // the source document:
            // - Credit note: Debit is positive (+, e.g. Sales Returns / Tax), Credit is negative (-).
            // - Debit note:  Credit is positive (+, e.g. Expense / Inventory / Tax), Debit is negative (-).
            let cp_natural = source_natural.flip();
            let Some(cp_allocated) = compute_prorated_weights(&cp_non_control, cp_natural, app.applied_amount)? else {
                continue;
            };
            let cp_total = app.counterpart_total.unwrap_or(app.source_total);
            emit_prorated_lines(
                &non_control_lines,
                &allocated,
                source_natural,
                app,
                app.source_total,
                input.filter,
                &mut out_lines,
                &mut lineage_by_line_id,
            )?;
            emit_prorated_lines(
                &cp_non_control,
                &cp_allocated,
                cp_natural,
                app,
                cp_total,
                input.filter,
                &mut out_lines,
                &mut lineage_by_line_id,
            )?;
            continue;
        }

        // Balancing side on the synthetic unapplied bucket (when unfiltered by
        // segment and matching any contact filter). On `voided_on`, the
        // balancing entry is reversed back into the unapplied bucket.
        let entry_contact_id = non_control_lines.first().and_then(|l| l.contact_id);
        if !input.filter.segment_filtered && input.filter.contact_id.is_none_or(|cid| entry_contact_id == Some(cid)) {
            let bucket = if is_ar_side {
                &mut unapplied_ar_by_date
            } else {
                &mut unapplied_ap_by_date
            };
            *bucket.entry(app.cash_date).or_insert(0) -= i128::from(app.applied_amount.0);
            if let Some(raw_void_date) = app.voided_on {
                let void_date = raw_void_date.max(app.cash_date);
                *bucket.entry(void_date).or_insert(0) += i128::from(app.applied_amount.0);
            }
        }

        emit_prorated_lines(
            &non_control_lines,
            &allocated,
            source_natural,
            app,
            app.source_total,
            input.filter,
            &mut out_lines,
            &mut lineage_by_line_id,
        )?;
    }

    // Part 4: Emit per-date netted synthetic unapplied lines whenever non-zero.
    // On clean same-day payment + application dates, the net is 0 and nothing
    // is emitted. On partial payments, orphan bank rows, or split-date timing
    // gaps, the exact unapplied net is emitted so every date balances.
    for (date, net_credit) in unapplied_ar_by_date {
        if net_credit == 0 {
            continue;
        }
        let (side, abs) = if net_credit > 0 {
            (Side::Credit, net_credit)
        } else {
            (Side::Debit, -net_credit)
        };
        let amount = i64::try_from(abs).map_err(|_| LedgerError::AmountOverflow)?;
        let (entry_id, line_id) = synthetic_unapplied_ids(UNAPPLIED_CUSTOMER_PAYMENTS_ACCOUNT_ID, date);
        out_lines.push(CashBasisLine {
            id: line_id,
            journal_entry_id: entry_id,
            account_id: UNAPPLIED_CUSTOMER_PAYMENTS_ACCOUNT_ID,
            side,
            amount: Cents(amount),
            entry_date: date,
            status: EntryStatus::Posted,
            entry_type: EntryType::Standard,
            line_memo: Some("Unapplied customer payments (cash basis)".to_owned()),
            entry_memo: None,
            contact_id: input.filter.contact_id,
            group_segment_id: None,
            position: i32::MAX,
            lineage: None,
        });
    }

    for (date, net_debit) in unapplied_ap_by_date {
        if net_debit == 0 {
            continue;
        }
        let (side, abs) = if net_debit > 0 {
            (Side::Debit, net_debit)
        } else {
            (Side::Credit, -net_debit)
        };
        let amount = i64::try_from(abs).map_err(|_| LedgerError::AmountOverflow)?;
        let (entry_id, line_id) = synthetic_unapplied_ids(UNAPPLIED_VENDOR_PREPAYMENTS_ACCOUNT_ID, date);
        out_lines.push(CashBasisLine {
            id: line_id,
            journal_entry_id: entry_id,
            account_id: UNAPPLIED_VENDOR_PREPAYMENTS_ACCOUNT_ID,
            side,
            amount: Cents(amount),
            entry_date: date,
            status: EntryStatus::Posted,
            entry_type: EntryType::Standard,
            line_memo: Some("Unapplied vendor prepayments (cash basis)".to_owned()),
            entry_memo: None,
            contact_id: input.filter.contact_id,
            group_segment_id: None,
            position: i32::MAX,
            lineage: None,
        });
    }

    out_lines.sort_by(|a, b| {
        a.entry_date
            .cmp(&b.entry_date)
            .then_with(|| a.journal_entry_id.cmp(&b.journal_entry_id))
            .then_with(|| a.position.cmp(&b.position))
            .then_with(|| a.id.cmp(&b.id))
    });

    Ok(CashBasisLedger {
        lines: out_lines,
        lineage_by_line_id,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::{balance_sheet, trial_balance};
    use crate::profit_loss::{ProfitLossAccount, profit_loss};
    use proptest::prelude::*;

    fn d(y: i32, m: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, day).unwrap()
    }

    fn uid(n: u128) -> Uuid {
        Uuid::from_u128(n)
    }

    fn tb_acct(id: u128, num: &str, name: &str, ty: AccountType, nb: NormalBalance) -> TrialBalanceAccount {
        TrialBalanceAccount {
            id: uid(id),
            number: num.into(),
            name: name.into(),
            account_type: ty,
            normal_balance: nb,
            active: true,
        }
    }

    fn meta(id: u128, sub_type: Option<AccountSubType>) -> CashBasisAccountMeta {
        CashBasisAccountMeta { id: uid(id), sub_type }
    }

    #[allow(clippy::too_many_arguments)]
    fn acc_line(
        id: u128,
        entry_id: u128,
        account_id: u128,
        side: Side,
        amount: i64,
        date: NaiveDate,
        position: i32,
    ) -> AccrualLine {
        AccrualLine {
            id: uid(id),
            journal_entry_id: uid(entry_id),
            reversal_of_id: None,
            account_id: uid(account_id),
            side,
            amount: Cents(amount),
            entry_date: date,
            status: EntryStatus::Posted,
            entry_type: EntryType::Standard,
            line_memo: None,
            entry_memo: None,
            contact_id: None,
            position,
            matches_segment_filter: true,
            group_segment_id: None,
        }
    }

    #[test]
    fn proration_uses_largest_remainder_in_integer_cents_including_discounts() {
        // 3 equal lines of $33.33 / $33.33 / $33.34 = $100.00; pay $10.00 (1000c)
        let res = prorate_signed_cents(&[3333, 3333, 3334], 1000).unwrap();
        assert_eq!(res.iter().sum::<i64>(), 1000);
        // Exact: 333.3, 333.3, 333.4 -> remainder 1 goes to line index 2 (0.4).
        assert_eq!(res, vec![333, 333, 334]);

        // Equal 3-way split of $1.00 (100c) across 3 equal lines -> 34, 33, 33
        let third = prorate_signed_cents(&[1000, 1000, 1000], 100).unwrap();
        assert_eq!(third, vec![34, 33, 33]);
        assert_eq!(third.iter().sum::<i64>(), 100);

        // Invoice with Revenue A (+10000), Revenue B (+10000), Tax (+1775), Sales Discount (-1775)
        // Net total = 20000; partial payment = 6667.
        let with_discount = prorate_signed_cents(&[10_000, 10_000, 1_775, -1_775], 6_667).unwrap();
        assert_eq!(with_discount, vec![3_334, 3_333, 592, -592]);
        assert_eq!(with_discount.iter().sum::<i64>(), 6_667);

        // Full payment (target == total) is an exact identity.
        assert_eq!(
            prorate_signed_cents(&[10_000, 1_775, -1_775], 10_000).unwrap(),
            vec![10_000, 1_775, -1_775]
        );
    }

    #[test]
    fn clean_fully_applied_invoice_matches_rails_with_no_unapplied_row() {
        // Accounts: 1010 Bank (1), 1100 AR (2), 4000 Revenue (3), 2100 Tax Payable (4)
        let tb_accounts = accounts_with_synthetic(&[
            tb_acct(1, "1010", "Checking", AccountType::Asset, NormalBalance::Debit),
            tb_acct(2, "1100", "AR", AccountType::Asset, NormalBalance::Debit),
            tb_acct(3, "4000", "Revenue", AccountType::Revenue, NormalBalance::Credit),
            tb_acct(4, "2100", "Tax Payable", AccountType::Liability, NormalBalance::Credit),
        ]);
        let metas = vec![
            meta(1, Some(AccountSubType::Bank)),
            meta(2, Some(AccountSubType::AccountsReceivable)),
            meta(3, Some(AccountSubType::Income)),
            meta(4, Some(AccountSubType::TaxPayable)),
        ];

        // Invoice JE (entry 100) on Jan 10: Dr AR 10800, Cr Revenue 10000, Cr Tax 800
        // Payment JE (entry 200) on Feb 5:  Dr Bank 10800, Cr AR 10800
        let input = CashBasisInput {
            accounts: metas,
            lines: vec![
                acc_line(11, 100, 2, Side::Debit, 10_800, d(2026, 1, 10), 1),
                acc_line(12, 100, 3, Side::Credit, 10_000, d(2026, 1, 10), 2),
                acc_line(13, 100, 4, Side::Credit, 800, d(2026, 1, 10), 3),
                acc_line(21, 200, 1, Side::Debit, 10_800, d(2026, 2, 5), 1),
                acc_line(22, 200, 2, Side::Credit, 10_800, d(2026, 2, 5), 2),
            ],
            invoice_entry_ids: HashSet::from([uid(100)]),
            bill_entry_ids: HashSet::new(),
            credit_note_entry_ids: HashSet::new(),
            debit_note_entry_ids: HashSet::new(),
            applications: vec![CashBasisApplication {
                kind: CashBasisApplicationKind::PaymentApplication,
                application_id: uid(300),
                parent_id: uid(301),
                source_journal_entry_id: uid(100),
                source_total: Cents(10_800),
                counterpart_journal_entry_id: None,
                counterpart_total: None,
                applied_amount: Cents(10_800),
                cash_date: d(2026, 2, 5),
                voided_on: None,
            }],
            filter: CashBasisFilter::default(),
        };

        let ledger = transform_to_cash_basis(&input).unwrap();

        // As of Jan 31: unpaid invoice produces zero cash-basis activity!
        let jan_tb = trial_balance(
            &ledger.to_as_of_posted_lines(d(2026, 1, 31)).unwrap(),
            &tb_accounts,
            d(2026, 1, 31),
        )
        .unwrap();
        assert!(jan_tb.in_balance);
        assert!(jan_tb.accounts.is_empty());

        // As of Feb 28: Bank 10800, Revenue 10000, Tax 800 — NO AR, NO UNAPPLIED-AR!
        let feb_lines = ledger.to_as_of_posted_lines(d(2026, 2, 28)).unwrap();
        let feb_tb = trial_balance(&feb_lines, &tb_accounts, d(2026, 2, 28)).unwrap();
        assert!(feb_tb.in_balance);
        assert_eq!(feb_tb.total_debits, Cents(10_800));
        assert_eq!(feb_tb.total_credits, Cents(10_800));
        assert!(feb_tb.account(uid(2)).is_none(), "AR must not appear on cash TB");
        assert!(
            feb_tb.account(UNAPPLIED_CUSTOMER_PAYMENTS_ACCOUNT_ID).is_none(),
            "fully applied payment must not emit an Unapplied row"
        );
        assert_eq!(feb_tb.account(uid(1)).unwrap().balance, Cents(10_800));
        assert_eq!(feb_tb.account(uid(3)).unwrap().balance, Cents(10_000));
        assert_eq!(feb_tb.account(uid(4)).unwrap().balance, Cents(800));

        // Synthetic revenue line carries exact lineage back to source line 12 and application 300.
        let rev_line = ledger.lines.iter().find(|l| l.account_id == uid(3)).unwrap();
        let lin = rev_line.lineage.as_ref().expect("synthetic line must carry lineage");
        assert_eq!(lin.source_journal_line_id, uid(12));
        assert_eq!(lin.source_journal_entry_id, uid(100));
        assert_eq!(lin.application_type, CashBasisApplicationKind::PaymentApplication);
        assert_eq!(lin.application_id, uid(300));
        assert_eq!(lin.payment_id, Some(uid(301)));
        assert_eq!(lin.applied_amount, Cents(10_800));
        assert_eq!(lin.source_total, Cents(10_800));
    }

    #[test]
    fn orphan_fixture_balances_trial_balance_and_balance_sheet() {
        // Issue #39 required fixture:
        // 1. Invoice #1 ($1,000 -> Dr AR 100_000, Cr Revenue 100_000) on Jan 5
        // 2. Bank row categorized directly to AR with NO application ($250 -> Dr Bank 25_000, Cr AR 25_000) on Jan 10
        // 3. Partly applied customer payment ($600 -> Dr Bank 60_000, Cr AR 60_000, only $400 applied) on Jan 15
        let tb_accounts = accounts_with_synthetic(&[
            tb_acct(1, "1010", "Checking", AccountType::Asset, NormalBalance::Debit),
            tb_acct(2, "1100", "AR", AccountType::Asset, NormalBalance::Debit),
            tb_acct(3, "4000", "Revenue", AccountType::Revenue, NormalBalance::Credit),
        ]);
        let metas = vec![
            meta(1, Some(AccountSubType::Bank)),
            meta(2, Some(AccountSubType::AccountsReceivable)),
            meta(3, Some(AccountSubType::Income)),
        ];

        let input = CashBasisInput {
            accounts: metas,
            lines: vec![
                // Invoice $1,000
                acc_line(11, 100, 2, Side::Debit, 100_000, d(2026, 1, 5), 1),
                acc_line(12, 100, 3, Side::Credit, 100_000, d(2026, 1, 5), 2),
                // Orphan bank row $250 categorized straight to AR
                acc_line(21, 200, 1, Side::Debit, 25_000, d(2026, 1, 10), 1),
                acc_line(22, 200, 2, Side::Credit, 25_000, d(2026, 1, 10), 2),
                // Partly applied payment $600 (only $400 applied)
                acc_line(31, 300, 1, Side::Debit, 60_000, d(2026, 1, 15), 1),
                acc_line(32, 300, 2, Side::Credit, 60_000, d(2026, 1, 15), 2),
            ],
            invoice_entry_ids: HashSet::from([uid(100)]),
            bill_entry_ids: HashSet::new(),
            credit_note_entry_ids: HashSet::new(),
            debit_note_entry_ids: HashSet::new(),
            applications: vec![CashBasisApplication {
                kind: CashBasisApplicationKind::PaymentApplication,
                application_id: uid(400),
                parent_id: uid(401),
                source_journal_entry_id: uid(100),
                source_total: Cents(100_000),
                counterpart_journal_entry_id: None,
                counterpart_total: None,
                applied_amount: Cents(40_000),
                cash_date: d(2026, 1, 15),
                voided_on: None,
            }],
            filter: CashBasisFilter::default(),
        };

        let ledger = transform_to_cash_basis(&input).unwrap();
        let posted = ledger.to_as_of_posted_lines(d(2026, 1, 31)).unwrap();

        let tb = trial_balance(&posted, &tb_accounts, d(2026, 1, 31)).unwrap();
        assert!(
            tb.in_balance,
            "cash trial balance must tie with orphan + partial payment"
        );
        assert_eq!(tb.difference, Cents::ZERO);
        assert_eq!(tb.total_debits, Cents(85_000));
        assert_eq!(tb.total_credits, Cents(85_000));
        assert_eq!(tb.account(uid(1)).unwrap().balance, Cents(85_000));
        assert_eq!(tb.account(uid(3)).unwrap().balance, Cents(40_000));
        assert_eq!(
            tb.account(UNAPPLIED_CUSTOMER_PAYMENTS_ACCOUNT_ID).unwrap().balance,
            Cents(45_000)
        );

        let bs = balance_sheet(&posted, &tb_accounts, d(2026, 1, 31)).unwrap();
        assert!(bs.in_balance, "cash balance sheet must tie");
        assert_eq!(bs.asset_total, Cents(85_000));
        assert_eq!(bs.liability_total, Cents(45_000));
        assert_eq!(bs.current_earnings, Cents(40_000));
        assert_eq!(bs.liabilities_plus_equity, Cents(85_000));
        assert_eq!(bs.liabilities.len(), 1);
        assert_eq!(bs.liabilities[0].account_id, UNAPPLIED_CUSTOMER_PAYMENTS_ACCOUNT_ID);
        assert_eq!(bs.liabilities[0].balance, Cents(45_000));

        // Cash P&L only recognizes the $400 applied portion.
        let pl_accounts: Vec<ProfitLossAccount> = tb_accounts.iter().map(ProfitLossAccount::from).collect();
        let pl = profit_loss(&ledger.to_posted_lines(), &pl_accounts, d(2026, 1, 1), d(2026, 1, 31)).unwrap();
        assert_eq!(pl.revenue_total, Cents(40_000));
        assert_eq!(pl.net_income, Cents(40_000));
    }

    #[test]
    fn vendor_orphan_and_partial_bill_payment_move_unapplied_to_asset() {
        let tb_accounts = accounts_with_synthetic(&[
            tb_acct(1, "1010", "Checking", AccountType::Asset, NormalBalance::Debit),
            tb_acct(2, "2000", "AP", AccountType::Liability, NormalBalance::Credit),
            tb_acct(3, "5000", "COGS", AccountType::Expense, NormalBalance::Debit),
        ]);
        let metas = vec![
            meta(1, Some(AccountSubType::Bank)),
            meta(2, Some(AccountSubType::AccountsPayable)),
            meta(3, Some(AccountSubType::Cogs)),
        ];

        let input = CashBasisInput {
            accounts: metas,
            lines: vec![
                // Bill $500 on Jan 2
                acc_line(11, 100, 3, Side::Debit, 50_000, d(2026, 1, 2), 1),
                acc_line(12, 100, 2, Side::Credit, 50_000, d(2026, 1, 2), 2),
                // Orphan bank outflow straight to AP ($100) on Jan 8
                acc_line(21, 200, 2, Side::Debit, 10_000, d(2026, 1, 8), 1),
                acc_line(22, 200, 1, Side::Credit, 10_000, d(2026, 1, 8), 2),
                // Vendor payment ($350 paid, $300 applied to bill -> $50 vendor prepayment) on Jan 12
                acc_line(31, 300, 2, Side::Debit, 35_000, d(2026, 1, 12), 1),
                acc_line(32, 300, 1, Side::Credit, 35_000, d(2026, 1, 12), 2),
            ],
            invoice_entry_ids: HashSet::new(),
            bill_entry_ids: HashSet::from([uid(100)]),
            credit_note_entry_ids: HashSet::new(),
            debit_note_entry_ids: HashSet::new(),
            applications: vec![CashBasisApplication {
                kind: CashBasisApplicationKind::BillApplication,
                application_id: uid(400),
                parent_id: uid(401),
                source_journal_entry_id: uid(100),
                source_total: Cents(50_000),
                counterpart_journal_entry_id: None,
                counterpart_total: None,
                applied_amount: Cents(30_000),
                cash_date: d(2026, 1, 12),
                voided_on: None,
            }],
            filter: CashBasisFilter::default(),
        };

        let ledger = transform_to_cash_basis(&input).unwrap();
        let posted = ledger.to_as_of_posted_lines(d(2026, 1, 31)).unwrap();

        let tb = trial_balance(&posted, &tb_accounts, d(2026, 1, 31)).unwrap();
        assert!(tb.in_balance);
        assert_eq!(
            tb.account(UNAPPLIED_VENDOR_PREPAYMENTS_ACCOUNT_ID).unwrap().balance,
            Cents(15_000)
        );
        assert_eq!(tb.account(uid(3)).unwrap().balance, Cents(30_000));

        let bs = balance_sheet(&posted, &tb_accounts, d(2026, 1, 31)).unwrap();
        assert!(bs.in_balance);
        // Assets: Bank (-45000) + Unapplied vendor prepayments (+15000) = -30000
        // Current earnings: -30000 (expense)
        assert_eq!(bs.asset_total, Cents(-30_000));
        assert_eq!(bs.current_earnings, Cents(-30_000));
        assert!(
            bs.assets
                .iter()
                .any(|a| a.account_id == UNAPPLIED_VENDOR_PREPAYMENTS_ACCOUNT_ID && a.balance == Cents(15_000))
        );
    }

    #[test]
    fn credit_note_application_uses_applied_on_and_balances_before_and_after() {
        let tb_accounts = accounts_with_synthetic(&[
            tb_acct(2, "1100", "AR", AccountType::Asset, NormalBalance::Debit),
            tb_acct(3, "4000", "Sales", AccountType::Revenue, NormalBalance::Credit),
            tb_acct(4, "4050", "Sales Returns", AccountType::Revenue, NormalBalance::Credit),
        ]);
        let metas = vec![
            meta(2, Some(AccountSubType::AccountsReceivable)),
            meta(3, Some(AccountSubType::Income)),
            meta(4, Some(AccountSubType::Income)),
        ];

        // Invoice $100 on Jan 1; Credit Note $100 on Jan 10 (Dr Sales Returns 100, Cr AR 100);
        // Credit Note applied on Jan 20 (applied_on = Jan 20).
        let input = CashBasisInput {
            accounts: metas,
            lines: vec![
                acc_line(11, 100, 2, Side::Debit, 10_000, d(2026, 1, 1), 1),
                acc_line(12, 100, 3, Side::Credit, 10_000, d(2026, 1, 1), 2),
                acc_line(21, 200, 4, Side::Debit, 10_000, d(2026, 1, 10), 1),
                acc_line(22, 200, 2, Side::Credit, 10_000, d(2026, 1, 10), 2),
            ],
            invoice_entry_ids: HashSet::from([uid(100)]),
            bill_entry_ids: HashSet::new(),
            credit_note_entry_ids: HashSet::from([uid(200)]),
            debit_note_entry_ids: HashSet::new(),
            applications: vec![CashBasisApplication {
                kind: CashBasisApplicationKind::CreditNoteApplication,
                application_id: uid(500),
                parent_id: uid(501),
                source_journal_entry_id: uid(100),
                source_total: Cents(10_000),
                counterpart_journal_entry_id: Some(uid(200)),
                counterpart_total: Some(Cents(10_000)),
                applied_amount: Cents(10_000),
                cash_date: d(2026, 1, 20),
                voided_on: None,
            }],
            filter: CashBasisFilter::default(),
        };

        let ledger = transform_to_cash_basis(&input).unwrap();
        let pl_accounts: Vec<ProfitLossAccount> = tb_accounts.iter().map(ProfitLossAccount::from).collect();

        // As of Jan 15 (before applied_on): unapplied credit note has ZERO
        // effect on cash P&L and does NOT fabricate UNAPPLIED-AR cash liability!
        let mid_tb = trial_balance(
            &ledger.to_as_of_posted_lines(d(2026, 1, 15)).unwrap(),
            &tb_accounts,
            d(2026, 1, 15),
        )
        .unwrap();
        assert!(mid_tb.in_balance);
        assert!(mid_tb.accounts.is_empty());
        let mid_pl = profit_loss(&ledger.to_posted_lines(), &pl_accounts, d(2026, 1, 1), d(2026, 1, 15)).unwrap();
        assert_eq!(mid_pl.revenue_total, Cents::ZERO);

        // As of Jan 20 (on applied_on): Sales +10000, Sales Returns -10000, Unapplied 0 (omitted).
        let end_lines = ledger.to_as_of_posted_lines(d(2026, 1, 20)).unwrap();
        let end_tb = trial_balance(&end_lines, &tb_accounts, d(2026, 1, 20)).unwrap();
        assert!(end_tb.in_balance);
        assert!(end_tb.account(UNAPPLIED_CUSTOMER_PAYMENTS_ACCOUNT_ID).is_none());
        assert_eq!(end_tb.account(uid(3)).unwrap().balance, Cents(10_000));
        assert_eq!(end_tb.account(uid(4)).unwrap().balance, Cents(-10_000));
        let end_bs = balance_sheet(&end_lines, &tb_accounts, d(2026, 1, 20)).unwrap();
        assert!(end_bs.in_balance);
        assert_eq!(end_bs.current_earnings, Cents::ZERO);
    }

    #[test]
    fn voided_applications_preserve_closed_periods_and_reverse_on_void_date() {
        let tb_accounts = accounts_with_synthetic(&[
            tb_acct(1, "1010", "Checking", AccountType::Asset, NormalBalance::Debit),
            tb_acct(2, "1100", "AR", AccountType::Asset, NormalBalance::Debit),
            tb_acct(3, "2000", "AP", AccountType::Liability, NormalBalance::Credit),
            tb_acct(4, "4000", "Revenue", AccountType::Revenue, NormalBalance::Credit),
            tb_acct(5, "5000", "Expense", AccountType::Expense, NormalBalance::Debit),
        ]);
        let metas = vec![
            meta(1, Some(AccountSubType::Bank)),
            meta(2, Some(AccountSubType::AccountsReceivable)),
            meta(3, Some(AccountSubType::AccountsPayable)),
            meta(4, Some(AccountSubType::Income)),
            meta(5, Some(AccountSubType::Cogs)),
        ];
        let pl_accounts: Vec<ProfitLossAccount> = tb_accounts.iter().map(ProfitLossAccount::from).collect();

        // Invoice $1,000 posted Mar 5 (even if later voided -> status Reversed),
        // paid & applied Mar 15, refunded May 10 (application voided_on = May 10,
        // refund JE on May 10: Dr AR $1,000, Cr Bank $1,000).
        // Bill $400 posted Mar 6, paid & applied Mar 16, voided May 12 (reversal JE on May 12).
        let mut inv_ar = acc_line(11, 100, 2, Side::Debit, 100_000, d(2026, 3, 5), 1);
        inv_ar.status = EntryStatus::Reversed;
        let mut inv_rev = acc_line(12, 100, 4, Side::Credit, 100_000, d(2026, 3, 5), 2);
        inv_rev.status = EntryStatus::Reversed;

        let input = CashBasisInput {
            accounts: metas,
            lines: vec![
                inv_ar,
                inv_rev,
                // Payment JE Mar 15
                acc_line(21, 200, 1, Side::Debit, 100_000, d(2026, 3, 15), 1),
                acc_line(22, 200, 2, Side::Credit, 100_000, d(2026, 3, 15), 2),
                // Refund JE May 10
                acc_line(23, 201, 2, Side::Debit, 100_000, d(2026, 5, 10), 1),
                acc_line(24, 201, 1, Side::Credit, 100_000, d(2026, 5, 10), 2),
                // Bill JE Mar 6
                acc_line(31, 300, 5, Side::Debit, 40_000, d(2026, 3, 6), 1),
                acc_line(32, 300, 3, Side::Credit, 40_000, d(2026, 3, 6), 2),
                // Vendor payment JE Mar 16
                acc_line(41, 400, 3, Side::Debit, 40_000, d(2026, 3, 16), 1),
                acc_line(42, 400, 1, Side::Credit, 40_000, d(2026, 3, 16), 2),
                // Vendor payment void reversal JE May 12
                acc_line(43, 401, 1, Side::Debit, 40_000, d(2026, 5, 12), 1),
                acc_line(44, 401, 3, Side::Credit, 40_000, d(2026, 5, 12), 2),
            ],
            invoice_entry_ids: HashSet::from([uid(100)]),
            bill_entry_ids: HashSet::from([uid(300)]),
            credit_note_entry_ids: HashSet::new(),
            debit_note_entry_ids: HashSet::new(),
            applications: vec![
                CashBasisApplication {
                    kind: CashBasisApplicationKind::PaymentApplication,
                    application_id: uid(500),
                    parent_id: uid(501),
                    source_journal_entry_id: uid(100),
                    source_total: Cents(100_000),
                    counterpart_journal_entry_id: None,
                    counterpart_total: None,
                    applied_amount: Cents(100_000),
                    cash_date: d(2026, 3, 15),
                    voided_on: Some(d(2026, 5, 10)),
                },
                CashBasisApplication {
                    kind: CashBasisApplicationKind::BillApplication,
                    application_id: uid(600),
                    parent_id: uid(601),
                    source_journal_entry_id: uid(300),
                    source_total: Cents(40_000),
                    counterpart_journal_entry_id: None,
                    counterpart_total: None,
                    applied_amount: Cents(40_000),
                    cash_date: d(2026, 3, 16),
                    voided_on: Some(d(2026, 5, 12)),
                },
            ],
            filter: CashBasisFilter::default(),
        };

        let ledger = transform_to_cash_basis(&input).unwrap();

        // Closed March: revenue $1,000, expense $400, net income $600, Bank $600, no unapplied!
        let mar_pl = profit_loss(&ledger.to_posted_lines(), &pl_accounts, d(2026, 3, 1), d(2026, 3, 31)).unwrap();
        assert_eq!(mar_pl.revenue_total, Cents(100_000));
        assert_eq!(mar_pl.expense_total, Cents(40_000));
        assert_eq!(mar_pl.net_income, Cents(60_000));

        let mar_bs = balance_sheet(
            &ledger.to_as_of_posted_lines(d(2026, 3, 31)).unwrap(),
            &tb_accounts,
            d(2026, 3, 31),
        )
        .unwrap();
        assert!(mar_bs.in_balance);
        assert_eq!(mar_bs.asset_total, Cents(60_000));
        assert_eq!(mar_bs.liability_total, Cents::ZERO);
        assert_eq!(mar_bs.current_earnings, Cents(60_000));

        // May: revenue -$1,000, expense -$400, net income -$600; May 31 BS nets to $0!
        let may_pl = profit_loss(&ledger.to_posted_lines(), &pl_accounts, d(2026, 5, 1), d(2026, 5, 31)).unwrap();
        assert_eq!(may_pl.revenue_total, Cents(-100_000));
        assert_eq!(may_pl.expense_total, Cents(-40_000));
        assert_eq!(may_pl.net_income, Cents(-60_000));

        let may_bs = balance_sheet(
            &ledger.to_as_of_posted_lines(d(2026, 5, 31)).unwrap(),
            &tb_accounts,
            d(2026, 5, 31),
        )
        .unwrap();
        assert!(may_bs.in_balance);
        assert_eq!(may_bs.asset_total, Cents::ZERO);
        assert_eq!(may_bs.liability_total, Cents::ZERO);
        assert_eq!(may_bs.current_earnings, Cents::ZERO);
    }

    proptest! {
        #[test]
        fn proration_always_sums_to_target_without_sign_flips(
            positives in prop::collection::vec(1i64..=1_000_000, 1..8),
            negatives in prop::collection::vec(1i64..=50_000, 0..3),
            pay_num in 1i64..=1000,
            pay_den in 1i64..=1000,
        ) {
            let pos_sum: i64 = positives.iter().sum();
            let neg_sum: i64 = negatives.iter().sum();
            prop_assume!(pos_sum > neg_sum);
            let total = pos_sum - neg_sum;
            let applied = ((i128::from(total) * i128::from(pay_num.min(pay_den))) / i128::from(pay_den)).max(1) as i64;

            let mut weights: Vec<i64> = positives;
            weights.extend(negatives.into_iter().map(|n| -n));

            let out = prorate_signed_cents(&weights, applied).unwrap();
            prop_assert_eq!(out.len(), weights.len());
            prop_assert_eq!(out.iter().map(|&x| i128::from(x)).sum::<i128>(), i128::from(applied));

            let total_128 = i128::from(total);
            let applied_128 = i128::from(applied);
            for (&w, &p) in weights.iter().zip(out.iter()) {
                if w > 0 {
                    prop_assert!(p >= 0, "positive weight {w} produced negative allocation {p}");
                } else {
                    prop_assert!(p <= 0, "negative weight {w} produced positive allocation {p}");
                }
                let err = (i128::from(p) * total_128 - i128::from(w) * applied_128).abs();
                prop_assert!(err < total_128, "allocation error >= 1 cent for weight {w}: got {p}");
            }
        }

        #[test]
        fn arbitrary_balanced_ledger_with_orphans_and_partial_applications_always_balances_on_cash_basis(
            inv_lines in prop::collection::vec(100i64..=50_000, 1..5),
            inv_discount_pct in 0i64..=20,
            inv_pay_pct in 0i64..=100,
            orphan_ar in 0i64..=50_000,
            bill_lines in prop::collection::vec(100i64..=50_000, 1..5),
            bill_pay_pct in 0i64..=100,
            orphan_ap in 0i64..=50_000,
            cash_sale in 0i64..=50_000,
            void_inv_app in any::<bool>(),
            void_bill_app in any::<bool>(),
            as_of_day in 1u32..=28,
        ) {
            let tb_accounts = accounts_with_synthetic(&[
                tb_acct(1, "1010", "Bank", AccountType::Asset, NormalBalance::Debit),
                tb_acct(2, "1100", "AR", AccountType::Asset, NormalBalance::Debit),
                tb_acct(3, "2000", "AP", AccountType::Liability, NormalBalance::Credit),
                tb_acct(4, "4000", "Rev A", AccountType::Revenue, NormalBalance::Credit),
                tb_acct(5, "4010", "Rev B", AccountType::Revenue, NormalBalance::Credit),
                tb_acct(6, "4900", "Discounts", AccountType::Revenue, NormalBalance::Debit),
                tb_acct(7, "5000", "Exp A", AccountType::Expense, NormalBalance::Debit),
                tb_acct(8, "5010", "Exp B", AccountType::Expense, NormalBalance::Debit),
            ]);
            let metas = vec![
                meta(1, Some(AccountSubType::Bank)),
                meta(2, Some(AccountSubType::AccountsReceivable)),
                meta(3, Some(AccountSubType::AccountsPayable)),
                meta(4, Some(AccountSubType::Income)),
                meta(5, Some(AccountSubType::Income)),
                meta(6, Some(AccountSubType::Income)),
                meta(7, Some(AccountSubType::Cogs)),
                meta(8, Some(AccountSubType::OtherExpense)),
            ];

            let mut lines = Vec::new();
            let mut next_line_id = 1_000u128;
            let mut applications = Vec::new();

            // 1. Invoice (entry 100) on Jan 3
            let inv_sub: i64 = inv_lines.iter().sum();
            let inv_disc = (inv_sub * inv_discount_pct) / 100;
            let inv_total = inv_sub - inv_disc;
            lines.push(acc_line(next_line_id, 100, 2, Side::Debit, inv_total, d(2026, 1, 3), 1));
            next_line_id += 1;
            for (i, &amt) in inv_lines.iter().enumerate() {
                let acct = if i % 2 == 0 { 4 } else { 5 };
                lines.push(acc_line(next_line_id, 100, acct, Side::Credit, amt, d(2026, 1, 3), (i + 2) as i32));
                next_line_id += 1;
            }
            if inv_disc > 0 {
                lines.push(acc_line(next_line_id, 100, 6, Side::Debit, inv_disc, d(2026, 1, 3), 99));
                next_line_id += 1;
            }

            // 2. Customer payment on Jan 12 (applied portion + possible overpayment)
            let inv_applied = (inv_total * inv_pay_pct) / 100;
            let pay_amount = inv_applied + (orphan_ar / 2);
            if pay_amount > 0 {
                lines.push(acc_line(next_line_id, 101, 1, Side::Debit, pay_amount, d(2026, 1, 12), 1));
                next_line_id += 1;
                lines.push(acc_line(next_line_id, 101, 2, Side::Credit, pay_amount, d(2026, 1, 12), 2));
                next_line_id += 1;
            }
            if inv_applied > 0 {
                applications.push(CashBasisApplication {
                    kind: CashBasisApplicationKind::PaymentApplication,
                    application_id: uid(501),
                    parent_id: uid(601),
                    source_journal_entry_id: uid(100),
                    source_total: Cents(inv_total),
                    counterpart_journal_entry_id: None,
                    counterpart_total: None,
                    applied_amount: Cents(inv_applied),
                    cash_date: d(2026, 1, 12),
                    voided_on: void_inv_app.then_some(d(2026, 1, 22)),
                });
            }

            // 3. Orphan bank row categorized straight to AR on Jan 8
            if orphan_ar > 0 {
                lines.push(acc_line(next_line_id, 102, 1, Side::Debit, orphan_ar, d(2026, 1, 8), 1));
                next_line_id += 1;
                lines.push(acc_line(next_line_id, 102, 2, Side::Credit, orphan_ar, d(2026, 1, 8), 2));
                next_line_id += 1;
            }

            // 4. Bill (entry 200) on Jan 4
            let bill_total: i64 = bill_lines.iter().sum();
            lines.push(acc_line(next_line_id, 200, 3, Side::Credit, bill_total, d(2026, 1, 4), 1));
            next_line_id += 1;
            for (i, &amt) in bill_lines.iter().enumerate() {
                let acct = if i % 2 == 0 { 7 } else { 8 };
                lines.push(acc_line(next_line_id, 200, acct, Side::Debit, amt, d(2026, 1, 4), (i + 2) as i32));
                next_line_id += 1;
            }

            // 5. Vendor payment on Jan 18
            let bill_applied = (bill_total * bill_pay_pct) / 100;
            let vp_amount = bill_applied + (orphan_ap / 2);
            if vp_amount > 0 {
                lines.push(acc_line(next_line_id, 201, 3, Side::Debit, vp_amount, d(2026, 1, 18), 1));
                next_line_id += 1;
                lines.push(acc_line(next_line_id, 201, 1, Side::Credit, vp_amount, d(2026, 1, 18), 2));
                next_line_id += 1;
            }
            if bill_applied > 0 {
                applications.push(CashBasisApplication {
                    kind: CashBasisApplicationKind::BillApplication,
                    application_id: uid(502),
                    parent_id: uid(602),
                    source_journal_entry_id: uid(200),
                    source_total: Cents(bill_total),
                    counterpart_journal_entry_id: None,
                    counterpart_total: None,
                    applied_amount: Cents(bill_applied),
                    cash_date: d(2026, 1, 18),
                    voided_on: void_bill_app.then_some(d(2026, 1, 25)),
                });
            }

            // 6. Orphan bank outflow straight to AP on Jan 10
            if orphan_ap > 0 {
                lines.push(acc_line(next_line_id, 202, 3, Side::Debit, orphan_ap, d(2026, 1, 10), 1));
                next_line_id += 1;
                lines.push(acc_line(next_line_id, 202, 1, Side::Credit, orphan_ap, d(2026, 1, 10), 2));
                next_line_id += 1;
            }

            // 7. Direct cash sale on Jan 15
            if cash_sale > 0 {
                lines.push(acc_line(next_line_id, 300, 1, Side::Debit, cash_sale, d(2026, 1, 15), 1));
                next_line_id += 1;
                lines.push(acc_line(next_line_id, 300, 4, Side::Credit, cash_sale, d(2026, 1, 15), 2));
            }

            let input = CashBasisInput {
                accounts: metas,
                lines,
                invoice_entry_ids: HashSet::from([uid(100)]),
                bill_entry_ids: HashSet::from([uid(200)]),
                credit_note_entry_ids: HashSet::new(),
                debit_note_entry_ids: HashSet::new(),
                applications,
                filter: CashBasisFilter::default(),
            };

            let as_of = d(2026, 1, as_of_day);
            let ledger = transform_to_cash_basis(&input).unwrap();
            let posted = ledger.to_as_of_posted_lines(as_of).unwrap();

            let tb = trial_balance(&posted, &tb_accounts, as_of).unwrap();
            prop_assert!(tb.in_balance, "TB out of balance on {as_of}: diff={}", tb.difference);
            prop_assert_eq!(tb.difference, Cents::ZERO);

            let bs = balance_sheet(&posted, &tb_accounts, as_of).unwrap();
            prop_assert!(bs.in_balance, "BS out of balance on {as_of}");
        }
    }
}
