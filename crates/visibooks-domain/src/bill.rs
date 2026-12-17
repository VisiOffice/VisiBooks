//! Pure vendor bill rules: status, item-line disposition, derived normalized
//! vendor invoice numbers, totals calculation, and balanced AP posting entry
//! construction (including tax routing and capitalized inventory receipts).
//!
//! No I/O, no clock, no database.

use std::fmt;
use std::str::FromStr;

use chrono::NaiveDate;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

use crate::Cents;
use crate::account::ParseEnumError;
use crate::inventory::{self, CostingError, JOB_SEGMENT_CODE, StockQuantity};
use crate::invoice::{self, Quantity};
use crate::ledger::Side;
use crate::settings::AccountingBasis;
use crate::tax_rate::{self, TaxAccountDestination, TaxCalculationError};

pub const MAX_BILL_NUMBER_CHARS: usize = 100;
pub const MAX_VENDOR_INVOICE_NUMBER_CHARS: usize = 255;
pub const MAX_PO_NUMBER_CHARS: usize = 100;
pub const MAX_NOTES_CHARS: usize = 10_000;
pub const MAX_DESCRIPTION_CHARS: usize = 2_000;
pub const MAX_EXTERNAL_CHARS: usize = 200;
pub const DEFAULT_CURRENCY: &str = "USD";
pub const DEFAULT_BILL_PREFIX: &str = "BILL-";
pub const DEFAULT_DEBIT_NOTE_PREFIX: &str = "DN-";
pub const MAX_SEQUENCE_PREFIX_CHARS: usize = 32;
pub const BILL_NUMBER_PAD_WIDTH: usize = 5;

/// Lifecycle state of a vendor bill in VisiBooks.
///
/// Pre-posting AP workflow states (`matched`, `approved`) and payment-progress
/// states (`partially_paid`, `closed`) from legacy Rails belong to Payvy or
/// payment balances; VisiBooks stores only `draft`, `posted`, and `void`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BillStatus {
    #[default]
    Draft,
    Posted,
    Void,
}

impl BillStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            BillStatus::Draft => "draft",
            BillStatus::Posted => "posted",
            BillStatus::Void => "void",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "draft" => BillStatus::Draft,
            "posted" => BillStatus::Posted,
            "void" => BillStatus::Void,
            _ => return None,
        })
    }

    /// Maps the legacy Rails `books_bills.status` integer enum into VisiBooks's
    /// collapsed status along with the original workflow status name when
    /// collapsed:
    ///
    /// - `0` (`draft`) -> `Draft`
    /// - `1` (`posted`) -> `Posted`
    /// - `2` (`void`) -> `Void`
    /// - `3` (`matched`) -> `Posted` (collapsed)
    /// - `4` (`approved`) -> `Posted` (collapsed)
    /// - `5` (`partially_paid`) -> `Posted` (collapsed)
    /// - `6` (`closed`) -> `Posted` (collapsed)
    pub fn from_rails_enum(raw: i32) -> Option<(Self, Option<&'static str>)> {
        Some(match raw {
            0 => (BillStatus::Draft, None),
            1 => (BillStatus::Posted, None),
            2 => (BillStatus::Void, None),
            3 => (BillStatus::Posted, Some("matched")),
            4 => (BillStatus::Posted, Some("approved")),
            5 => (BillStatus::Posted, Some("partially_paid")),
            6 => (BillStatus::Posted, Some("closed")),
            _ => return None,
        })
    }

    pub const fn is_draft(self) -> bool {
        matches!(self, BillStatus::Draft)
    }
}

impl fmt::Display for BillStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for BillStatus {
    type Err = ParseEnumError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| ParseEnumError {
            kind: "bill_status",
            value: s.to_owned(),
        })
    }
}

/// How an inventory item purchased on a bill line is treated on posting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ItemDisposition {
    /// Capitalized onto the item's inventory asset account and written as a
    /// positive stock movement.
    Stock,
    /// Expensed immediately to the item's COGS account with its job segment;
    /// holds no inventory movement.
    DirectToJob,
}

impl ItemDisposition {
    pub const fn as_str(self) -> &'static str {
        match self {
            ItemDisposition::Stock => "stock",
            ItemDisposition::DirectToJob => "direct_to_job",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "stock" => ItemDisposition::Stock,
            "direct_to_job" => ItemDisposition::DirectToJob,
            _ => return None,
        })
    }
}

impl fmt::Display for ItemDisposition {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ItemDisposition {
    type Err = ParseEnumError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| ParseEnumError {
            kind: "item_disposition",
            value: s.to_owned(),
        })
    }
}

/// Derives the canonical normalized vendor invoice number for duplicate
/// detection without storing a mutable column that a writer can desync.
///
/// Rules:
/// - Strips all non-alphanumeric characters and uppercases ASCII letters.
/// - Repeatedly strips leading labels (`INVOICE`, `INV`, `BILL`, `NUM`, `NO`).
/// - Strips leading zeros (`0`).
/// - Returns `None` when blank or nothing remains after normalization.
pub fn normalize_vendor_invoice_number(raw: Option<&str>) -> Option<String> {
    let raw = raw?;
    if raw.trim().is_empty() {
        return None;
    }

    let cleaned: String = raw
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_uppercase())
        .collect();

    if cleaned.is_empty() {
        return None;
    }

    let mut rest = cleaned.as_str();
    loop {
        let before = rest;
        for prefix in ["INVOICE", "INV", "BILL", "NUM", "NO"] {
            if let Some(stripped) = rest.strip_prefix(prefix) {
                rest = stripped;
                break;
            }
        }
        if rest.len() == before.len() {
            break;
        }
    }

    let trimmed = rest.trim_start_matches('0');
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum BillValidationError {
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
    #[error("disposition is only allowed on item lines")]
    DispositionWithoutItem,
    #[error("direct_to_job disposition requires a segment of the 'job' segment type")]
    DirectToJobNeedsJobSegment,
    #[error("metadata must be a JSON object")]
    InvalidMetadata,
}

impl BillValidationError {
    pub const fn code(&self) -> &'static str {
        match self {
            BillValidationError::FieldTooLong { .. } => "field_too_long",
            BillValidationError::InvalidCurrency => "invalid_currency",
            BillValidationError::NegativeUnitPrice => "negative_unit_price",
            BillValidationError::NegativeTax => "negative_tax",
            BillValidationError::NegativePosition => "negative_position",
            BillValidationError::DispositionWithoutItem => "disposition_without_item",
            BillValidationError::DirectToJobNeedsJobSegment => "direct_to_job_needs_job_segment",
            BillValidationError::InvalidMetadata => "invalid_metadata",
        }
    }
}

/// Trims an optional text field, turning blank strings into `None`, and
/// enforces a maximum character length.
pub fn normalize_optional_text(
    raw: Option<&str>,
    field: &'static str,
    max_chars: usize,
) -> Result<Option<String>, BillValidationError> {
    let Some(trimmed) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    if trimmed.chars().count() > max_chars {
        return Err(BillValidationError::FieldTooLong { field, max_chars });
    }
    Ok(Some(trimmed.to_owned()))
}

/// Normalizes an optional currency code to 3 uppercase ASCII letters,
/// defaulting to `"USD"`.
pub fn normalize_currency(raw: Option<&str>) -> Result<String, BillValidationError> {
    let Some(s) = raw else {
        return Ok(DEFAULT_CURRENCY.to_owned());
    };
    let upper = s.trim().to_ascii_uppercase();
    if upper.len() != 3 || !upper.bytes().all(|b| b.is_ascii_uppercase()) {
        return Err(BillValidationError::InvalidCurrency);
    }
    Ok(upper)
}

pub fn validate_unit_price(unit_price: Cents) -> Result<Cents, BillValidationError> {
    if unit_price.is_negative() {
        return Err(BillValidationError::NegativeUnitPrice);
    }
    Ok(unit_price)
}

pub fn validate_non_negative_tax(tax: Cents) -> Result<Cents, BillValidationError> {
    if tax.is_negative() {
        return Err(BillValidationError::NegativeTax);
    }
    Ok(tax)
}

pub fn validate_position(position: i32) -> Result<i32, BillValidationError> {
    if position < 0 {
        return Err(BillValidationError::NegativePosition);
    }
    Ok(position)
}

/// Resolves and validates a bill line's `disposition` given whether it names an
/// inventory item and its optional segment's `segment_type.code`.
///
/// Rules:
/// - Non-item lines must have `disposition = None`.
/// - Item lines default to `direct_to_job` when their segment belongs to the
///   `job` segment type, otherwise `stock` (a non-job segment such as
///   `department` keeps its segment for reporting and stays `stock`).
/// - Explicit `direct_to_job` requires a segment of the `job` segment type.
pub fn resolve_item_disposition(
    item_id: Option<Uuid>,
    explicit: Option<ItemDisposition>,
    segment_type_code: Option<&str>,
) -> Result<Option<ItemDisposition>, BillValidationError> {
    if item_id.is_none() {
        return match explicit {
            None => Ok(None),
            Some(_) => Err(BillValidationError::DispositionWithoutItem),
        };
    }

    let is_job_segment = segment_type_code.is_some_and(|code| code.eq_ignore_ascii_case(JOB_SEGMENT_CODE));

    match explicit {
        Some(ItemDisposition::DirectToJob) => {
            if is_job_segment {
                Ok(Some(ItemDisposition::DirectToJob))
            } else {
                Err(BillValidationError::DirectToJobNeedsJobSegment)
            }
        }
        Some(ItemDisposition::Stock) => Ok(Some(ItemDisposition::Stock)),
        None => Ok(Some(if is_job_segment {
            ItemDisposition::DirectToJob
        } else {
            ItemDisposition::Stock
        })),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum BillCalculationError {
    #[error("unit_price_cents must be zero or positive")]
    NegativeUnitPrice,
    #[error("tax amount must be zero or positive")]
    NegativeTax,
    #[error("amount_paid_cents must be zero or positive")]
    NegativeAmountPaid,
    #[error("tax calculation failed: {0}")]
    Tax(#[from] TaxCalculationError),
    #[error("bill calculation overflowed Cents range")]
    Overflow,
}

/// Input for one bill line passed to [`calculate_totals`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BillLineCalcInput {
    pub quantity: Quantity,
    pub unit_price: Cents,
    /// When `Some(rate)`, line tax is computed from `amount * rate` via
    /// [`tax_rate::calculate_tax`] and `rate` is snapshotted. When `None`, the
    /// line keeps `existing_tax_amount` untouched (preserving imported tax).
    pub tax_rate_millipercent: Option<i32>,
    pub existing_tax_amount: Cents,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ComputedBillLine {
    pub amount: Cents,
    pub tax_amount: Cents,
    pub tax_rate_millipercent_snapshot: Option<i32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComputedBillTotals {
    pub lines: Vec<ComputedBillLine>,
    pub subtotal: Cents,
    pub tax: Cents,
    pub total: Cents,
    pub amount_paid: Cents,
    pub balance_due: Cents,
}

/// Computes a bill line's amount as `round_half_up(quantity * unit_price)` with
/// exact `i128` arithmetic, requiring `unit_price >= 0`.
pub fn calculate_line_amount(quantity: Quantity, unit_price: Cents) -> Result<Cents, BillCalculationError> {
    if unit_price.is_negative() {
        return Err(BillCalculationError::NegativeUnitPrice);
    }
    invoice::calculate_line_amount(quantity, unit_price).map_err(|_| BillCalculationError::Overflow)
}

/// Pure bill totals calculator matching `Books::Bills::RecalculateTotals`:
///
/// - Line amount = `round_half_up(quantity * unit_price)` (exact integer math).
/// - Rated line tax = [`tax_rate::calculate_tax`] on the line amount, with the
///   rate snapshotted.
/// - Unrated line keeps its existing `tax_amount` (imported/hand-entered tax).
/// - `subtotal = sum(line.amount)`.
/// - `header_tax` is replaced by `sum(line.tax_amount)` ONLY when that sum is
///   strictly positive; otherwise `header_tax` stands.
/// - `total = subtotal + tax`.
/// - `balance_due = 0` when `status == Void`, else `total - amount_paid`.
pub fn calculate_totals(
    lines: &[BillLineCalcInput],
    header_tax: Cents,
    amount_paid: Cents,
    status: BillStatus,
) -> Result<ComputedBillTotals, BillCalculationError> {
    if header_tax.is_negative() {
        return Err(BillCalculationError::NegativeTax);
    }
    if amount_paid.is_negative() {
        return Err(BillCalculationError::NegativeAmountPaid);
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
                    return Err(BillCalculationError::NegativeTax);
                }
                (line.existing_tax_amount, None)
            }
        };
        subtotal = subtotal.checked_add(amount).ok_or(BillCalculationError::Overflow)?;
        line_tax_sum = line_tax_sum
            .checked_add(tax_amount)
            .ok_or(BillCalculationError::Overflow)?;
        computed_lines.push(ComputedBillLine {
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
    let total = subtotal.checked_add(tax).ok_or(BillCalculationError::Overflow)?;
    let balance_due = match status {
        BillStatus::Void => Cents::ZERO,
        BillStatus::Draft | BillStatus::Posted => {
            total.checked_sub(amount_paid).ok_or(BillCalculationError::Overflow)?
        }
    };

    Ok(ComputedBillTotals {
        lines: computed_lines,
        subtotal,
        tax,
        total,
        amount_paid,
        balance_due,
    })
}

/// Errors produced when validating or building the posting journal entry for a
/// vendor bill.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum BillPostingError {
    #[error("bill must have at least one line to post")]
    EmptyBill,
    #[error("bill issue date {issue_date} precedes the ledger start date {ledger_start_date}")]
    BeforeLedgerStart {
        issue_date: NaiveDate,
        ledger_start_date: NaiveDate,
    },
    #[error("inventory items need accrual-basis books; this company reports on cash")]
    InventoryRequiresAccrual,
    #[error("line \"{description}\" must have an expense account or inventory item assigned")]
    LineMissingAccount { description: String },
    #[error("line \"{description}\" must have a non-zero amount")]
    LineZeroAmount { description: String },
    #[error("line \"{description}\" cannot have a negative amount")]
    LineNegativeAmount { description: String },
    #[error("accounts payable account is not configured in company settings")]
    MissingApAccount,
    #[error("tax expense account is not configured; create an active expense account with sub_type 'tax'")]
    MissingTaxExpenseAccount,
    #[error("bill produces no non-zero journal lines to post")]
    ZeroEntry,
    #[error("bill posting entry does not balance (debits={debits}, credits={credits})")]
    UnbalancedEntry { debits: Cents, credits: Cents },
    #[error("bill sequence prefix or next number is invalid")]
    InvalidSequence,
    #[error("bill posting calculation overflowed Cents range")]
    Overflow,
    #[error("inventory unit cost calculation failed: {0}")]
    Costing(#[from] CostingError),
}

impl BillPostingError {
    /// Stable error code returned by commands when bill posting refuses.
    pub const fn code(&self) -> &'static str {
        match self {
            BillPostingError::EmptyBill => "bill_has_no_lines",
            BillPostingError::BeforeLedgerStart { .. } => "period_closed",
            BillPostingError::InventoryRequiresAccrual => "inventory_requires_accrual",
            BillPostingError::LineMissingAccount { .. } => "line_missing_account",
            BillPostingError::LineZeroAmount { .. } => "line_zero_amount",
            BillPostingError::LineNegativeAmount { .. } => "line_negative_amount",
            BillPostingError::MissingApAccount => "ap_account_not_configured",
            BillPostingError::MissingTaxExpenseAccount => "tax_expense_account_missing",
            BillPostingError::ZeroEntry => "bill_entry_empty",
            BillPostingError::UnbalancedEntry { .. } => "unbalanced_bill_entry",
            BillPostingError::InvalidSequence => "invalid_bill_sequence",
            BillPostingError::Overflow => "amount_overflow",
            BillPostingError::Costing(_) => "valuation_overflow",
        }
    }
}

/// Formats a sequential bill number as `<prefix><zero-padded 5-digit number>`
/// (e.g. `("BILL-", 1)` -> `"BILL-00001"`, `("BILL-", 123456)` -> `"BILL-123456"`).
pub fn format_bill_number(prefix: &str, number: i32) -> Result<String, BillPostingError> {
    let trimmed = prefix.trim();
    let len = trimmed.chars().count();
    if len == 0 || len > MAX_SEQUENCE_PREFIX_CHARS || number <= 0 {
        return Err(BillPostingError::InvalidSequence);
    }
    Ok(format!("{trimmed}{number:0width$}", width = BILL_NUMBER_PAD_WIDTH))
}

/// Resolved accounts available to [`build_posting_entry`]. No account is ever
/// created on the fly during posting.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BillPostingAccounts {
    pub ap_account_id: Option<Uuid>,
    pub tax_expense_account_id: Option<Uuid>,
}

/// One resolved bill line passed into [`build_posting_entry`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BillPostingLine {
    pub bill_line_id: Uuid,
    pub description: Option<String>,
    pub quantity: Quantity,
    pub amount_cents: Cents,
    pub tax_amount_cents: Cents,
    /// `Some(dest)` when this line names a purchase-side tax rate (resolved via
    /// [`tax_rate::purchase_tax_account`]); `None` when the line has no tax rate
    /// (unrated/imported tax falls into the unexplained remainder -> Tax Expense).
    pub rated_tax_destination: Option<TaxAccountDestination>,
    /// Resolved debit account for this line:
    /// - For a non-item line: `line.account_id`.
    /// - For an item line with `disposition == Stock`: the item's inventory account.
    /// - For an item line with `disposition == DirectToJob`: the item's COGS account.
    ///
    /// `None` only when neither `account_id` nor `item_id` was assigned.
    pub debit_account_id: Option<Uuid>,
    pub item_id: Option<Uuid>,
    pub disposition: Option<ItemDisposition>,
    /// Optional `(segment_type_id, segment_id)` carried on the journal line.
    pub segment: Option<(Uuid, Uuid)>,
}

/// Inputs to the single pure bill posting builder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BillPostingInput<'a> {
    pub bill_number: &'a str,
    pub vendor_name: &'a str,
    pub contact_id: Uuid,
    pub issue_date: NaiveDate,
    pub ledger_start_date: NaiveDate,
    pub accounting_basis: AccountingBasis,
    pub tax_cents: Cents,
    pub total_cents: Cents,
    pub lines: &'a [BillPostingLine],
    pub accounts: BillPostingAccounts,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuiltBillJournalLine {
    pub account_id: Uuid,
    pub side: Side,
    pub amount: Cents,
    pub memo: String,
    pub segments: Vec<(Uuid, Uuid)>,
}

/// One stock receipt movement derived from a capitalized stock bill line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuiltInventoryReceipt {
    pub bill_line_id: Uuid,
    pub item_id: Uuid,
    pub occurred_on: NaiveDate,
    pub quantity: StockQuantity,
    pub value_cents: Cents,
    pub unit_cost_snapshot: Option<Cents>,
    pub segment_id: Option<Uuid>,
}

/// Complete journal entry and inventory receipt blueprint produced by
/// [`build_posting_entry`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuiltBillPosting {
    pub entry_date: NaiveDate,
    pub memo: String,
    pub contact_id: Uuid,
    pub journal_lines: Vec<BuiltBillJournalLine>,
    pub inventory_receipts: Vec<BuiltInventoryReceipt>,
}

/// Single pure domain function that builds the balanced double-entry journal
/// entry and matching inventory stock receipts for posting a vendor bill.
///
/// Rules:
/// - Refuses empty bills, `issue_date < ledger_start_date` (`period_closed`),
///   item lines on cash-basis books, lines missing both account and item,
///   zero-amount lines, and missing AP / tax expense accounts.
/// - Line order matches Rails `Books::Bills::Post`:
///   1. One debit per bill line (carrying its optional segment).
///   2. Tax debits grouped by `(account_id, segment)` in first-seen order:
///      - Reclaimable rated tax -> the rate's `reclaimable_account_id`.
///      - Non-reclaimable rated tax on an item line -> follows the goods (same
///        debit account and segment as the line, and capitalized into the stock
///        movement value when `disposition == Stock`).
///      - Non-reclaimable rated tax on a non-item line -> Tax Expense.
///      - Unexplained tax remainder (`bill.tax_cents - sum(rated_line_tax)`)
///        -> Tax Expense (unassigned segment; never capitalized into stock).
///   3. One credit to Accounts Payable for `bill.total_cents`.
/// - Guarantees `total_debits == total_credits` and `journal_lines.len() >= 2`.
pub fn build_posting_entry(input: &BillPostingInput<'_>) -> Result<BuiltBillPosting, BillPostingError> {
    if input.lines.is_empty() {
        return Err(BillPostingError::EmptyBill);
    }
    if input.issue_date < input.ledger_start_date {
        return Err(BillPostingError::BeforeLedgerStart {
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
            return Err(BillPostingError::InventoryRequiresAccrual);
        }
        if line.debit_account_id.is_none() {
            return Err(BillPostingError::LineMissingAccount {
                description: label.to_owned(),
            });
        }
        if line.amount_cents.is_zero() {
            return Err(BillPostingError::LineZeroAmount {
                description: label.to_owned(),
            });
        }
        if line.amount_cents.is_negative() {
            return Err(BillPostingError::LineNegativeAmount {
                description: label.to_owned(),
            });
        }
    }

    let ap_account_id = input.accounts.ap_account_id.ok_or(BillPostingError::MissingApAccount)?;

    let number = input.bill_number.trim();
    let vendor = input.vendor_name.trim();
    let memo = format!("Bill {number} \u{2014} {vendor}");

    let mut journal_lines: Vec<BuiltBillJournalLine> = Vec::with_capacity(input.lines.len() + 3);

    // 1. One debit per bill line, in order.
    for line in input.lines {
        let account_id = line.debit_account_id.expect("validated above");
        let line_memo = line
            .description
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("Bill line")
            .to_owned();
        journal_lines.push(BuiltBillJournalLine {
            account_id,
            side: Side::Debit,
            amount: line.amount_cents,
            memo: line_memo,
            segments: line.segment.into_iter().collect(),
        });
    }

    // 2. Compute rated tax destinations ONCE so journal lines and capitalized
    // inventory receipts can never disagree.
    struct TaxDest {
        account_id: Uuid,
        amount: Cents,
    }

    struct TaxBucket {
        account_id: Uuid,
        segment: Option<(Uuid, Uuid)>,
        amount: Cents,
    }

    let mut per_line_tax_dest: Vec<Option<TaxDest>> = Vec::with_capacity(input.lines.len());
    let mut tax_buckets: Vec<TaxBucket> = Vec::new();
    let mut rated_tax_sum = Cents::ZERO;

    for line in input.lines {
        let debit_account_id = line.debit_account_id.expect("validated above");
        let Some(dest) = line.rated_tax_destination else {
            per_line_tax_dest.push(None);
            continue;
        };
        if line.tax_amount_cents.is_zero() {
            per_line_tax_dest.push(None);
            continue;
        }

        let tax_account_id = match dest {
            TaxAccountDestination::Account(id) => id,
            TaxAccountDestination::NonRecoverablePurchaseTax => {
                if line.item_id.is_some() {
                    debit_account_id
                } else {
                    input
                        .accounts
                        .tax_expense_account_id
                        .ok_or(BillPostingError::MissingTaxExpenseAccount)?
                }
            }
            TaxAccountDestination::DefaultTaxPayable => input
                .accounts
                .tax_expense_account_id
                .ok_or(BillPostingError::MissingTaxExpenseAccount)?,
        };

        let tax_segment = if tax_account_id == debit_account_id {
            line.segment
        } else {
            None
        };

        rated_tax_sum = rated_tax_sum
            .checked_add(line.tax_amount_cents)
            .ok_or(BillPostingError::Overflow)?;

        if let Some(bucket) = tax_buckets
            .iter_mut()
            .find(|b| b.account_id == tax_account_id && b.segment == tax_segment)
        {
            bucket.amount = bucket
                .amount
                .checked_add(line.tax_amount_cents)
                .ok_or(BillPostingError::Overflow)?;
        } else {
            tax_buckets.push(TaxBucket {
                account_id: tax_account_id,
                segment: tax_segment,
                amount: line.tax_amount_cents,
            });
        }

        per_line_tax_dest.push(Some(TaxDest {
            account_id: tax_account_id,
            amount: line.tax_amount_cents,
        }));
    }

    let unexplained = input
        .tax_cents
        .checked_sub(rated_tax_sum)
        .ok_or(BillPostingError::Overflow)?;
    if unexplained.is_positive() {
        let tax_expense_id = input
            .accounts
            .tax_expense_account_id
            .ok_or(BillPostingError::MissingTaxExpenseAccount)?;
        if let Some(bucket) = tax_buckets
            .iter_mut()
            .find(|b| b.account_id == tax_expense_id && b.segment.is_none())
        {
            bucket.amount = bucket
                .amount
                .checked_add(unexplained)
                .ok_or(BillPostingError::Overflow)?;
        } else {
            tax_buckets.push(TaxBucket {
                account_id: tax_expense_id,
                segment: None,
                amount: unexplained,
            });
        }
    }

    for bucket in tax_buckets {
        if !bucket.amount.is_positive() {
            continue;
        }
        journal_lines.push(BuiltBillJournalLine {
            account_id: bucket.account_id,
            side: Side::Debit,
            amount: bucket.amount,
            memo: format!("Tax on Bill {number}"),
            segments: bucket.segment.into_iter().collect(),
        });
    }

    // 3. One credit to Accounts Payable for the bill total.
    if input.total_cents.is_positive() {
        journal_lines.push(BuiltBillJournalLine {
            account_id: ap_account_id,
            side: Side::Credit,
            amount: input.total_cents,
            memo: format!("Bill {number}"),
            segments: Vec::new(),
        });
    }

    let mut debits = Cents::ZERO;
    let mut credits = Cents::ZERO;
    for l in &journal_lines {
        match l.side {
            Side::Debit => {
                debits = debits.checked_add(l.amount).ok_or(BillPostingError::Overflow)?;
            }
            Side::Credit => {
                credits = credits.checked_add(l.amount).ok_or(BillPostingError::Overflow)?;
            }
        }
    }

    if journal_lines.len() < 2 || debits.is_zero() {
        return Err(BillPostingError::ZeroEntry);
    }
    if debits != credits {
        return Err(BillPostingError::UnbalancedEntry { debits, credits });
    }

    // 4. Stock receipts for capitalized item lines (disposition != direct_to_job).
    let mut inventory_receipts = Vec::new();
    for (line, tax_dest) in input.lines.iter().zip(per_line_tax_dest.iter()) {
        let Some(item_id) = line.item_id else {
            continue;
        };
        if line.disposition == Some(ItemDisposition::DirectToJob) {
            continue;
        }
        let debit_account_id = line.debit_account_id.expect("validated above");
        let capitalized_tax = match tax_dest {
            Some(dest) if dest.account_id == debit_account_id => dest.amount,
            _ => Cents::ZERO,
        };
        let value_cents = line
            .amount_cents
            .checked_add(capitalized_tax)
            .ok_or(BillPostingError::Overflow)?;
        let quantity = StockQuantity::from_scaled(line.quantity.scaled());
        let unit_cost_snapshot = inventory::unit_cost_cents(value_cents, quantity)?;
        inventory_receipts.push(BuiltInventoryReceipt {
            bill_line_id: line.bill_line_id,
            item_id,
            occurred_on: input.issue_date,
            quantity,
            value_cents,
            unit_cost_snapshot,
            segment_id: line.segment.map(|(_, seg_id)| seg_id),
        });
    }

    Ok(BuiltBillPosting {
        entry_date: input.issue_date,
        memo,
        contact_id: input.contact_id,
        journal_lines,
        inventory_receipts,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn d(y: i32, m: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, day).unwrap()
    }

    #[test]
    fn bill_status_parsing_and_rails_enum_mapping() {
        assert_eq!(BillStatus::default(), BillStatus::Draft);
        for (s, st) in [
            ("draft", BillStatus::Draft),
            ("posted", BillStatus::Posted),
            ("void", BillStatus::Void),
        ] {
            assert_eq!(BillStatus::parse(s), Some(st));
            assert_eq!(s.parse::<BillStatus>().unwrap(), st);
            assert_eq!(st.as_str(), s);
            assert_eq!(st.to_string(), s);
        }
        assert_eq!(BillStatus::parse("approved"), None);

        // Rails workflow/payment statuses collapse to posted.
        assert_eq!(BillStatus::from_rails_enum(0), Some((BillStatus::Draft, None)));
        assert_eq!(BillStatus::from_rails_enum(1), Some((BillStatus::Posted, None)));
        assert_eq!(BillStatus::from_rails_enum(2), Some((BillStatus::Void, None)));
        assert_eq!(
            BillStatus::from_rails_enum(3),
            Some((BillStatus::Posted, Some("matched")))
        );
        assert_eq!(
            BillStatus::from_rails_enum(4),
            Some((BillStatus::Posted, Some("approved")))
        );
        assert_eq!(
            BillStatus::from_rails_enum(5),
            Some((BillStatus::Posted, Some("partially_paid")))
        );
        assert_eq!(
            BillStatus::from_rails_enum(6),
            Some((BillStatus::Posted, Some("closed")))
        );
        assert_eq!(BillStatus::from_rails_enum(7), None);
    }

    #[test]
    fn normalize_vendor_invoice_number_strips_noise_prefixes_and_leading_zeros() {
        assert_eq!(normalize_vendor_invoice_number(None), None);
        assert_eq!(normalize_vendor_invoice_number(Some("")), None);
        assert_eq!(normalize_vendor_invoice_number(Some("   ")), None);
        assert_eq!(normalize_vendor_invoice_number(Some("---###")), None);
        assert_eq!(normalize_vendor_invoice_number(Some("0000")), None);
        assert_eq!(normalize_vendor_invoice_number(Some("INV-000")), None);

        assert_eq!(
            normalize_vendor_invoice_number(Some("3847542")),
            Some("3847542".to_owned())
        );
        assert_eq!(
            normalize_vendor_invoice_number(Some("INV-00123")),
            Some("123".to_owned())
        );
        assert_eq!(
            normalize_vendor_invoice_number(Some("Invoice #00456")),
            Some("456".to_owned())
        );
        assert_eq!(
            normalize_vendor_invoice_number(Some("Bill No. 00789")),
            Some("789".to_owned())
        );
        assert_eq!(
            normalize_vendor_invoice_number(Some("inv-num-0042a")),
            Some("42A".to_owned())
        );
        assert_eq!(
            normalize_vendor_invoice_number(Some("  abc-001 ")),
            Some("ABC001".to_owned())
        );
    }

    #[test]
    fn item_disposition_defaults_and_validations() {
        let item = Some(Uuid::from_u128(1));
        assert_eq!(resolve_item_disposition(None, None, None), Ok(None));
        assert_eq!(
            resolve_item_disposition(None, Some(ItemDisposition::Stock), None),
            Err(BillValidationError::DispositionWithoutItem)
        );
        // Item with no segment defaults to stock.
        assert_eq!(
            resolve_item_disposition(item, None, None),
            Ok(Some(ItemDisposition::Stock))
        );
        // Item with a job segment defaults to direct_to_job.
        assert_eq!(
            resolve_item_disposition(item, None, Some("job")),
            Ok(Some(ItemDisposition::DirectToJob))
        );
        // Item with a department segment defaults to stock (only job segment consumes).
        assert_eq!(
            resolve_item_disposition(item, None, Some("department")),
            Ok(Some(ItemDisposition::Stock))
        );
        // Explicit direct_to_job requires a job segment.
        assert_eq!(
            resolve_item_disposition(item, Some(ItemDisposition::DirectToJob), None),
            Err(BillValidationError::DirectToJobNeedsJobSegment)
        );
        assert_eq!(
            resolve_item_disposition(item, Some(ItemDisposition::DirectToJob), Some("department")),
            Err(BillValidationError::DirectToJobNeedsJobSegment)
        );
        assert_eq!(
            resolve_item_disposition(item, Some(ItemDisposition::DirectToJob), Some("job")),
            Ok(Some(ItemDisposition::DirectToJob))
        );
        // Explicit stock is allowed even when a job segment is present.
        assert_eq!(
            resolve_item_disposition(item, Some(ItemDisposition::Stock), Some("job")),
            Ok(Some(ItemDisposition::Stock))
        );
    }

    #[test]
    fn totals_preserve_header_tax_until_lines_carry_tax() {
        // Hand-entered header tax stays when lines have 0 tax.
        let t1 = calculate_totals(
            &[BillLineCalcInput {
                quantity: Quantity::ONE,
                unit_price: Cents(100_000),
                tax_rate_millipercent: None,
                existing_tax_amount: Cents::ZERO,
            }],
            Cents(7_500),
            Cents::ZERO,
            BillStatus::Draft,
        )
        .unwrap();
        assert_eq!(t1.subtotal, Cents(100_000));
        assert_eq!(t1.tax, Cents(7_500));
        assert_eq!(t1.total, Cents(107_500));
        assert_eq!(t1.balance_due, Cents(107_500));

        // Rated lines replace header tax and snapshot rate.
        let t2 = calculate_totals(
            &[
                BillLineCalcInput {
                    quantity: Quantity::ONE,
                    unit_price: Cents(100_000),
                    tax_rate_millipercent: Some(20_000),
                    existing_tax_amount: Cents::ZERO,
                },
                BillLineCalcInput {
                    quantity: Quantity::ONE,
                    unit_price: Cents(50_000),
                    tax_rate_millipercent: Some(5_000),
                    existing_tax_amount: Cents::ZERO,
                },
            ],
            Cents(999),
            Cents::ZERO,
            BillStatus::Draft,
        )
        .unwrap();
        assert_eq!(t2.lines[0].tax_amount, Cents(20_000));
        assert_eq!(t2.lines[0].tax_rate_millipercent_snapshot, Some(20_000));
        assert_eq!(t2.lines[1].tax_amount, Cents(2_500));
        assert_eq!(t2.lines[1].tax_rate_millipercent_snapshot, Some(5_000));
        assert_eq!(t2.subtotal, Cents(150_000));
        assert_eq!(t2.tax, Cents(22_500));
        assert_eq!(t2.total, Cents(172_500));

        // Unrated imported line tax is preserved and summed into header tax.
        let t3 = calculate_totals(
            &[BillLineCalcInput {
                quantity: Quantity::ONE,
                unit_price: Cents(100_000),
                tax_rate_millipercent: None,
                existing_tax_amount: Cents(12_345),
            }],
            Cents::ZERO,
            Cents::ZERO,
            BillStatus::Draft,
        )
        .unwrap();
        assert_eq!(t3.lines[0].tax_amount, Cents(12_345));
        assert_eq!(t3.tax, Cents(12_345));
        assert_eq!(t3.total, Cents(112_345));

        // Void clears balance due to 0.
        let t4 = calculate_totals(
            &[BillLineCalcInput {
                quantity: Quantity::ONE,
                unit_price: Cents(100_000),
                tax_rate_millipercent: None,
                existing_tax_amount: Cents::ZERO,
            }],
            Cents::ZERO,
            Cents::ZERO,
            BillStatus::Void,
        )
        .unwrap();
        assert_eq!(t4.balance_due, Cents::ZERO);
    }

    #[test]
    fn format_bill_number_pads_to_five_digits() {
        assert_eq!(format_bill_number("BILL-", 1).unwrap(), "BILL-00001");
        assert_eq!(format_bill_number("BILL-", 42).unwrap(), "BILL-00042");
        assert_eq!(format_bill_number("BILL-", 123_456).unwrap(), "BILL-123456");
        assert_eq!(format_bill_number("", 1), Err(BillPostingError::InvalidSequence));
        assert_eq!(format_bill_number("BILL-", 0), Err(BillPostingError::InvalidSequence));
    }

    #[test]
    fn posting_entry_routes_tax_and_capitalizes_stock_items() {
        let vendor_id = Uuid::from_u128(1);
        let ap = Uuid::from_u128(10);
        let tax_exp = Uuid::from_u128(11);
        let input_tax = Uuid::from_u128(12);
        let inv_acct = Uuid::from_u128(13);
        let cogs_acct = Uuid::from_u128(14);
        let exp_acct = Uuid::from_u128(15);
        let item_a = Uuid::from_u128(20);
        let item_b = Uuid::from_u128(21);
        let job_type = Uuid::from_u128(30);
        let job_seg = Uuid::from_u128(31);

        // Mix: stock item with non-recoverable tax (capitalized), direct-to-job item
        // with non-recoverable tax (follows COGS + job segment), expense with
        // recoverable tax (Input Tax Receivable), plus unrated remainder (Tax Expense).
        let lines = vec![
            BillPostingLine {
                bill_line_id: Uuid::from_u128(101),
                description: Some("Condenser".into()),
                quantity: "10".parse().unwrap(),
                amount_cents: Cents(1_200_000),
                tax_amount_cents: Cents(120_000),
                rated_tax_destination: Some(TaxAccountDestination::NonRecoverablePurchaseTax),
                debit_account_id: Some(inv_acct),
                item_id: Some(item_a),
                disposition: Some(ItemDisposition::Stock),
                segment: None,
            },
            BillPostingLine {
                bill_line_id: Uuid::from_u128(102),
                description: Some("Direct condenser".into()),
                quantity: Quantity::ONE,
                amount_cents: Cents(120_000),
                tax_amount_cents: Cents(12_000),
                rated_tax_destination: Some(TaxAccountDestination::NonRecoverablePurchaseTax),
                debit_account_id: Some(cogs_acct),
                item_id: Some(item_b),
                disposition: Some(ItemDisposition::DirectToJob),
                segment: Some((job_type, job_seg)),
            },
            BillPostingLine {
                bill_line_id: Uuid::from_u128(103),
                description: Some("Freight".into()),
                quantity: Quantity::ONE,
                amount_cents: Cents(50_000),
                tax_amount_cents: Cents(10_000),
                rated_tax_destination: Some(TaxAccountDestination::Account(input_tax)),
                debit_account_id: Some(exp_acct),
                item_id: None,
                disposition: None,
                segment: None,
            },
        ];

        // Total tax = 120_000 + 12_000 + 10_000 + 3_000 unexplained = 145_000.
        let built = build_posting_entry(&BillPostingInput {
            bill_number: "BILL-00001",
            vendor_name: "Acme HVAC",
            contact_id: vendor_id,
            issue_date: d(2026, 3, 6),
            ledger_start_date: d(2026, 1, 1),
            accounting_basis: AccountingBasis::Accrual,
            tax_cents: Cents(145_000),
            total_cents: Cents(1_370_000 + 145_000),
            lines: &lines,
            accounts: BillPostingAccounts {
                ap_account_id: Some(ap),
                tax_expense_account_id: Some(tax_exp),
            },
        })
        .unwrap();

        assert_eq!(built.entry_date, d(2026, 3, 6));
        assert_eq!(built.memo, "Bill BILL-00001 \u{2014} Acme HVAC");

        // 3 line debits + 4 tax debits + 1 AP credit = 8 lines.
        assert_eq!(built.journal_lines.len(), 8);
        assert_eq!(built.journal_lines[0].account_id, inv_acct);
        assert_eq!(built.journal_lines[0].amount, Cents(1_200_000));
        assert_eq!(built.journal_lines[1].account_id, cogs_acct);
        assert_eq!(built.journal_lines[1].segments, vec![(job_type, job_seg)]);
        assert_eq!(built.journal_lines[2].account_id, exp_acct);

        // Tax lines in deterministic first-seen order: inv_acct, (cogs_acct, job_seg), input_tax, tax_exp.
        assert_eq!(built.journal_lines[3].account_id, inv_acct);
        assert_eq!(built.journal_lines[3].amount, Cents(120_000));
        assert_eq!(built.journal_lines[4].account_id, cogs_acct);
        assert_eq!(built.journal_lines[4].amount, Cents(12_000));
        assert_eq!(built.journal_lines[4].segments, vec![(job_type, job_seg)]);
        assert_eq!(built.journal_lines[5].account_id, input_tax);
        assert_eq!(built.journal_lines[5].amount, Cents(10_000));
        assert_eq!(built.journal_lines[6].account_id, tax_exp);
        assert_eq!(built.journal_lines[6].amount, Cents(3_000));

        // AP credit is last.
        let ap_line = built.journal_lines.last().unwrap();
        assert_eq!(ap_line.account_id, ap);
        assert_eq!(ap_line.side, Side::Credit);
        assert_eq!(ap_line.amount, Cents(1_515_000));

        // Only the stock line writes an inventory receipt, with capitalized tax included!
        assert_eq!(built.inventory_receipts.len(), 1);
        let r = &built.inventory_receipts[0];
        assert_eq!(r.item_id, item_a);
        assert_eq!(r.quantity, StockQuantity::from_scaled(100_000));
        assert_eq!(r.value_cents, Cents(1_320_000));
        assert_eq!(r.unit_cost_snapshot, Some(Cents(132_000)));
    }

    #[test]
    fn posting_refuses_before_ledger_start_and_cash_basis_items() {
        let ap = Uuid::from_u128(10);
        let exp = Uuid::from_u128(11);
        let line = BillPostingLine {
            bill_line_id: Uuid::from_u128(1),
            description: Some("Supplies".into()),
            quantity: Quantity::ONE,
            amount_cents: Cents(10_000),
            tax_amount_cents: Cents::ZERO,
            rated_tax_destination: None,
            debit_account_id: Some(exp),
            item_id: None,
            disposition: None,
            segment: None,
        };

        let err = build_posting_entry(&BillPostingInput {
            bill_number: "BILL-00001",
            vendor_name: "V",
            contact_id: Uuid::from_u128(2),
            issue_date: d(2025, 12, 31),
            ledger_start_date: d(2026, 1, 1),
            accounting_basis: AccountingBasis::Accrual,
            tax_cents: Cents::ZERO,
            total_cents: Cents(10_000),
            lines: &[line],
            accounts: BillPostingAccounts {
                ap_account_id: Some(ap),
                tax_expense_account_id: None,
            },
        })
        .unwrap_err();
        assert_eq!(err.code(), "period_closed");

        let item_line = BillPostingLine {
            bill_line_id: Uuid::from_u128(2),
            description: Some("Stock".into()),
            quantity: Quantity::ONE,
            amount_cents: Cents(10_000),
            tax_amount_cents: Cents::ZERO,
            rated_tax_destination: None,
            debit_account_id: Some(exp),
            item_id: Some(Uuid::from_u128(99)),
            disposition: Some(ItemDisposition::Stock),
            segment: None,
        };
        let cash_err = build_posting_entry(&BillPostingInput {
            bill_number: "BILL-00001",
            vendor_name: "V",
            contact_id: Uuid::from_u128(2),
            issue_date: d(2026, 3, 1),
            ledger_start_date: d(2026, 1, 1),
            accounting_basis: AccountingBasis::Cash,
            tax_cents: Cents::ZERO,
            total_cents: Cents(10_000),
            lines: &[item_line],
            accounts: BillPostingAccounts {
                ap_account_id: Some(ap),
                tax_expense_account_id: None,
            },
        })
        .unwrap_err();
        assert_eq!(cash_err.code(), "inventory_requires_accrual");
    }

    proptest! {
        #[test]
        fn normalized_vendor_invoice_number_is_idempotent_and_alphanumeric(raw in ".*") {
            let norm = normalize_vendor_invoice_number(Some(&raw));
            if let Some(ref s) = norm {
                prop_assert!(!s.is_empty());
                prop_assert!(s.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit()));
                prop_assert!(!s.starts_with('0'));
                prop_assert_eq!(normalize_vendor_invoice_number(Some(s)), norm.clone());
            }
        }

        #[test]
        fn posting_entry_always_balances_for_arbitrary_positive_lines(
            amounts in prop::collection::vec(1i64..1_000_000_000i64, 1..8),
            rates in prop::collection::vec(prop::option::of(0i32..30_000i32), 1..8),
            header_tax in 0i64..100_000i64,
        ) {
            let n = amounts.len().min(rates.len());
            let calc_inputs: Vec<BillLineCalcInput> = (0..n)
                .map(|i| BillLineCalcInput {
                    quantity: Quantity::ONE,
                    unit_price: Cents(amounts[i]),
                    tax_rate_millipercent: rates[i],
                    existing_tax_amount: Cents::ZERO,
                })
                .collect();
            let totals = calculate_totals(&calc_inputs, Cents(header_tax), Cents::ZERO, BillStatus::Posted).unwrap();

            let ap = Uuid::from_u128(10);
            let tax_exp = Uuid::from_u128(11);
            let input_tax = Uuid::from_u128(12);
            let exp = Uuid::from_u128(13);

            let posting_lines: Vec<BillPostingLine> = (0..n)
                .map(|i| BillPostingLine {
                    bill_line_id: Uuid::from_u128(100 + i as u128),
                    description: Some(format!("Line {i}")),
                    quantity: Quantity::ONE,
                    amount_cents: totals.lines[i].amount,
                    tax_amount_cents: totals.lines[i].tax_amount,
                    rated_tax_destination: rates[i].map(|_| {
                        if i % 2 == 0 {
                            TaxAccountDestination::Account(input_tax)
                        } else {
                            TaxAccountDestination::NonRecoverablePurchaseTax
                        }
                    }),
                    debit_account_id: Some(exp),
                    item_id: None,
                    disposition: None,
                    segment: None,
                })
                .collect();

            let built = build_posting_entry(&BillPostingInput {
                bill_number: "BILL-00001",
                vendor_name: "Vendor",
                contact_id: Uuid::from_u128(1),
                issue_date: d(2026, 3, 1),
                ledger_start_date: d(2026, 1, 1),
                accounting_basis: AccountingBasis::Accrual,
                tax_cents: totals.tax,
                total_cents: totals.total,
                lines: &posting_lines,
                accounts: BillPostingAccounts {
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
            prop_assert_eq!(credits, totals.total.0);
        }
    }
}
