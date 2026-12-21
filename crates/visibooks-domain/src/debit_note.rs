//! Pure vendor debit note rules (issue #90): status, validation, line & note
//! totals calculation, balanced mirrored-AP posting entry construction
//! (including per-item shelf valuation via weighted-average costing and
//! purchase-side tax reversal), bill application validation sharing the single
//! payable-bill rule with vendor payments, and compact `bill.paid` payload
//! formatting.
//!
//! No I/O, no clock, no database.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::str::FromStr;

use chrono::NaiveDate;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use thiserror::Error;
use uuid::Uuid;

use crate::Cents;
use crate::account::ParseEnumError;
use crate::bill;
use crate::inventory::{self, CostingError, ShelfState, StockQuantity};
use crate::invoice::{self, Quantity};
use crate::ledger::Side;
use crate::settings::AccountingBasis;
use crate::tax_rate::{self, TaxAccountDestination, TaxCalculationError};
use crate::vendor_payment::{self, BillApplicationError, BillApplicationTarget};

pub const MAX_DEBIT_NOTE_NUMBER_CHARS: usize = 100;
pub const MAX_REASON_CHARS: usize = 200;
pub const MAX_NOTES_CHARS: usize = 10_000;
pub const MAX_DESCRIPTION_CHARS: usize = 2_000;
pub const DEFAULT_CURRENCY: &str = "USD";
pub const END_REASON_UNAPPLIED: &str = "unapplied";

/// Lifecycle state of a vendor debit note.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DebitNoteStatus {
    #[default]
    Draft,
    Posted,
    Void,
}

impl DebitNoteStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            DebitNoteStatus::Draft => "draft",
            DebitNoteStatus::Posted => "posted",
            DebitNoteStatus::Void => "void",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "draft" => DebitNoteStatus::Draft,
            "posted" => DebitNoteStatus::Posted,
            "void" => DebitNoteStatus::Void,
            _ => return None,
        })
    }

    /// Maps legacy Rails `books_debit_notes.status` integer enum
    /// (`0 = draft`, `1 = posted`, `2 = void`).
    pub fn from_rails_enum(raw: i32) -> Option<Self> {
        Some(match raw {
            0 => DebitNoteStatus::Draft,
            1 => DebitNoteStatus::Posted,
            2 => DebitNoteStatus::Void,
            _ => return None,
        })
    }

    pub const fn is_draft(self) -> bool {
        matches!(self, DebitNoteStatus::Draft)
    }

    pub const fn is_posted(self) -> bool {
        matches!(self, DebitNoteStatus::Posted)
    }
}

impl fmt::Display for DebitNoteStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for DebitNoteStatus {
    type Err = ParseEnumError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| ParseEnumError {
            kind: "debit_note_status",
            value: s.to_owned(),
        })
    }
}

/// Formats a sequential debit note number using the exact same `<prefix><5-digit>`
/// rule as bills (`("DN-", 1)` -> `"DN-00001"`).
pub fn format_debit_note_number(prefix: &str, number: i32) -> Result<String, DebitNotePostingError> {
    bill::format_bill_number(prefix, number).map_err(|_| DebitNotePostingError::InvalidSequence)
}

// ── Field validation ──────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum DebitNoteValidationError {
    #[error("{field} must be at most {max_chars} characters")]
    FieldTooLong { field: &'static str, max_chars: usize },
    #[error("currency must be a 3-letter ISO code (e.g. USD)")]
    InvalidCurrency,
    #[error("unit_price_cents must be zero or positive")]
    NegativeUnitPrice,
    #[error("tax amount must be zero or positive")]
    NegativeTax,
    #[error("position must be zero or positive")]
    NegativePosition,
    #[error("account is required unless the line names an item")]
    MissingAccountOrItem,
}

impl DebitNoteValidationError {
    pub const fn code(&self) -> &'static str {
        match self {
            DebitNoteValidationError::FieldTooLong { .. } => "field_too_long",
            DebitNoteValidationError::InvalidCurrency => "invalid_currency",
            DebitNoteValidationError::NegativeUnitPrice => "negative_unit_price",
            DebitNoteValidationError::NegativeTax => "negative_tax",
            DebitNoteValidationError::NegativePosition => "negative_position",
            DebitNoteValidationError::MissingAccountOrItem => "line_missing_account",
        }
    }
}

pub fn normalize_optional_text(
    raw: Option<&str>,
    field: &'static str,
    max_chars: usize,
) -> Result<Option<String>, DebitNoteValidationError> {
    let Some(trimmed) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    if trimmed.chars().count() > max_chars {
        return Err(DebitNoteValidationError::FieldTooLong { field, max_chars });
    }
    Ok(Some(trimmed.to_owned()))
}

pub fn normalize_currency(raw: Option<&str>) -> Result<String, DebitNoteValidationError> {
    let Some(s) = raw else {
        return Ok(DEFAULT_CURRENCY.to_owned());
    };
    let upper = s.trim().to_ascii_uppercase();
    if upper.len() != 3 || !upper.bytes().all(|b| b.is_ascii_uppercase()) {
        return Err(DebitNoteValidationError::InvalidCurrency);
    }
    Ok(upper)
}

pub fn validate_unit_price(unit_price: Cents) -> Result<Cents, DebitNoteValidationError> {
    if unit_price.is_negative() {
        return Err(DebitNoteValidationError::NegativeUnitPrice);
    }
    Ok(unit_price)
}

pub fn validate_non_negative_tax(tax: Cents) -> Result<Cents, DebitNoteValidationError> {
    if tax.is_negative() {
        return Err(DebitNoteValidationError::NegativeTax);
    }
    Ok(tax)
}

pub fn validate_position(position: i32) -> Result<i32, DebitNoteValidationError> {
    if position < 0 {
        return Err(DebitNoteValidationError::NegativePosition);
    }
    Ok(position)
}

pub fn validate_line_account_or_item(
    account_id: Option<Uuid>,
    item_id: Option<Uuid>,
) -> Result<(), DebitNoteValidationError> {
    if account_id.is_none() && item_id.is_none() {
        return Err(DebitNoteValidationError::MissingAccountOrItem);
    }
    Ok(())
}

// ── Totals calculation ────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum DebitNoteCalculationError {
    #[error("unit_price_cents must be zero or positive")]
    NegativeUnitPrice,
    #[error("tax amount must be zero or positive")]
    NegativeTax,
    #[error("amount_applied_cents must be zero or positive")]
    NegativeAmountApplied,
    #[error("amount_applied_cents ({applied}) exceeds debit note total ({total})")]
    AppliedExceedsTotal { applied: Cents, total: Cents },
    #[error("tax calculation failed: {0}")]
    Tax(#[from] TaxCalculationError),
    #[error("debit note calculation overflowed Cents range")]
    Overflow,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DebitNoteLineCalcInput {
    pub quantity: Quantity,
    pub unit_price: Cents,
    pub tax_rate_millipercent: Option<i32>,
    pub existing_tax_amount: Cents,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ComputedDebitNoteLine {
    pub amount: Cents,
    pub tax_amount: Cents,
    pub tax_rate_millipercent_snapshot: Option<i32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComputedDebitNoteTotals {
    pub lines: Vec<ComputedDebitNoteLine>,
    pub subtotal: Cents,
    pub tax: Cents,
    pub total: Cents,
    pub amount_applied: Cents,
    pub balance_remaining: Cents,
}

pub fn calculate_line_amount(quantity: Quantity, unit_price: Cents) -> Result<Cents, DebitNoteCalculationError> {
    if unit_price.is_negative() {
        return Err(DebitNoteCalculationError::NegativeUnitPrice);
    }
    invoice::calculate_line_amount(quantity, unit_price).map_err(|_| DebitNoteCalculationError::Overflow)
}

/// Pure debit note totals calculator matching `Books::DebitNotes::RecalculateTotals`:
/// - `line.amount = round_half_up(quantity * unit_price)`
/// - Rated line tax = `tax_rate::calculate_tax(amount, rate)` with rate snapshotted
/// - Unrated line keeps its existing `tax_amount` (`>= 0`)
/// - `subtotal = sum(line.amount)`
/// - `tax = sum(line.tax_amount)` when that sum is positive, else `header_tax`
/// - `total = subtotal + tax`
/// - `balance_remaining = 0` when `Void`, else `total - amount_applied`
pub fn calculate_debit_note_totals(
    lines: &[DebitNoteLineCalcInput],
    header_tax: Cents,
    amount_applied: Cents,
    status: DebitNoteStatus,
) -> Result<ComputedDebitNoteTotals, DebitNoteCalculationError> {
    if header_tax.is_negative() {
        return Err(DebitNoteCalculationError::NegativeTax);
    }
    if amount_applied.is_negative() {
        return Err(DebitNoteCalculationError::NegativeAmountApplied);
    }

    let mut computed_lines = Vec::with_capacity(lines.len());
    let mut subtotal = Cents::ZERO;
    let mut line_tax_sum = Cents::ZERO;

    for line in lines {
        let amount = calculate_line_amount(line.quantity, line.unit_price)?;
        let (tax_amount, snapshot) = match line.tax_rate_millipercent {
            Some(rate) => (tax_rate::calculate_tax(amount, rate)?, Some(rate)),
            None => {
                if line.existing_tax_amount.is_negative() {
                    return Err(DebitNoteCalculationError::NegativeTax);
                }
                (line.existing_tax_amount, None)
            }
        };
        subtotal = subtotal
            .checked_add(amount)
            .ok_or(DebitNoteCalculationError::Overflow)?;
        line_tax_sum = line_tax_sum
            .checked_add(tax_amount)
            .ok_or(DebitNoteCalculationError::Overflow)?;
        computed_lines.push(ComputedDebitNoteLine {
            amount,
            tax_amount,
            tax_rate_millipercent_snapshot: snapshot,
        });
    }

    let tax = if line_tax_sum.is_positive() {
        line_tax_sum
    } else {
        header_tax
    };
    let total = subtotal.checked_add(tax).ok_or(DebitNoteCalculationError::Overflow)?;
    if amount_applied > total {
        return Err(DebitNoteCalculationError::AppliedExceedsTotal {
            applied: amount_applied,
            total,
        });
    }
    let balance_remaining = match status {
        DebitNoteStatus::Void => Cents::ZERO,
        DebitNoteStatus::Draft | DebitNoteStatus::Posted => total
            .checked_sub(amount_applied)
            .ok_or(DebitNoteCalculationError::Overflow)?,
    };

    Ok(ComputedDebitNoteTotals {
        lines: computed_lines,
        subtotal,
        tax,
        total,
        amount_applied,
        balance_remaining,
    })
}

/// Recomputed applied and remaining balances for a debit note.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecomputedDebitNoteBalances {
    pub amount_applied_cents: Cents,
    pub balance_remaining_cents: Cents,
}

pub fn recompute_debit_note_balances(
    total_cents: Cents,
    status: DebitNoteStatus,
    active_applied_cents: Cents,
) -> Result<RecomputedDebitNoteBalances, DebitNoteCalculationError> {
    if active_applied_cents.is_negative() {
        return Err(DebitNoteCalculationError::NegativeAmountApplied);
    }
    if active_applied_cents > total_cents {
        return Err(DebitNoteCalculationError::AppliedExceedsTotal {
            applied: active_applied_cents,
            total: total_cents,
        });
    }
    let balance_remaining_cents = match status {
        DebitNoteStatus::Void => Cents::ZERO,
        DebitNoteStatus::Draft | DebitNoteStatus::Posted => total_cents
            .checked_sub(active_applied_cents)
            .ok_or(DebitNoteCalculationError::Overflow)?,
    };
    Ok(RecomputedDebitNoteBalances {
        amount_applied_cents: active_applied_cents,
        balance_remaining_cents,
    })
}

// ── Posting entry builder ─────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum DebitNotePostingError {
    #[error("debit note must have at least one line to post")]
    EmptyDebitNote,
    #[error("debit note issue date {issue_date} precedes the ledger start date {ledger_start_date}")]
    BeforeLedgerStart {
        issue_date: NaiveDate,
        ledger_start_date: NaiveDate,
    },
    #[error("inventory items need accrual-basis books; this company reports on cash")]
    InventoryRequiresAccrual,
    #[error("line \"{description}\" must have an account or inventory item assigned")]
    LineMissingAccount { description: String },
    #[error("line \"{description}\" cannot have a negative amount")]
    LineNegativeAmount { description: String },
    #[error("inventory item {item_id} shelf context missing")]
    MissingItemShelf { item_id: Uuid },
    #[error("accounts payable account is not configured in company settings")]
    MissingApAccount,
    #[error("tax expense account is not configured; create an active expense account with sub_type 'tax'")]
    MissingTaxExpenseAccount,
    #[error("debit note produces no non-zero journal lines to post")]
    ZeroEntry,
    #[error("debit note posting entry does not balance (debits={debits}, credits={credits})")]
    UnbalancedEntry { debits: Cents, credits: Cents },
    #[error("debit note sequence prefix or next number is invalid")]
    InvalidSequence,
    #[error("debit note posting calculation overflowed Cents range")]
    Overflow,
    #[error("inventory costing failed: {0}")]
    Costing(#[from] CostingError),
}

impl DebitNotePostingError {
    pub const fn code(&self) -> &'static str {
        match self {
            DebitNotePostingError::EmptyDebitNote => "debit_note_has_no_lines",
            DebitNotePostingError::BeforeLedgerStart { .. } => "period_closed",
            DebitNotePostingError::InventoryRequiresAccrual => "inventory_requires_accrual",
            DebitNotePostingError::LineMissingAccount { .. } => "line_missing_account",
            DebitNotePostingError::LineNegativeAmount { .. } => "line_negative_amount",
            DebitNotePostingError::MissingItemShelf { .. } => "inventory_item_not_found",
            DebitNotePostingError::MissingApAccount => "ap_account_not_configured",
            DebitNotePostingError::MissingTaxExpenseAccount => "tax_expense_account_missing",
            DebitNotePostingError::ZeroEntry => "debit_note_entry_empty",
            DebitNotePostingError::UnbalancedEntry { .. } => "unbalanced_debit_note_entry",
            DebitNotePostingError::InvalidSequence => "invalid_debit_note_sequence",
            DebitNotePostingError::Overflow => "amount_overflow",
            DebitNotePostingError::Costing(_) => "valuation_overflow",
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DebitNotePostingAccounts {
    pub ap_account_id: Option<Uuid>,
    pub tax_expense_account_id: Option<Uuid>,
}

/// Shelf snapshot and resolved stock/COGS accounts for one returned inventory
/// item as of the debit note's `issue_date`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DebitNoteItemShelf {
    pub item_id: Uuid,
    pub item_name: String,
    pub stock_account_id: Uuid,
    pub cogs_account_id: Uuid,
    pub shelf: ShelfState,
}

/// One resolved debit note line passed into [`build_posting_entry`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DebitNotePostingLine {
    pub debit_note_line_id: Uuid,
    pub description: Option<String>,
    pub quantity: Quantity,
    pub amount_cents: Cents,
    pub tax_amount_cents: Cents,
    pub rated_tax_destination: Option<TaxAccountDestination>,
    pub account_id: Option<Uuid>,
    pub item_id: Option<Uuid>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DebitNotePostingInput<'a> {
    pub debit_note_number: &'a str,
    pub vendor_name: &'a str,
    pub contact_id: Uuid,
    pub issue_date: NaiveDate,
    pub ledger_start_date: NaiveDate,
    pub accounting_basis: AccountingBasis,
    pub tax_cents: Cents,
    pub total_cents: Cents,
    pub lines: &'a [DebitNotePostingLine],
    pub items: &'a HashMap<Uuid, DebitNoteItemShelf>,
    pub accounts: DebitNotePostingAccounts,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuiltDebitNoteJournalLine {
    pub account_id: Uuid,
    pub side: Side,
    pub amount: Cents,
    pub memo: String,
}

/// One outbound inventory movement derived from returning stock to a vendor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuiltDebitNoteInventoryReturn {
    pub debit_note_line_id: Uuid,
    pub item_id: Uuid,
    pub occurred_on: NaiveDate,
    /// Strictly negative quantity leaving the shelf (`-from_shelf`).
    pub quantity: StockQuantity,
    /// Negative value relieved from the shelf (`-shelf_value`).
    pub value_cents: Cents,
    pub unit_cost_snapshot: Option<Cents>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuiltDebitNotePosting {
    pub entry_date: NaiveDate,
    pub memo: String,
    pub contact_id: Uuid,
    pub journal_lines: Vec<BuiltDebitNoteJournalLine>,
    pub inventory_returns: Vec<BuiltDebitNoteInventoryReturn>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LineTaxRoute {
    None,
    Capitalized(Cents),
    Account(Uuid, Cents),
}

/// Single pure domain function building the balanced journal entry and outbound
/// inventory movements for posting a vendor debit note.
///
/// Mirrors `Books::DebitNotes::Post`:
/// - `Dr AP` for `total_cents`.
/// - Non-item lines: `Cr line.account_id` for `line.amount_cents`.
/// - Returned items grouped PER ITEM (never per line, so two lines for the same
///   item share one shelf):
///   - `from_shelf = min(returned_qty, max(0, held.quantity))`
///   - `shelf_value = cost_outbound(held, from_shelf)` (identical to `inventory_item.issue`,
///     never exceeding on-hand, never guessing from default cost)
///   - `Cr stock_account_id` for `shelf_value` (when `> 0`)
///   - `difference = credited_with_capitalized_tax - shelf_value` to `cogs_account_id`
///     (credit when `> 0`, debit when `< 0`, omitted when `0`)
///   - Outbound inventory movement written when `from_shelf > 0` (`-from_shelf`, `-shelf_value`)
/// - Tax credits grouped by account:
///   - Reclaimable purchase tax -> reclaimable asset account
///   - Non-recoverable purchase tax on an item line -> capitalized with the goods
///   - Non-recoverable purchase tax on a non-item line -> Tax Expense
///   - Unexplained tax remainder (`tax_cents - rated_tax_sum`) -> Tax Expense
pub fn build_posting_entry(input: &DebitNotePostingInput<'_>) -> Result<BuiltDebitNotePosting, DebitNotePostingError> {
    if input.lines.is_empty() {
        return Err(DebitNotePostingError::EmptyDebitNote);
    }
    if input.issue_date < input.ledger_start_date {
        return Err(DebitNotePostingError::BeforeLedgerStart {
            issue_date: input.issue_date,
            ledger_start_date: input.ledger_start_date,
        });
    }

    for line in input.lines {
        let label = line
            .description
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("Untitled");
        if line.item_id.is_some() && input.accounting_basis == AccountingBasis::Cash {
            return Err(DebitNotePostingError::InventoryRequiresAccrual);
        }
        if line.item_id.is_none() && line.account_id.is_none() {
            return Err(DebitNotePostingError::LineMissingAccount {
                description: label.to_owned(),
            });
        }
        if line.amount_cents.is_negative() {
            return Err(DebitNotePostingError::LineNegativeAmount {
                description: label.to_owned(),
            });
        }
    }

    if !input.total_cents.is_positive() {
        return Err(DebitNotePostingError::ZeroEntry);
    }

    let ap_account_id = input
        .accounts
        .ap_account_id
        .ok_or(DebitNotePostingError::MissingApAccount)?;

    // 1. Compute per-line tax destinations ONCE so item returns and tax lines agree.
    let mut line_tax_routes: Vec<LineTaxRoute> = Vec::with_capacity(input.lines.len());
    let mut tax_buckets: Vec<(Uuid, Cents)> = Vec::new();
    let mut rated_tax_sum = Cents::ZERO;

    for line in input.lines {
        let Some(dest) = line.rated_tax_destination else {
            line_tax_routes.push(LineTaxRoute::None);
            continue;
        };
        if !line.tax_amount_cents.is_positive() {
            line_tax_routes.push(LineTaxRoute::None);
            continue;
        }

        rated_tax_sum = rated_tax_sum
            .checked_add(line.tax_amount_cents)
            .ok_or(DebitNotePostingError::Overflow)?;

        match dest {
            TaxAccountDestination::Account(reclaim_acct_id) => {
                add_tax_bucket(&mut tax_buckets, reclaim_acct_id, line.tax_amount_cents)?;
                line_tax_routes.push(LineTaxRoute::Account(reclaim_acct_id, line.tax_amount_cents));
            }
            TaxAccountDestination::NonRecoverablePurchaseTax => {
                if line.item_id.is_some() {
                    line_tax_routes.push(LineTaxRoute::Capitalized(line.tax_amount_cents));
                } else {
                    let tax_exp_id = input
                        .accounts
                        .tax_expense_account_id
                        .ok_or(DebitNotePostingError::MissingTaxExpenseAccount)?;
                    add_tax_bucket(&mut tax_buckets, tax_exp_id, line.tax_amount_cents)?;
                    line_tax_routes.push(LineTaxRoute::Account(tax_exp_id, line.tax_amount_cents));
                }
            }
            TaxAccountDestination::DefaultTaxPayable => {
                let tax_exp_id = input
                    .accounts
                    .tax_expense_account_id
                    .ok_or(DebitNotePostingError::MissingTaxExpenseAccount)?;
                add_tax_bucket(&mut tax_buckets, tax_exp_id, line.tax_amount_cents)?;
                line_tax_routes.push(LineTaxRoute::Account(tax_exp_id, line.tax_amount_cents));
            }
        }
    }

    let unexplained = input
        .tax_cents
        .checked_sub(rated_tax_sum)
        .ok_or(DebitNotePostingError::Overflow)?;
    if unexplained.is_positive() {
        let tax_exp_id = input
            .accounts
            .tax_expense_account_id
            .ok_or(DebitNotePostingError::MissingTaxExpenseAccount)?;
        add_tax_bucket(&mut tax_buckets, tax_exp_id, unexplained)?;
    }

    let number = input.debit_note_number.trim();
    let vendor = input.vendor_name.trim();
    let memo = format!("Debit Note {number} \u{2014} {vendor}");

    let mut journal_lines: Vec<BuiltDebitNoteJournalLine> = Vec::with_capacity(input.lines.len() + 3);

    // 2. Dr AP for total.
    journal_lines.push(BuiltDebitNoteJournalLine {
        account_id: ap_account_id,
        side: Side::Debit,
        amount: input.total_cents,
        memo: format!("Debit Note {number}"),
    });

    // 3. Cr each non-item line to its account, and gather item lines per item in first-seen order.
    struct ItemGroup<'a> {
        item_id: Uuid,
        first_line_id: Uuid,
        first_description: Option<&'a str>,
        returned_qty: StockQuantity,
        credited_cents: Cents,
    }
    let mut item_groups: Vec<ItemGroup<'_>> = Vec::new();

    for (line, tax_route) in input.lines.iter().zip(line_tax_routes.iter()) {
        if let Some(item_id) = line.item_id {
            let line_qty = StockQuantity::from_scaled(line.quantity.scaled());
            let cap_tax = match *tax_route {
                LineTaxRoute::Capitalized(t) => t,
                _ => Cents::ZERO,
            };
            let line_credited = line
                .amount_cents
                .checked_add(cap_tax)
                .ok_or(DebitNotePostingError::Overflow)?;

            if let Some(group) = item_groups.iter_mut().find(|g| g.item_id == item_id) {
                group.returned_qty = group
                    .returned_qty
                    .checked_add(line_qty)
                    .ok_or(DebitNotePostingError::Overflow)?;
                group.credited_cents = group
                    .credited_cents
                    .checked_add(line_credited)
                    .ok_or(DebitNotePostingError::Overflow)?;
            } else {
                item_groups.push(ItemGroup {
                    item_id,
                    first_line_id: line.debit_note_line_id,
                    first_description: line.description.as_deref(),
                    returned_qty: line_qty,
                    credited_cents: line_credited,
                });
            }
            continue;
        }

        if line.amount_cents.is_positive() {
            let account_id = line.account_id.expect("validated above");
            let line_memo = line
                .description
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("Debit note line")
                .to_owned();
            journal_lines.push(BuiltDebitNoteJournalLine {
                account_id,
                side: Side::Credit,
                amount: line.amount_cents,
                memo: line_memo,
            });
        }
    }

    // 4. Value each returned item per item against its shelf as of issue_date.
    let mut inventory_returns: Vec<BuiltDebitNoteInventoryReturn> = Vec::new();
    for group in item_groups {
        let shelf_info = input
            .items
            .get(&group.item_id)
            .ok_or(DebitNotePostingError::MissingItemShelf { item_id: group.item_id })?;

        let from_shelf = if shelf_info.shelf.quantity.is_positive() {
            if group.returned_qty <= shelf_info.shelf.quantity {
                group.returned_qty
            } else {
                shelf_info.shelf.quantity
            }
        } else {
            StockQuantity::ZERO
        };

        let (shelf_value, unit_cost_snapshot) = if from_shelf.is_positive() {
            // Same single costing rule every outbound path uses. Because
            // `0 < from_shelf <= shelf.quantity`, `cost_outbound` never guesses
            // from default or last-known cost.
            let cost = inventory::cost_outbound(&shelf_info.item_name, shelf_info.shelf, from_shelf, None, None)?;
            (cost.value, Some(cost.unit_cost))
        } else {
            (Cents::ZERO, None)
        };

        if shelf_value.is_positive() {
            let stock_memo = group
                .first_description
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(&shelf_info.item_name)
                .to_owned();
            journal_lines.push(BuiltDebitNoteJournalLine {
                account_id: shelf_info.stock_account_id,
                side: Side::Credit,
                amount: shelf_value,
                memo: stock_memo,
            });
        }

        let difference = group
            .credited_cents
            .checked_sub(shelf_value)
            .ok_or(DebitNotePostingError::Overflow)?;
        if !difference.is_zero() {
            let (side, amount) = if difference.is_positive() {
                (Side::Credit, difference)
            } else {
                let neg = difference
                    .0
                    .checked_neg()
                    .map(Cents)
                    .ok_or(DebitNotePostingError::Overflow)?;
                (Side::Debit, neg)
            };
            journal_lines.push(BuiltDebitNoteJournalLine {
                account_id: shelf_info.cogs_account_id,
                side,
                amount,
                memo: format!("Return of {}", shelf_info.item_name),
            });
        }

        if from_shelf.is_positive() {
            let neg_qty = from_shelf.checked_neg().ok_or(DebitNotePostingError::Overflow)?;
            let neg_val = shelf_value
                .0
                .checked_neg()
                .map(Cents)
                .ok_or(DebitNotePostingError::Overflow)?;
            inventory_returns.push(BuiltDebitNoteInventoryReturn {
                debit_note_line_id: group.first_line_id,
                item_id: group.item_id,
                occurred_on: input.issue_date,
                quantity: neg_qty,
                value_cents: neg_val,
                unit_cost_snapshot,
            });
        }
    }

    // 5. Tax credits (non-capitalized rated tax + unexplained remainder).
    for (account_id, amount) in tax_buckets {
        if !amount.is_positive() {
            continue;
        }
        journal_lines.push(BuiltDebitNoteJournalLine {
            account_id,
            side: Side::Credit,
            amount,
            memo: format!("Tax on Debit Note {number}"),
        });
    }

    if journal_lines.len() < 2 {
        return Err(DebitNotePostingError::ZeroEntry);
    }

    let mut debits = Cents::ZERO;
    let mut credits = Cents::ZERO;
    for l in &journal_lines {
        match l.side {
            Side::Debit => debits = debits.checked_add(l.amount).ok_or(DebitNotePostingError::Overflow)?,
            Side::Credit => credits = credits.checked_add(l.amount).ok_or(DebitNotePostingError::Overflow)?,
        }
    }
    if debits != credits {
        return Err(DebitNotePostingError::UnbalancedEntry { debits, credits });
    }

    Ok(BuiltDebitNotePosting {
        entry_date: input.issue_date,
        memo,
        contact_id: input.contact_id,
        journal_lines,
        inventory_returns,
    })
}

fn add_tax_bucket(
    buckets: &mut Vec<(Uuid, Cents)>,
    account_id: Uuid,
    amount: Cents,
) -> Result<(), DebitNotePostingError> {
    if let Some((_, existing)) = buckets.iter_mut().find(|(id, _)| *id == account_id) {
        *existing = existing.checked_add(amount).ok_or(DebitNotePostingError::Overflow)?;
    } else {
        buckets.push((account_id, amount));
    }
    Ok(())
}

// ── Debit note application validation (shares ONE payable-bill rule) ──────────

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum DebitApplicationError {
    #[error("debit note is not posted (status: {status})")]
    DebitNoteNotPosted { status: DebitNoteStatus },
    #[error("at least one bill application is required")]
    NoApplications,
    #[error("duplicate bill {bill_id} in application list")]
    DuplicateBill { bill_id: Uuid },
    #[error("debit note already has an active application to bill {bill_id}")]
    AlreadyAppliedToBill { bill_id: Uuid },
    #[error("applications total {requested_total} exceeds unapplied debit note amount {debit_note_total}")]
    ExceedsDebitNoteAmount {
        requested_total: Cents,
        debit_note_total: Cents,
    },
    #[error(transparent)]
    Bill(#[from] BillApplicationError),
    #[error("monetary calculation overflow")]
    Overflow,
}

impl DebitApplicationError {
    pub const fn code(&self) -> &'static str {
        match self {
            DebitApplicationError::DebitNoteNotPosted { .. } => "debit_note_not_posted",
            DebitApplicationError::NoApplications => "no_applications",
            DebitApplicationError::DuplicateBill { .. } => "duplicate_bill",
            DebitApplicationError::AlreadyAppliedToBill { .. } => "application_already_exists",
            DebitApplicationError::ExceedsDebitNoteAmount { .. } => "exceeds_debit_note",
            DebitApplicationError::Bill(e) => e.code(),
            DebitApplicationError::Overflow => "amount_overflow",
        }
    }
}

/// Validates a batch of debit-note applications to vendor bills using the
/// single [`vendor_payment::ensure_bill_payable_for_application`] rule shared
/// with vendor payments.
pub fn validate_debit_application_batch(
    debit_note_status: DebitNoteStatus,
    debit_note_contact_id: Uuid,
    debit_note_total: Cents,
    already_applied_on_note: Cents,
    existing_active_bill_ids: &HashSet<Uuid>,
    targets: &[BillApplicationTarget],
) -> Result<Cents, DebitApplicationError> {
    if !debit_note_status.is_posted() {
        return Err(DebitApplicationError::DebitNoteNotPosted {
            status: debit_note_status,
        });
    }
    if targets.is_empty() {
        return Err(DebitApplicationError::NoApplications);
    }

    let mut seen_bills = HashSet::with_capacity(targets.len());
    let mut batch_total = Cents::ZERO;

    for t in targets {
        if !seen_bills.insert(t.bill_id) {
            return Err(DebitApplicationError::DuplicateBill { bill_id: t.bill_id });
        }
        if existing_active_bill_ids.contains(&t.bill_id) {
            return Err(DebitApplicationError::AlreadyAppliedToBill { bill_id: t.bill_id });
        }
        vendor_payment::ensure_bill_payable_for_application(t, debit_note_contact_id)?;
        batch_total = batch_total
            .checked_add(t.amount)
            .ok_or(DebitApplicationError::Overflow)?;
    }

    let new_applied_total = already_applied_on_note
        .checked_add(batch_total)
        .ok_or(DebitApplicationError::Overflow)?;
    if new_applied_total > debit_note_total {
        return Err(DebitApplicationError::ExceedsDebitNoteAmount {
            requested_total: new_applied_total,
            debit_note_total,
        });
    }

    Ok(batch_total)
}

/// Builds the compacted `books.bill.paid` payload for a bill settled in full by
/// a debit note (`paid_via: "debit_note"`), omitting null optional fields.
#[allow(clippy::too_many_arguments)]
pub fn build_bill_paid_via_debit_note_payload(
    bill_id: Uuid,
    bill_number: Option<&str>,
    vendor_invoice_number: Option<&str>,
    external_id: Option<&str>,
    external_source: Option<&str>,
    total_cents: Cents,
    contact_id: Uuid,
    debit_note_id: Uuid,
    paid_on: NaiveDate,
) -> Value {
    let mut map = Map::new();
    map.insert("bill_id".to_owned(), json!(bill_id));
    if let Some(bn) = bill_number {
        map.insert("bill_number".to_owned(), json!(bn));
    }
    if let Some(vin) = vendor_invoice_number {
        map.insert("vendor_invoice_number".to_owned(), json!(vin));
    }
    if let Some(eid) = external_id {
        map.insert("external_id".to_owned(), json!(eid));
    }
    if let Some(esrc) = external_source {
        map.insert("external_source".to_owned(), json!(esrc));
    }
    map.insert("total_cents".to_owned(), json!(total_cents));
    map.insert("contact_id".to_owned(), json!(contact_id));
    map.insert("paid_on".to_owned(), json!(paid_on.to_string()));
    map.insert("paid_via".to_owned(), json!("debit_note"));
    map.insert("debit_note_id".to_owned(), json!(debit_note_id));
    Value::Object(map)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bill::BillStatus;
    use proptest::prelude::*;

    fn id(n: u128) -> Uuid {
        Uuid::from_u128(n)
    }

    fn d(y: i32, m: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, day).unwrap()
    }

    fn qty(s: &str) -> Quantity {
        s.parse().unwrap()
    }

    fn sqty(s: &str) -> StockQuantity {
        s.parse().unwrap()
    }

    #[test]
    fn status_round_trips_and_maps_rails_enum() {
        for (raw, s, st) in [
            (0, "draft", DebitNoteStatus::Draft),
            (1, "posted", DebitNoteStatus::Posted),
            (2, "void", DebitNoteStatus::Void),
        ] {
            assert_eq!(DebitNoteStatus::from_rails_enum(raw), Some(st));
            assert_eq!(DebitNoteStatus::parse(s), Some(st));
            assert_eq!(st.to_string(), s);
        }
        assert_eq!(DebitNoteStatus::from_rails_enum(3), None);
    }

    #[test]
    fn format_number_matches_bill_padding() {
        assert_eq!(format_debit_note_number("DN-", 1).unwrap(), "DN-00001");
        assert_eq!(format_debit_note_number("DN-", 42).unwrap(), "DN-00042");
        assert_eq!(format_debit_note_number("DN-", 123_456).unwrap(), "DN-123456");
        assert!(format_debit_note_number("", 1).is_err());
        assert!(format_debit_note_number("DN-", 0).is_err());
    }

    #[test]
    fn totals_calculate_half_up_and_header_tax_fallback() {
        let lines = vec![DebitNoteLineCalcInput {
            quantity: qty("2.5"),
            unit_price: Cents(10_001),
            tax_rate_millipercent: Some(20_000),
            existing_tax_amount: Cents::ZERO,
        }];
        let comp = calculate_debit_note_totals(&lines, Cents(999), Cents::ZERO, DebitNoteStatus::Draft).unwrap();
        // 2.5 * 10001 = 25002.5 -> half up = 25003
        assert_eq!(comp.lines[0].amount, Cents(25_003));
        // 20% of 25003 = 5000.6 -> 5001
        assert_eq!(comp.lines[0].tax_amount, Cents(5_001));
        assert_eq!(comp.subtotal, Cents(25_003));
        assert_eq!(comp.tax, Cents(5_001));
        assert_eq!(comp.total, Cents(30_004));
        assert_eq!(comp.balance_remaining, Cents(30_004));

        // When line tax sum is 0, header_tax stands.
        let unrated = vec![DebitNoteLineCalcInput {
            quantity: qty("1"),
            unit_price: Cents(10_000),
            tax_rate_millipercent: None,
            existing_tax_amount: Cents::ZERO,
        }];
        let comp2 = calculate_debit_note_totals(&unrated, Cents(825), Cents::ZERO, DebitNoteStatus::Draft).unwrap();
        assert_eq!(comp2.tax, Cents(825));
        assert_eq!(comp2.total, Cents(10_825));
    }

    #[test]
    fn post_non_item_reclaimable_and_non_recoverable_tax() {
        let ap = id(1);
        let exp = id(2);
        let input_tax = id(3);
        let tax_exp = id(4);
        let vendor = id(5);
        let items = HashMap::new();

        // Reclaimable tax credits Input Tax Receivable.
        let built = build_posting_entry(&DebitNotePostingInput {
            debit_note_number: "DN-00001",
            vendor_name: "Acme",
            contact_id: vendor,
            issue_date: d(2026, 3, 10),
            ledger_start_date: d(2026, 1, 1),
            accounting_basis: AccountingBasis::Accrual,
            tax_cents: Cents(20_000),
            total_cents: Cents(120_000),
            lines: &[DebitNotePostingLine {
                debit_note_line_id: id(10),
                description: Some("Returned licence".into()),
                quantity: qty("1"),
                amount_cents: Cents(100_000),
                tax_amount_cents: Cents(20_000),
                rated_tax_destination: Some(TaxAccountDestination::Account(input_tax)),
                account_id: Some(exp),
                item_id: None,
            }],
            items: &items,
            accounts: DebitNotePostingAccounts {
                ap_account_id: Some(ap),
                tax_expense_account_id: Some(tax_exp),
            },
        })
        .unwrap();

        assert_eq!(built.journal_lines.len(), 3);
        assert_eq!(built.journal_lines[0].account_id, ap);
        assert_eq!(built.journal_lines[0].side, Side::Debit);
        assert_eq!(built.journal_lines[0].amount, Cents(120_000));
        assert_eq!(built.journal_lines[1].account_id, exp);
        assert_eq!(built.journal_lines[1].side, Side::Credit);
        assert_eq!(built.journal_lines[1].amount, Cents(100_000));
        assert_eq!(built.journal_lines[2].account_id, input_tax);
        assert_eq!(built.journal_lines[2].side, Side::Credit);
        assert_eq!(built.journal_lines[2].amount, Cents(20_000));
    }

    #[test]
    fn post_item_return_groups_per_item_and_splits_shelf_vs_cogs() {
        let ap = id(1);
        let inv = id(2);
        let cogs = id(3);
        let item_id = id(4);
        let vendor = id(5);
        let mut items = HashMap::new();
        items.insert(
            item_id,
            DebitNoteItemShelf {
                item_id,
                item_name: "3-ton condenser".into(),
                stock_account_id: inv,
                cogs_account_id: cogs,
                shelf: ShelfState {
                    quantity: sqty("10"),
                    value: Cents(1_200_000),
                },
            },
        );

        // Two lines of 6 each against a shelf of 10: 10 come off the shelf, 2 go to COGS.
        let built = build_posting_entry(&DebitNotePostingInput {
            debit_note_number: "DN-00001",
            vendor_name: "HVAC Supply",
            contact_id: vendor,
            issue_date: d(2026, 4, 8),
            ledger_start_date: d(2026, 1, 1),
            accounting_basis: AccountingBasis::Accrual,
            tax_cents: Cents::ZERO,
            total_cents: Cents(1_440_000),
            lines: &[
                DebitNotePostingLine {
                    debit_note_line_id: id(11),
                    description: None,
                    quantity: qty("6"),
                    amount_cents: Cents(720_000),
                    tax_amount_cents: Cents::ZERO,
                    rated_tax_destination: None,
                    account_id: None,
                    item_id: Some(item_id),
                },
                DebitNotePostingLine {
                    debit_note_line_id: id(12),
                    description: None,
                    quantity: qty("6"),
                    amount_cents: Cents(720_000),
                    tax_amount_cents: Cents::ZERO,
                    rated_tax_destination: None,
                    account_id: None,
                    item_id: Some(item_id),
                },
            ],
            items: &items,
            accounts: DebitNotePostingAccounts {
                ap_account_id: Some(ap),
                tax_expense_account_id: None,
            },
        })
        .unwrap();

        assert_eq!(built.inventory_returns.len(), 1);
        assert_eq!(built.inventory_returns[0].debit_note_line_id, id(11));
        assert_eq!(built.inventory_returns[0].quantity, sqty("-10"));
        assert_eq!(built.inventory_returns[0].value_cents, Cents(-1_200_000));

        assert_eq!(built.journal_lines.len(), 3);
        assert_eq!(built.journal_lines[0].account_id, ap);
        assert_eq!(built.journal_lines[0].amount, Cents(1_440_000));
        assert_eq!(built.journal_lines[1].account_id, inv);
        assert_eq!(built.journal_lines[1].side, Side::Credit);
        assert_eq!(built.journal_lines[1].amount, Cents(1_200_000));
        assert_eq!(built.journal_lines[2].account_id, cogs);
        assert_eq!(built.journal_lines[2].side, Side::Credit);
        assert_eq!(built.journal_lines[2].amount, Cents(240_000));
    }

    #[test]
    fn post_item_return_capitalizes_non_recoverable_tax_into_goods() {
        let ap = id(1);
        let inv = id(2);
        let cogs = id(3);
        let item_id = id(4);
        let vendor = id(5);
        let mut items = HashMap::new();
        items.insert(
            item_id,
            DebitNoteItemShelf {
                item_id,
                item_name: "Condenser".into(),
                stock_account_id: inv,
                cogs_account_id: cogs,
                shelf: ShelfState {
                    quantity: sqty("10"),
                    value: Cents(1_320_000),
                },
            },
        );

        // No Tax Expense account needed when item tax is capitalized.
        let built = build_posting_entry(&DebitNotePostingInput {
            debit_note_number: "DN-00001",
            vendor_name: "HVAC Supply",
            contact_id: vendor,
            issue_date: d(2026, 4, 8),
            ledger_start_date: d(2026, 1, 1),
            accounting_basis: AccountingBasis::Accrual,
            tax_cents: Cents(12_000),
            total_cents: Cents(132_000),
            lines: &[DebitNotePostingLine {
                debit_note_line_id: id(11),
                description: None,
                quantity: qty("1"),
                amount_cents: Cents(120_000),
                tax_amount_cents: Cents(12_000),
                rated_tax_destination: Some(TaxAccountDestination::NonRecoverablePurchaseTax),
                account_id: None,
                item_id: Some(item_id),
            }],
            items: &items,
            accounts: DebitNotePostingAccounts {
                ap_account_id: Some(ap),
                tax_expense_account_id: None,
            },
        })
        .unwrap();

        assert_eq!(built.journal_lines.len(), 2);
        assert_eq!(built.journal_lines[0].account_id, ap);
        assert_eq!(built.journal_lines[0].amount, Cents(132_000));
        assert_eq!(built.journal_lines[1].account_id, inv);
        assert_eq!(built.journal_lines[1].side, Side::Credit);
        assert_eq!(built.journal_lines[1].amount, Cents(132_000));
        assert_eq!(built.inventory_returns[0].value_cents, Cents(-132_000));
    }

    #[test]
    fn post_refuses_item_lines_on_cash_basis() {
        let ap = id(1);
        let item_id = id(4);
        let items = HashMap::new();
        let err = build_posting_entry(&DebitNotePostingInput {
            debit_note_number: "DN-00001",
            vendor_name: "Vendor",
            contact_id: id(5),
            issue_date: d(2026, 4, 8),
            ledger_start_date: d(2026, 1, 1),
            accounting_basis: AccountingBasis::Cash,
            tax_cents: Cents::ZERO,
            total_cents: Cents(120_000),
            lines: &[DebitNotePostingLine {
                debit_note_line_id: id(11),
                description: None,
                quantity: qty("1"),
                amount_cents: Cents(120_000),
                tax_amount_cents: Cents::ZERO,
                rated_tax_destination: None,
                account_id: None,
                item_id: Some(item_id),
            }],
            items: &items,
            accounts: DebitNotePostingAccounts {
                ap_account_id: Some(ap),
                tax_expense_account_id: None,
            },
        })
        .unwrap_err();
        assert_eq!(err.code(), "inventory_requires_accrual");
    }

    #[test]
    fn validate_application_batch_reuses_payable_bill_rule() {
        let vendor = id(1);
        let other_vendor = id(2);
        let bill1 = id(10);
        let target = BillApplicationTarget {
            bill_id: bill1,
            amount: Cents(20_000),
            bill_status: BillStatus::Posted,
            bill_contact_id: vendor,
            bill_total_cents: Cents(100_000),
            active_payment_applied_cents: Cents(60_000),
            active_debit_applied_cents: Cents::ZERO,
        };

        assert_eq!(
            validate_debit_application_batch(
                DebitNoteStatus::Posted,
                vendor,
                Cents(50_000),
                Cents::ZERO,
                &HashSet::new(),
                &[target],
            )
            .unwrap(),
            Cents(20_000)
        );

        // Draft note refused.
        assert_eq!(
            validate_debit_application_batch(
                DebitNoteStatus::Draft,
                vendor,
                Cents(50_000),
                Cents::ZERO,
                &HashSet::new(),
                &[target],
            )
            .unwrap_err()
            .code(),
            "debit_note_not_posted"
        );

        // Wrong vendor refused via shared rule.
        let mut wrong_vendor = target;
        wrong_vendor.bill_contact_id = other_vendor;
        assert_eq!(
            validate_debit_application_batch(
                DebitNoteStatus::Posted,
                vendor,
                Cents(50_000),
                Cents::ZERO,
                &HashSet::new(),
                &[wrong_vendor],
            )
            .unwrap_err()
            .code(),
            "different_vendor"
        );

        // Exceeding bill balance (paid + debited + new > total) refused via shared rule.
        let mut over_bill = target;
        over_bill.amount = Cents(40_001);
        assert_eq!(
            validate_debit_application_batch(
                DebitNoteStatus::Posted,
                vendor,
                Cents(50_000),
                Cents::ZERO,
                &HashSet::new(),
                &[over_bill],
            )
            .unwrap_err()
            .code(),
            "exceeds_bill_balance"
        );

        // Exceeding debit note balance refused.
        assert_eq!(
            validate_debit_application_batch(
                DebitNoteStatus::Posted,
                vendor,
                Cents(50_000),
                Cents(35_000),
                &HashSet::new(),
                &[target],
            )
            .unwrap_err()
            .code(),
            "exceeds_debit_note"
        );
    }

    proptest! {
        #[test]
        fn posting_entry_always_balances_for_mixed_lines_and_returns(
            exp_amount in 1i64..=500_000,
            exp_tax_rate in 0i32..=25_000,
            exp_reclaimable in any::<bool>(),
            item_qty in 1i64..=20,
            item_price in 1i64..=100_000,
            item_tax_rate in 0i32..=25_000,
            item_reclaimable in any::<bool>(),
            shelf_qty in 0i64..=30,
            shelf_unit_cost in 1i64..=100_000,
        ) {
            let ap = id(1);
            let exp = id(2);
            let inv = id(3);
            let cogs = id(4);
            let input_tax = id(5);
            let tax_exp = id(6);
            let item_id = id(7);

            let q1 = Quantity::ONE;
            let q2 = Quantity::from_scaled(item_qty * 10_000).unwrap();
            let calc = calculate_debit_note_totals(
                &[
                    DebitNoteLineCalcInput {
                        quantity: q1,
                        unit_price: Cents(exp_amount),
                        tax_rate_millipercent: Some(exp_tax_rate),
                        existing_tax_amount: Cents::ZERO,
                    },
                    DebitNoteLineCalcInput {
                        quantity: q2,
                        unit_price: Cents(item_price),
                        tax_rate_millipercent: Some(item_tax_rate),
                        existing_tax_amount: Cents::ZERO,
                    },
                ],
                Cents::ZERO,
                Cents::ZERO,
                DebitNoteStatus::Draft,
            )
            .unwrap();

            let mut items = HashMap::new();
            items.insert(
                item_id,
                DebitNoteItemShelf {
                    item_id,
                    item_name: "Part".into(),
                    stock_account_id: inv,
                    cogs_account_id: cogs,
                    shelf: ShelfState {
                        quantity: StockQuantity::from_scaled(shelf_qty * 10_000),
                        value: Cents(shelf_qty * shelf_unit_cost),
                    },
                },
            );

            let exp_dest = if exp_reclaimable {
                TaxAccountDestination::Account(input_tax)
            } else {
                TaxAccountDestination::NonRecoverablePurchaseTax
            };
            let item_dest = if item_reclaimable {
                TaxAccountDestination::Account(input_tax)
            } else {
                TaxAccountDestination::NonRecoverablePurchaseTax
            };

            let built = build_posting_entry(&DebitNotePostingInput {
                debit_note_number: "DN-00001",
                vendor_name: "Vendor",
                contact_id: id(99),
                issue_date: d(2026, 4, 1),
                ledger_start_date: d(2026, 1, 1),
                accounting_basis: AccountingBasis::Accrual,
                tax_cents: calc.tax,
                total_cents: calc.total,
                lines: &[
                    DebitNotePostingLine {
                        debit_note_line_id: id(10),
                        description: Some("Service credit".into()),
                        quantity: q1,
                        amount_cents: calc.lines[0].amount,
                        tax_amount_cents: calc.lines[0].tax_amount,
                        rated_tax_destination: Some(exp_dest),
                        account_id: Some(exp),
                        item_id: None,
                    },
                    DebitNotePostingLine {
                        debit_note_line_id: id(11),
                        description: Some("Returned part".into()),
                        quantity: q2,
                        amount_cents: calc.lines[1].amount,
                        tax_amount_cents: calc.lines[1].tax_amount,
                        rated_tax_destination: Some(item_dest),
                        account_id: None,
                        item_id: Some(item_id),
                    },
                ],
                items: &items,
                accounts: DebitNotePostingAccounts {
                    ap_account_id: Some(ap),
                    tax_expense_account_id: Some(tax_exp),
                },
            })
            .unwrap();

            let debits: i64 = built
                .journal_lines
                .iter()
                .filter(|l| l.side == Side::Debit)
                .map(|l| l.amount.0)
                .sum();
            let credits: i64 = built
                .journal_lines
                .iter()
                .filter(|l| l.side == Side::Credit)
                .map(|l| l.amount.0)
                .sum();
            prop_assert_eq!(debits, credits);

            // Inventory movement never exceeds on-hand quantity or value.
            if shelf_qty == 0 {
                prop_assert!(built.inventory_returns.is_empty());
            } else {
                prop_assert_eq!(built.inventory_returns.len(), 1);
                let mv = &built.inventory_returns[0];
                prop_assert!(mv.quantity.scaled() < 0);
                prop_assert!(-mv.quantity.scaled() <= shelf_qty * 10_000);
                prop_assert!(-mv.value_cents.0 <= shelf_qty * shelf_unit_cost);
            }
        }
    }
}
