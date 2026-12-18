//! Pure customer credit note rules: status, field validation, totals
//! calculation (reusing [`crate::invoice`] and [`crate::tax_rate`]), the GL
//! posting entry builder (Dr revenue / Dr tax payable / Cr A/R), and
//! application-limit enforcement (`applied <= credit_note.total` and
//! `paid + credited <= invoice.total`).
//!
//! No I/O, no clock, no database.

use std::collections::HashSet;
use std::fmt;
use std::str::FromStr;

use chrono::NaiveDate;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

use crate::Cents;
use crate::account::ParseEnumError;
use crate::invoice::{
    self, ComputedInvoiceLine, InvoiceCalculationError, InvoiceLineCalcInput, InvoiceStatus, InvoiceValidationError,
    Quantity,
};
use crate::ledger::Side;

pub const MAX_CREDIT_NOTE_NUMBER_CHARS: usize = 100;
pub const MAX_REASON_CHARS: usize = 200;
pub const MAX_NOTES_CHARS: usize = 10_000;
pub const MAX_DESCRIPTION_CHARS: usize = 2_000;
pub const MAX_ORIGINATED_FROM_CHARS: usize = 100;
pub const MAX_EXTERNAL_CHARS: usize = 200;
pub const DEFAULT_CURRENCY: &str = "USD";
pub const END_REASON_UNAPPLIED: &str = "unapplied";

/// Lifecycle state of a customer credit note.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CreditNoteStatus {
    #[default]
    Draft,
    Posted,
    Void,
}

impl CreditNoteStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            CreditNoteStatus::Draft => "draft",
            CreditNoteStatus::Posted => "posted",
            CreditNoteStatus::Void => "void",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "draft" => CreditNoteStatus::Draft,
            "posted" => CreditNoteStatus::Posted,
            "void" => CreditNoteStatus::Void,
            _ => return None,
        })
    }

    /// Maps the legacy Rails `books_credit_notes.status` integer enum
    /// (`0 = draft`, `1 = posted`, `2 = void`).
    pub fn from_rails_enum(raw: i32) -> Option<Self> {
        Some(match raw {
            0 => CreditNoteStatus::Draft,
            1 => CreditNoteStatus::Posted,
            2 => CreditNoteStatus::Void,
            _ => return None,
        })
    }

    pub const fn is_draft(self) -> bool {
        matches!(self, CreditNoteStatus::Draft)
    }

    fn as_invoice_status(self) -> InvoiceStatus {
        match self {
            CreditNoteStatus::Draft => InvoiceStatus::Draft,
            CreditNoteStatus::Posted => InvoiceStatus::Posted,
            CreditNoteStatus::Void => InvoiceStatus::Void,
        }
    }
}

impl fmt::Display for CreditNoteStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for CreditNoteStatus {
    type Err = ParseEnumError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| ParseEnumError {
            kind: "credit_note_status",
            value: s.to_owned(),
        })
    }
}

// ── Field validation & totals ─────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum CreditNoteValidationError {
    #[error("unit_price_cents must be zero or positive")]
    NegativeUnitPrice,
    #[error(transparent)]
    Invoice(#[from] InvoiceValidationError),
}

pub fn validate_unit_price(unit_price: Cents) -> Result<Cents, CreditNoteValidationError> {
    if unit_price.is_negative() {
        return Err(CreditNoteValidationError::NegativeUnitPrice);
    }
    Ok(unit_price)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum CreditNoteCalculationError {
    #[error("unit_price_cents must be zero or positive")]
    NegativeUnitPrice,
    #[error("amount_applied_cents must be zero or positive")]
    NegativeAmountApplied,
    #[error("amount_applied_cents ({applied}) exceeds credit note total ({total})")]
    AppliedExceedsTotal { applied: Cents, total: Cents },
    #[error(transparent)]
    Invoice(#[from] InvoiceCalculationError),
    #[error("credit note calculation overflowed Cents range")]
    Overflow,
}

/// Complete computed totals for a credit note returned by
/// [`calculate_credit_note_totals`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComputedCreditNoteTotals {
    pub lines: Vec<ComputedInvoiceLine>,
    pub subtotal: Cents,
    pub tax: Cents,
    pub total: Cents,
    pub amount_applied: Cents,
    pub balance_remaining: Cents,
}

/// Computes credit note line amounts, line taxes, subtotal, tax, total, and
/// remaining unapplied balance using exact integer half-up math via
/// [`invoice::calculate_totals`] (with zero discount) and
/// [`crate::tax_rate::calculate_tax`].
pub fn calculate_credit_note_totals(
    lines: &[InvoiceLineCalcInput],
    amount_applied: Cents,
    status: CreditNoteStatus,
) -> Result<ComputedCreditNoteTotals, CreditNoteCalculationError> {
    if amount_applied.is_negative() {
        return Err(CreditNoteCalculationError::NegativeAmountApplied);
    }
    for line in lines {
        if line.unit_price.is_negative() {
            return Err(CreditNoteCalculationError::NegativeUnitPrice);
        }
    }

    let computed = invoice::calculate_totals(lines, Cents::ZERO, amount_applied, status.as_invoice_status())?;

    if amount_applied > computed.total {
        return Err(CreditNoteCalculationError::AppliedExceedsTotal {
            applied: amount_applied,
            total: computed.total,
        });
    }

    Ok(ComputedCreditNoteTotals {
        lines: computed.lines,
        subtotal: computed.subtotal,
        tax: computed.tax,
        total: computed.total,
        amount_applied,
        balance_remaining: computed.balance_due,
    })
}

/// Recomputed application-side balances for a credit note. Document totals
/// (`subtotal_cents`, `tax_cents`, `total_cents`) are never altered here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecomputedCreditNoteBalances {
    pub amount_applied_cents: Cents,
    pub balance_remaining_cents: Cents,
}

pub fn recompute_credit_note_balances(
    total_cents: Cents,
    status: CreditNoteStatus,
    active_applied_cents: Cents,
) -> Result<RecomputedCreditNoteBalances, CreditNoteCalculationError> {
    if active_applied_cents.is_negative() {
        return Err(CreditNoteCalculationError::NegativeAmountApplied);
    }
    if active_applied_cents > total_cents {
        return Err(CreditNoteCalculationError::AppliedExceedsTotal {
            applied: active_applied_cents,
            total: total_cents,
        });
    }
    let balance_remaining_cents = match status {
        CreditNoteStatus::Void => Cents::ZERO,
        CreditNoteStatus::Draft | CreditNoteStatus::Posted => total_cents
            .checked_sub(active_applied_cents)
            .ok_or(CreditNoteCalculationError::Overflow)?,
    };
    Ok(RecomputedCreditNoteBalances {
        amount_applied_cents: active_applied_cents,
        balance_remaining_cents,
    })
}

/// Re-exported line amount helper for convenience in callers and tests.
pub fn calculate_line_amount(quantity: Quantity, unit_price: Cents) -> Result<Cents, CreditNoteCalculationError> {
    if unit_price.is_negative() {
        return Err(CreditNoteCalculationError::NegativeUnitPrice);
    }
    Ok(invoice::calculate_line_amount(quantity, unit_price)?)
}

// ── GL posting entry builder ──────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum CreditNotePostingError {
    #[error("credit note must have at least one line to post")]
    EmptyCreditNote,
    #[error("accounts receivable account is not configured in company settings")]
    MissingArAccount,
    #[error("default revenue account is not configured in company settings")]
    MissingDefaultRevenueAccount,
    #[error("tax payable account is not configured in company settings")]
    MissingTaxPayableAccount,
    #[error("credit note total cannot be negative")]
    NegativeTotal,
    #[error("credit note produces no non-zero journal lines to post")]
    ZeroEntry,
    #[error("credit note posting entry does not balance (debits={debits}, credits={credits})")]
    UnbalancedEntry { debits: Cents, credits: Cents },
    #[error("credit note sequence prefix or next number is invalid")]
    InvalidSequence,
    #[error("credit note posting calculation overflowed Cents range")]
    Overflow,
}

impl CreditNotePostingError {
    /// Stable error codes matching [`crate::invoice::InvoicePostingError`] where shared.
    pub const fn code(&self) -> &'static str {
        match self {
            CreditNotePostingError::EmptyCreditNote => "credit_note_has_no_lines",
            CreditNotePostingError::MissingArAccount => "ar_account_not_configured",
            CreditNotePostingError::MissingDefaultRevenueAccount => "default_revenue_account_not_configured",
            CreditNotePostingError::MissingTaxPayableAccount => "tax_payable_account_not_configured",
            CreditNotePostingError::NegativeTotal => "negative_credit_note_total",
            CreditNotePostingError::ZeroEntry => "credit_note_entry_empty",
            CreditNotePostingError::UnbalancedEntry { .. } => "unbalanced_credit_note_entry",
            CreditNotePostingError::InvalidSequence => "invalid_credit_note_sequence",
            CreditNotePostingError::Overflow => "amount_overflow",
        }
    }
}

/// Company-level posting accounts configured in `company_settings` (same
/// resolvers invoices use; no account is ever created on the fly).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CreditNotePostingAccounts {
    pub ar_account_id: Option<Uuid>,
    pub default_revenue_account_id: Option<Uuid>,
    pub tax_payable_account_id: Option<Uuid>,
}

/// One resolved credit note line passed into [`build_posting_entry`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreditNotePostingLine {
    pub description: String,
    pub amount_cents: Cents,
    pub tax_amount_cents: Cents,
    /// Explicit tax-collected account from the line's tax rate (resolved via
    /// [`crate::tax_rate::tax_account_for`] on [`crate::tax_rate::TaxSide::Sales`]).
    /// `None` falls back to [`CreditNotePostingAccounts::tax_payable_account_id`].
    pub tax_collected_account_id: Option<Uuid>,
    /// Explicit revenue account on the line. `None` falls back to
    /// [`CreditNotePostingAccounts::default_revenue_account_id`].
    pub revenue_account_id: Option<Uuid>,
}

/// Inputs to the single pure credit note posting journal-entry builder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreditNotePostingInput<'a> {
    pub credit_note_number: &'a str,
    pub customer_name: &'a str,
    pub contact_id: Uuid,
    pub issue_date: NaiveDate,
    pub ledger_start_date: NaiveDate,
    pub total_cents: Cents,
    /// Fallback credit-note-level tax when every line has `tax_amount_cents == 0`
    /// (for externally-sourced credit notes whose stored totals are trusted).
    pub fallback_tax_cents: Cents,
    pub lines: &'a [CreditNotePostingLine],
    pub accounts: CreditNotePostingAccounts,
}

/// One balanced journal line produced by [`build_posting_entry`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuiltCreditNoteJournalLine {
    pub account_id: Uuid,
    pub side: Side,
    pub amount: Cents,
    pub memo: String,
}

/// Complete journal entry blueprint produced by [`build_posting_entry`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuiltCreditNoteEntry {
    pub entry_date: NaiveDate,
    pub memo: String,
    pub contact_id: Uuid,
    pub lines: Vec<BuiltCreditNoteJournalLine>,
}

/// The single pure domain function that builds the double-entry journal entry
/// for posting a customer credit note (the mirror of [`invoice::build_posting_entry`]):
///
/// - Refuses empty credit notes, negative totals, zero entries, and any missing
///   required account from `company_settings` (never creates accounts).
/// - Dated `max(issue_date, ledger_start_date)` via [`invoice::effective_posting_date`].
/// - Memo `"Credit note <number> - <customer>"`, with `contact_id` set.
/// - **Dr Revenue** grouped by resolved `revenue_account_id` in first-seen order
///   (omitting zero-sum groups).
/// - **Dr Tax Payable** (or each tax rate's `collected_account_id`) grouped by
///   tax account in first-seen order (falling back to `fallback_tax_cents` when
///   every line tax is zero).
/// - **Cr Accounts Receivable** for `total_cents > 0`.
/// - Verifies at least two positive lines and `total_debits == total_credits`.
pub fn build_posting_entry(input: &CreditNotePostingInput<'_>) -> Result<BuiltCreditNoteEntry, CreditNotePostingError> {
    if input.lines.is_empty() {
        return Err(CreditNotePostingError::EmptyCreditNote);
    }
    if input.total_cents.is_negative() {
        return Err(CreditNotePostingError::NegativeTotal);
    }
    let ar_account_id = input
        .accounts
        .ar_account_id
        .ok_or(CreditNotePostingError::MissingArAccount)?;

    let number = input.credit_note_number.trim();
    let customer = input.customer_name.trim();
    let entry_date = invoice::effective_posting_date(input.issue_date, input.ledger_start_date);
    let memo = format!("Credit note {number} - {customer}");

    let mut journal_lines: Vec<BuiltCreditNoteJournalLine> = Vec::new();

    // 1. Dr Revenue grouped by resolved revenue account in first-seen order.
    struct RevenueGroup<'a> {
        account_id: Uuid,
        total: Cents,
        count: usize,
        first_description: &'a str,
    }
    let mut rev_groups: Vec<RevenueGroup<'_>> = Vec::new();

    for line in input.lines {
        let account_id = match line.revenue_account_id {
            Some(id) => id,
            None => input
                .accounts
                .default_revenue_account_id
                .ok_or(CreditNotePostingError::MissingDefaultRevenueAccount)?,
        };
        if let Some(group) = rev_groups.iter_mut().find(|g| g.account_id == account_id) {
            group.total = group
                .total
                .checked_add(line.amount_cents)
                .ok_or(CreditNotePostingError::Overflow)?;
            group.count += 1;
        } else {
            rev_groups.push(RevenueGroup {
                account_id,
                total: line.amount_cents,
                count: 1,
                first_description: line.description.trim(),
            });
        }
    }

    for group in rev_groups {
        if group.total.is_zero() {
            continue;
        }
        let (side, amount) = if group.total.is_positive() {
            (Side::Debit, group.total)
        } else {
            let neg = group.total.0.checked_neg().ok_or(CreditNotePostingError::Overflow)?;
            (Side::Credit, Cents(neg))
        };
        let line_memo = if group.count == 1 {
            if group.first_description.is_empty() {
                "Credit note line".to_owned()
            } else {
                group.first_description.to_owned()
            }
        } else {
            format!("{} line items", group.count)
        };
        journal_lines.push(BuiltCreditNoteJournalLine {
            account_id: group.account_id,
            side,
            amount,
            memo: line_memo,
        });
    }

    // 2. Dr Tax Payable grouped by resolved tax account in first-seen order.
    let mut tax_groups: Vec<(Uuid, Cents)> = Vec::new();
    let mut any_line_tax = false;

    for line in input.lines {
        if line.tax_amount_cents.is_zero() {
            continue;
        }
        any_line_tax = true;
        let tax_account_id = match line.tax_collected_account_id {
            Some(id) => id,
            None => input
                .accounts
                .tax_payable_account_id
                .ok_or(CreditNotePostingError::MissingTaxPayableAccount)?,
        };
        if let Some((_, sum)) = tax_groups.iter_mut().find(|(id, _)| *id == tax_account_id) {
            *sum = sum
                .checked_add(line.tax_amount_cents)
                .ok_or(CreditNotePostingError::Overflow)?;
        } else {
            tax_groups.push((tax_account_id, line.tax_amount_cents));
        }
    }

    if !any_line_tax && !input.fallback_tax_cents.is_zero() {
        let tax_account_id = input
            .accounts
            .tax_payable_account_id
            .ok_or(CreditNotePostingError::MissingTaxPayableAccount)?;
        tax_groups.push((tax_account_id, input.fallback_tax_cents));
    }

    for (tax_account_id, tax_sum) in tax_groups {
        if tax_sum.is_zero() {
            continue;
        }
        let (side, amount) = if tax_sum.is_positive() {
            (Side::Debit, tax_sum)
        } else {
            let neg = tax_sum.0.checked_neg().ok_or(CreditNotePostingError::Overflow)?;
            (Side::Credit, Cents(neg))
        };
        journal_lines.push(BuiltCreditNoteJournalLine {
            account_id: tax_account_id,
            side,
            amount,
            memo: format!("Tax on credit note {number}"),
        });
    }

    // 3. Cr Accounts Receivable for total_cents > 0.
    if input.total_cents.is_positive() {
        journal_lines.push(BuiltCreditNoteJournalLine {
            account_id: ar_account_id,
            side: Side::Credit,
            amount: input.total_cents,
            memo: format!("Credit note {number}"),
        });
    }

    let mut debits = Cents::ZERO;
    let mut credits = Cents::ZERO;
    for l in &journal_lines {
        match l.side {
            Side::Debit => {
                debits = debits.checked_add(l.amount).ok_or(CreditNotePostingError::Overflow)?;
            }
            Side::Credit => {
                credits = credits.checked_add(l.amount).ok_or(CreditNotePostingError::Overflow)?;
            }
        }
    }

    if journal_lines.len() < 2 || debits.is_zero() {
        return Err(CreditNotePostingError::ZeroEntry);
    }
    if debits != credits {
        return Err(CreditNotePostingError::UnbalancedEntry { debits, credits });
    }

    Ok(BuiltCreditNoteEntry {
        entry_date,
        memo,
        contact_id: input.contact_id,
        lines: journal_lines,
    })
}

// ── Application limits ────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CreditApplicationTarget {
    pub invoice_id: Uuid,
    pub amount: Cents,
    pub invoice_status: InvoiceStatus,
    pub invoice_contact_id: Uuid,
    pub invoice_total_cents: Cents,
    /// Sum of active payment applications already applied to this invoice.
    pub invoice_active_payments_cents: Cents,
    /// Sum of active credit note applications already applied to this invoice.
    pub invoice_active_credits_cents: Cents,
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum CreditApplicationError {
    #[error("credit note is not posted (status: {status}); post it first")]
    CreditNoteNotPosted { status: CreditNoteStatus },
    #[error("at least one application is required")]
    NoApplications,
    #[error("duplicate invoice {invoice_id} in application list")]
    DuplicateInvoice { invoice_id: Uuid },
    #[error("credit note already has an active application to invoice {invoice_id}")]
    AlreadyAppliedToInvoice { invoice_id: Uuid },
    #[error("application amount must be greater than zero")]
    NonPositiveAmount,
    #[error("invoice {invoice_id} is not posted (status: {status}); post it first")]
    InvoiceNotPosted { invoice_id: Uuid, status: InvoiceStatus },
    #[error("invoices must belong to the credit note's customer")]
    MixedCustomers,
    #[error("total applied ({requested_total}) exceeds credit note total ({credit_note_total})")]
    ExceedsCreditNote {
        requested_total: Cents,
        credit_note_total: Cents,
    },
    #[error(
        "application of {amount} would push invoice {invoice_id} paid + credited ({paid_plus_credited}) over invoice total ({invoice_total})"
    )]
    ExceedsInvoiceBalance {
        invoice_id: Uuid,
        amount: Cents,
        paid_plus_credited: Cents,
        invoice_total: Cents,
    },
    #[error("monetary calculation overflow")]
    Overflow,
}

impl CreditApplicationError {
    pub const fn code(&self) -> &'static str {
        match self {
            CreditApplicationError::CreditNoteNotPosted { .. } => "credit_note_not_posted",
            CreditApplicationError::NoApplications => "NO_APPLICATIONS",
            CreditApplicationError::DuplicateInvoice { .. } => "duplicate_invoice",
            CreditApplicationError::AlreadyAppliedToInvoice { .. } => "application_already_exists",
            CreditApplicationError::NonPositiveAmount => "invalid_amount",
            CreditApplicationError::InvoiceNotPosted { .. } => "INVOICE_NOT_POSTED",
            CreditApplicationError::MixedCustomers => "MIXED_CUSTOMERS",
            CreditApplicationError::ExceedsCreditNote { .. } => "exceeds_credit_note",
            CreditApplicationError::ExceedsInvoiceBalance { .. } => "EXCEEDS_INVOICE_BALANCE",
            CreditApplicationError::Overflow => "amount_overflow",
        }
    }
}

/// Validates a batch of credit note applications against:
/// - Credit note status (`posted` only)
/// - Non-empty batch, strictly positive amounts, no duplicate or already-active invoice
/// - Each invoice is `posted` and belongs to the same customer
/// - `already_applied_on_cn + batch_total <= credit_note_total`
/// - For each invoice: `paid + credited + amount <= invoice_total`
///
/// Returns the total `Cents` being applied in this batch on success.
pub fn validate_application_batch(
    credit_note_status: CreditNoteStatus,
    credit_note_contact_id: Uuid,
    credit_note_total: Cents,
    already_applied_on_cn: Cents,
    existing_active_invoice_ids: &HashSet<Uuid>,
    targets: &[CreditApplicationTarget],
) -> Result<Cents, CreditApplicationError> {
    if credit_note_status != CreditNoteStatus::Posted {
        return Err(CreditApplicationError::CreditNoteNotPosted {
            status: credit_note_status,
        });
    }

    if targets.is_empty() {
        return Err(CreditApplicationError::NoApplications);
    }

    let mut seen_invoices = HashSet::with_capacity(targets.len());
    let mut batch_total = Cents::ZERO;

    for t in targets {
        if !seen_invoices.insert(t.invoice_id) {
            return Err(CreditApplicationError::DuplicateInvoice {
                invoice_id: t.invoice_id,
            });
        }
        if existing_active_invoice_ids.contains(&t.invoice_id) {
            return Err(CreditApplicationError::AlreadyAppliedToInvoice {
                invoice_id: t.invoice_id,
            });
        }
        if t.amount <= Cents::ZERO {
            return Err(CreditApplicationError::NonPositiveAmount);
        }
        if t.invoice_status != InvoiceStatus::Posted {
            return Err(CreditApplicationError::InvoiceNotPosted {
                invoice_id: t.invoice_id,
                status: t.invoice_status,
            });
        }
        if t.invoice_contact_id != credit_note_contact_id {
            return Err(CreditApplicationError::MixedCustomers);
        }
        batch_total = batch_total
            .checked_add(t.amount)
            .ok_or(CreditApplicationError::Overflow)?;
    }

    let new_applied_total = already_applied_on_cn
        .checked_add(batch_total)
        .ok_or(CreditApplicationError::Overflow)?;
    if new_applied_total > credit_note_total {
        return Err(CreditApplicationError::ExceedsCreditNote {
            requested_total: new_applied_total,
            credit_note_total,
        });
    }

    for t in targets {
        let paid_plus_credited = t
            .invoice_active_payments_cents
            .checked_add(t.invoice_active_credits_cents)
            .and_then(|v| v.checked_add(t.amount))
            .ok_or(CreditApplicationError::Overflow)?;
        if paid_plus_credited > t.invoice_total_cents {
            return Err(CreditApplicationError::ExceedsInvoiceBalance {
                invoice_id: t.invoice_id,
                amount: t.amount,
                paid_plus_credited,
                invoice_total: t.invoice_total_cents,
            });
        }
    }

    Ok(batch_total)
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn d(y: i32, m: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, day).unwrap()
    }

    #[test]
    fn totals_compute_half_up_line_amount_and_tax_at_millipercent_scale() {
        // Mirrors Rails post_spec: 10% (10_000 millipercent) on $250.00 = $25.00 tax, $275.00 total.
        let lines = [InvoiceLineCalcInput {
            quantity: Quantity::ONE,
            unit_price: Cents(25_000),
            tax_rate_millipercent: Some(10_000),
        }];
        let totals = calculate_credit_note_totals(&lines, Cents::ZERO, CreditNoteStatus::Draft).unwrap();
        assert_eq!(totals.subtotal, Cents(25_000));
        assert_eq!(totals.tax, Cents(2_500));
        assert_eq!(totals.total, Cents(27_500));
        assert_eq!(totals.balance_remaining, Cents(27_500));
        assert_eq!(totals.lines[0].amount, Cents(25_000));
        assert_eq!(totals.lines[0].tax_amount, Cents(2_500));
    }

    #[test]
    fn totals_round_half_up_fractional_quantity_and_tax() {
        // 1.5 * 333 cents = 499.5 -> 500 cents (half up).
        // 8.875% (8875) of 500 = 44.375 -> 44 cents.
        let lines = [InvoiceLineCalcInput {
            quantity: "1.5".parse().unwrap(),
            unit_price: Cents(333),
            tax_rate_millipercent: Some(8_875),
        }];
        let totals = calculate_credit_note_totals(&lines, Cents::ZERO, CreditNoteStatus::Posted).unwrap();
        assert_eq!(totals.lines[0].amount, Cents(500));
        assert_eq!(totals.lines[0].tax_amount, Cents(44));
        assert_eq!(totals.subtotal, Cents(500));
        assert_eq!(totals.tax, Cents(44));
        assert_eq!(totals.total, Cents(544));
    }

    #[test]
    fn totals_refuse_negative_unit_price() {
        let lines = [InvoiceLineCalcInput {
            quantity: Quantity::ONE,
            unit_price: Cents(-100),
            tax_rate_millipercent: None,
        }];
        assert_eq!(
            calculate_credit_note_totals(&lines, Cents::ZERO, CreditNoteStatus::Draft),
            Err(CreditNoteCalculationError::NegativeUnitPrice)
        );
    }

    #[test]
    fn posting_entry_debits_revenue_and_tax_and_credits_ar() {
        let ar = Uuid::now_v7();
        let rev_default = Uuid::now_v7();
        let rev_consulting = Uuid::now_v7();
        let tax_acct = Uuid::now_v7();
        let contact = Uuid::now_v7();

        let lines = [
            CreditNotePostingLine {
                description: "Overcharge".to_owned(),
                amount_cents: Cents(10_000),
                tax_amount_cents: Cents(1_000),
                tax_collected_account_id: None,
                revenue_account_id: None,
            },
            CreditNotePostingLine {
                description: "Consulting refund".to_owned(),
                amount_cents: Cents(15_000),
                tax_amount_cents: Cents(1_500),
                tax_collected_account_id: None,
                revenue_account_id: Some(rev_consulting),
            },
        ];

        let entry = build_posting_entry(&CreditNotePostingInput {
            credit_note_number: "CN-00001",
            customer_name: "Acme Corp",
            contact_id: contact,
            issue_date: d(2026, 1, 15),
            ledger_start_date: d(2026, 1, 1),
            total_cents: Cents(27_500),
            fallback_tax_cents: Cents::ZERO,
            lines: &lines,
            accounts: CreditNotePostingAccounts {
                ar_account_id: Some(ar),
                default_revenue_account_id: Some(rev_default),
                tax_payable_account_id: Some(tax_acct),
            },
        })
        .unwrap();

        assert_eq!(entry.entry_date, d(2026, 1, 15));
        assert_eq!(entry.memo, "Credit note CN-00001 - Acme Corp");
        assert_eq!(entry.contact_id, contact);
        assert_eq!(entry.lines.len(), 4);
        assert_eq!(entry.lines[0].account_id, rev_default);
        assert_eq!(entry.lines[0].side, Side::Debit);
        assert_eq!(entry.lines[0].amount, Cents(10_000));
        assert_eq!(entry.lines[1].account_id, rev_consulting);
        assert_eq!(entry.lines[1].side, Side::Debit);
        assert_eq!(entry.lines[1].amount, Cents(15_000));
        assert_eq!(entry.lines[2].account_id, tax_acct);
        assert_eq!(entry.lines[2].side, Side::Debit);
        assert_eq!(entry.lines[2].amount, Cents(2_500));
        assert_eq!(entry.lines[3].account_id, ar);
        assert_eq!(entry.lines[3].side, Side::Credit);
        assert_eq!(entry.lines[3].amount, Cents(27_500));
    }

    #[test]
    fn posting_entry_clamps_date_to_ledger_start() {
        let ar = Uuid::now_v7();
        let rev = Uuid::now_v7();
        let entry = build_posting_entry(&CreditNotePostingInput {
            credit_note_number: "CN-00002",
            customer_name: "Beta LLC",
            contact_id: Uuid::now_v7(),
            issue_date: d(2026, 1, 15),
            ledger_start_date: d(2026, 6, 1),
            total_cents: Cents(25_000),
            fallback_tax_cents: Cents::ZERO,
            lines: &[CreditNotePostingLine {
                description: "Adjustment".to_owned(),
                amount_cents: Cents(25_000),
                tax_amount_cents: Cents::ZERO,
                tax_collected_account_id: None,
                revenue_account_id: None,
            }],
            accounts: CreditNotePostingAccounts {
                ar_account_id: Some(ar),
                default_revenue_account_id: Some(rev),
                tax_payable_account_id: None,
            },
        })
        .unwrap();

        assert_eq!(entry.entry_date, d(2026, 6, 1));
    }

    #[test]
    fn validate_application_batch_enforces_credit_note_and_invoice_limits() {
        let customer = Uuid::now_v7();
        let inv = Uuid::now_v7();
        let empty = HashSet::new();

        // Paid 6_000 + existing credit 2_000 + new credit 2_000 == 10_000 -> OK
        let ok = validate_application_batch(
            CreditNoteStatus::Posted,
            customer,
            Cents(5_000),
            Cents(1_000),
            &empty,
            &[CreditApplicationTarget {
                invoice_id: inv,
                amount: Cents(2_000),
                invoice_status: InvoiceStatus::Posted,
                invoice_contact_id: customer,
                invoice_total_cents: Cents(10_000),
                invoice_active_payments_cents: Cents(6_000),
                invoice_active_credits_cents: Cents(2_000),
            }],
        );
        assert_eq!(ok, Ok(Cents(2_000)));

        // Paid 6_000 + existing credit 2_000 + new credit 2_001 > 10_000 -> ExceedsInvoiceBalance
        let over_inv = validate_application_batch(
            CreditNoteStatus::Posted,
            customer,
            Cents(5_000),
            Cents::ZERO,
            &empty,
            &[CreditApplicationTarget {
                invoice_id: inv,
                amount: Cents(2_001),
                invoice_status: InvoiceStatus::Posted,
                invoice_contact_id: customer,
                invoice_total_cents: Cents(10_000),
                invoice_active_payments_cents: Cents(6_000),
                invoice_active_credits_cents: Cents(2_000),
            }],
        );
        assert!(matches!(
            over_inv,
            Err(CreditApplicationError::ExceedsInvoiceBalance { .. })
        ));

        // Exceeds credit note total
        let over_cn = validate_application_batch(
            CreditNoteStatus::Posted,
            customer,
            Cents(5_000),
            Cents(3_500),
            &empty,
            &[CreditApplicationTarget {
                invoice_id: inv,
                amount: Cents(2_000),
                invoice_status: InvoiceStatus::Posted,
                invoice_contact_id: customer,
                invoice_total_cents: Cents(10_000),
                invoice_active_payments_cents: Cents::ZERO,
                invoice_active_credits_cents: Cents::ZERO,
            }],
        );
        assert!(matches!(over_cn, Err(CreditApplicationError::ExceedsCreditNote { .. })));

        // Draft credit note refused
        let draft = validate_application_batch(
            CreditNoteStatus::Draft,
            customer,
            Cents(5_000),
            Cents::ZERO,
            &empty,
            &[CreditApplicationTarget {
                invoice_id: inv,
                amount: Cents(1_000),
                invoice_status: InvoiceStatus::Posted,
                invoice_contact_id: customer,
                invoice_total_cents: Cents(10_000),
                invoice_active_payments_cents: Cents::ZERO,
                invoice_active_credits_cents: Cents::ZERO,
            }],
        );
        assert!(matches!(draft, Err(CreditApplicationError::CreditNoteNotPosted { .. })));
    }

    proptest! {
        #[test]
        fn posted_credit_note_entry_always_balances(
            raw_lines in prop::collection::vec((1i64..=100_000i64, 0i64..=1_000_000i64, prop::option::of(0i32..=25_000i32)), 1..=8),
            use_custom_rev in prop::collection::vec(any::<bool>(), 1..=8),
        ) {
            let ar = Uuid::now_v7();
            let rev_default = Uuid::now_v7();
            let rev_custom = Uuid::now_v7();
            let tax_acct = Uuid::now_v7();

            let calc_inputs: Vec<InvoiceLineCalcInput> = raw_lines
                .iter()
                .map(|&(q, p, r)| InvoiceLineCalcInput {
                    quantity: Quantity::from_scaled(q).unwrap(),
                    unit_price: Cents(p),
                    tax_rate_millipercent: r,
                })
                .collect();

            let totals = calculate_credit_note_totals(&calc_inputs, Cents::ZERO, CreditNoteStatus::Posted).unwrap();
            prop_assume!(totals.total.is_positive());

            let posting_lines: Vec<CreditNotePostingLine> = totals
                .lines
                .iter()
                .enumerate()
                .map(|(idx, l)| CreditNotePostingLine {
                    description: format!("Line {idx}"),
                    amount_cents: l.amount,
                    tax_amount_cents: l.tax_amount,
                    tax_collected_account_id: None,
                    revenue_account_id: if use_custom_rev[idx % use_custom_rev.len()] {
                        Some(rev_custom)
                    } else {
                        None
                    },
                })
                .collect();

            let built = build_posting_entry(&CreditNotePostingInput {
                credit_note_number: "CN-00001",
                customer_name: "Prop Customer",
                contact_id: Uuid::now_v7(),
                issue_date: d(2026, 2, 1),
                ledger_start_date: d(2026, 1, 1),
                total_cents: totals.total,
                fallback_tax_cents: Cents::ZERO,
                lines: &posting_lines,
                accounts: CreditNotePostingAccounts {
                    ar_account_id: Some(ar),
                    default_revenue_account_id: Some(rev_default),
                    tax_payable_account_id: Some(tax_acct),
                },
            })
            .unwrap();

            let debits: i64 = built.lines.iter().filter(|l| l.side == Side::Debit).map(|l| l.amount.0).sum();
            let credits: i64 = built.lines.iter().filter(|l| l.side == Side::Credit).map(|l| l.amount.0).sum();
            prop_assert_eq!(debits, credits);
            prop_assert_eq!(credits, totals.total.0);
        }

        #[test]
        fn application_validation_never_allows_exceeding_either_limit(
            cn_total in 1i64..=1_000_000,
            already_cn in 0i64..=1_000_000,
            inv_total in 1i64..=1_000_000,
            inv_paid in 0i64..=1_000_000,
            inv_cred in 0i64..=1_000_000,
            apply_amt in 1i64..=1_000_000,
        ) {
            let customer = Uuid::now_v7();
            let inv = Uuid::now_v7();
            let empty = HashSet::new();
            let res = validate_application_batch(
                CreditNoteStatus::Posted,
                customer,
                Cents(cn_total),
                Cents(already_cn),
                &empty,
                &[CreditApplicationTarget {
                    invoice_id: inv,
                    amount: Cents(apply_amt),
                    invoice_status: InvoiceStatus::Posted,
                    invoice_contact_id: customer,
                    invoice_total_cents: Cents(inv_total),
                    invoice_active_payments_cents: Cents(inv_paid),
                    invoice_active_credits_cents: Cents(inv_cred),
                }],
            );
            let within_cn = already_cn.saturating_add(apply_amt) <= cn_total;
            let within_inv = inv_paid.saturating_add(inv_cred).saturating_add(apply_amt) <= inv_total;
            prop_assert_eq!(res.is_ok(), within_cn && within_inv);
        }
    }
}
