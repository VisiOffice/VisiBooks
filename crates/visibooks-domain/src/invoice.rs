//! Pure customer invoice rules: status, exact decimal quantities, field
//! normalization, line-default resolution (combining service defaults and
//! invoice-level `default_tax_rate_id`), and the single totals calculator.
//!
//! No I/O, no clock, no database.
//!
//! ## Single tax path
//!
//! Legacy Rails carried three overlapping tax paths (per-line rates with
//! integer truncation, invoice-level `tax_rate_bps` with float rounding on
//! `subtotal - discount`, and an unchecked client-sent `tax_cents`).
//! VisiBooks replaces all three with ONE path:
//!
//! - Every line's effective tax rate is resolved from `line.tax_rate_id` ->
//!   `service.default_tax_rate_id` -> `invoice.default_tax_rate_id`.
//! - Line amount is `round_half_up(quantity * unit_price_cents)` using exact
//!   integer arithmetic (no floats).
//! - Line tax is computed via [`crate::tax_rate::calculate_tax`] (round half
//!   up, exact integer arithmetic).
//! - `subtotal = sum(line.amount)`, `tax = sum(line.tax_amount)`,
//!   `total = subtotal - discount + tax`, and
//!   `balance_due = 0` when void else `total - amount_paid`.

use std::fmt;
use std::str::FromStr;

use chrono::NaiveDate;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use thiserror::Error;
use uuid::Uuid;

use crate::Cents;
use crate::account::ParseEnumError;
use crate::ledger::Side;
use crate::service::{InvoiceLineOverrides, ServiceLineDefaults, resolve_invoice_line_defaults};
use crate::tax_rate::{self, TaxCalculationError};

pub const MAX_INVOICE_NUMBER_CHARS: usize = 100;
pub const MAX_NOTES_CHARS: usize = 10_000;
pub const MAX_DESCRIPTION_CHARS: usize = 2_000;
pub const MAX_EXTERNAL_CHARS: usize = 200;
pub const DEFAULT_CURRENCY: &str = "USD";
pub const DEFAULT_INVOICE_PREFIX: &str = "INV-";
pub const DEFAULT_CREDIT_NOTE_PREFIX: &str = "CN-";
pub const MAX_SEQUENCE_PREFIX_CHARS: usize = 32;
pub const INVOICE_NUMBER_PAD_WIDTH: usize = 5;

/// Fixed-point scale for [`Quantity`] (4 decimal places, matching Postgres `numeric(12, 4)`).
pub const QUANTITY_SCALE: i64 = 10_000;

/// Maximum representable [`Quantity`] in ten-thousandths (`99_999_999.9999`, matching `numeric(12, 4)`).
pub const MAX_QUANTITY_SCALED: i64 = 999_999_999_999;

/// Lifecycle state of a customer invoice.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InvoiceStatus {
    #[default]
    Draft,
    Posted,
    Void,
}

impl InvoiceStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            InvoiceStatus::Draft => "draft",
            InvoiceStatus::Posted => "posted",
            InvoiceStatus::Void => "void",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "draft" => InvoiceStatus::Draft,
            "posted" => InvoiceStatus::Posted,
            "void" => InvoiceStatus::Void,
            _ => return None,
        })
    }

    /// Maps the legacy Rails `books_invoices.status` integer enum (`0 = draft`,
    /// `1 = posted`, `2 = void`).
    pub fn from_rails_enum(raw: i32) -> Option<Self> {
        Some(match raw {
            0 => InvoiceStatus::Draft,
            1 => InvoiceStatus::Posted,
            2 => InvoiceStatus::Void,
            _ => return None,
        })
    }

    pub const fn is_draft(self) -> bool {
        matches!(self, InvoiceStatus::Draft)
    }
}

impl fmt::Display for InvoiceStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for InvoiceStatus {
    type Err = ParseEnumError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| ParseEnumError {
            kind: "invoice_status",
            value: s.to_owned(),
        })
    }
}

/// Strictly positive decimal quantity with up to 4 decimal places, stored as
/// exact ten-thousandths (`1` = `10_000`, `1.25` = `12_500`, `0.0001` = `1`).
///
/// Matches Postgres `numeric(12, 4) CHECK (quantity > 0)` without floating
/// point anywhere.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Quantity(i64);

impl Quantity {
    pub const ONE: Quantity = Quantity(QUANTITY_SCALE);

    /// Constructs a quantity from ten-thousandths, requiring `1..=MAX_QUANTITY_SCALED`.
    pub fn from_scaled(scaled: i64) -> Option<Self> {
        if (1..=MAX_QUANTITY_SCALED).contains(&scaled) {
            Some(Quantity(scaled))
        } else {
            None
        }
    }

    /// Underlying value in ten-thousandths (`1.0000` -> `10_000`).
    pub const fn scaled(self) -> i64 {
        self.0
    }
}

impl Default for Quantity {
    fn default() -> Self {
        Quantity::ONE
    }
}

impl fmt::Display for Quantity {
    /// Formats without unnecessary trailing zeros (`10_000` -> `"1"`,
    /// `25_000` -> `"2.5"`, `12_500` -> `"1.25"`, `1` -> `"0.0001"`).
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let whole = self.0 / QUANTITY_SCALE;
        let frac = self.0 % QUANTITY_SCALE;
        if frac == 0 {
            return write!(f, "{whole}");
        }
        let digits = format!("{frac:04}");
        write!(f, "{whole}.{}", digits.trim_end_matches('0'))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("invalid quantity {0:?} (expected a positive decimal string with at most 4 decimals, like \"1\" or \"2.5\")")]
pub struct ParseQuantityError(pub String);

impl FromStr for Quantity {
    type Err = ParseQuantityError;

    /// Parses `"1"`, `"2.5"`, `"0.25"`, `".5"`, `"1.2500"`. Rejects zero,
    /// negatives, signs, non-digits, more than 4 decimal places, and values
    /// exceeding `99_999_999.9999`.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let err = || ParseQuantityError(s.to_owned());
        let t = s.trim();
        if t.is_empty() {
            return Err(err());
        }
        let (whole, frac) = match t.split_once('.') {
            Some((w, f)) => (w, f),
            None => (t, ""),
        };
        if whole.is_empty() && frac.is_empty() {
            return Err(err());
        }
        if !whole.bytes().all(|b| b.is_ascii_digit()) || !frac.bytes().all(|b| b.is_ascii_digit()) || frac.len() > 4 {
            return Err(err());
        }
        let w: i64 = if whole.is_empty() {
            0
        } else {
            whole.parse().map_err(|_| err())?
        };
        let f: i64 = match frac.len() {
            0 => 0,
            1 => frac.parse::<i64>().map_err(|_| err())? * 1_000,
            2 => frac.parse::<i64>().map_err(|_| err())? * 100,
            3 => frac.parse::<i64>().map_err(|_| err())? * 10,
            4 => frac.parse::<i64>().map_err(|_| err())?,
            _ => unreachable!(),
        };
        let scaled = w
            .checked_mul(QUANTITY_SCALE)
            .and_then(|v| v.checked_add(f))
            .ok_or_else(err)?;
        Quantity::from_scaled(scaled).ok_or_else(err)
    }
}

impl Serialize for Quantity {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for Quantity {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        raw.parse::<Quantity>().map_err(serde::de::Error::custom)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum InvoiceValidationError {
    #[error("description must be 1-{MAX_DESCRIPTION_CHARS} characters")]
    InvalidDescription,
    #[error("{field} must be at most {max_chars} characters")]
    FieldTooLong { field: &'static str, max_chars: usize },
    #[error("currency must be a 3-letter ISO code (e.g. USD)")]
    InvalidCurrency,
    #[error("discount_cents must be zero or positive")]
    NegativeDiscount,
    #[error("position must be zero or positive")]
    NegativePosition,
    #[error("tax_rate_millipercent_snapshot must be non-negative")]
    NegativeTaxRateSnapshot,
    #[error(transparent)]
    InvalidQuantity(#[from] ParseQuantityError),
}

/// Trims and validates a required line description.
pub fn normalize_description(raw: &str) -> Result<&str, InvoiceValidationError> {
    let trimmed = raw.trim();
    let len = trimmed.chars().count();
    if len == 0 || len > MAX_DESCRIPTION_CHARS {
        return Err(InvoiceValidationError::InvalidDescription);
    }
    Ok(trimmed)
}

/// Trims an optional text field, turning blank/whitespace strings into `None`,
/// and enforces a character length limit.
pub fn normalize_optional_text(
    raw: Option<&str>,
    field: &'static str,
    max_chars: usize,
) -> Result<Option<String>, InvoiceValidationError> {
    let Some(trimmed) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    if trimmed.chars().count() > max_chars {
        return Err(InvoiceValidationError::FieldTooLong { field, max_chars });
    }
    Ok(Some(trimmed.to_owned()))
}

/// Normalizes an optional currency code to 3 uppercase ASCII letters,
/// defaulting to [`DEFAULT_CURRENCY`] (`"USD"`) when omitted.
pub fn normalize_currency(raw: Option<&str>) -> Result<String, InvoiceValidationError> {
    let Some(s) = raw else {
        return Ok(DEFAULT_CURRENCY.to_owned());
    };
    let upper = s.trim().to_ascii_uppercase();
    if upper.len() != 3 || !upper.bytes().all(|b| b.is_ascii_uppercase()) {
        return Err(InvoiceValidationError::InvalidCurrency);
    }
    Ok(upper)
}

/// Validates that `discount` is non-negative.
pub fn validate_discount(discount: Cents) -> Result<Cents, InvoiceValidationError> {
    if discount.is_negative() {
        return Err(InvoiceValidationError::NegativeDiscount);
    }
    Ok(discount)
}

/// Validates that a line `position` is non-negative.
pub fn validate_position(position: i32) -> Result<i32, InvoiceValidationError> {
    if position < 0 {
        return Err(InvoiceValidationError::NegativePosition);
    }
    Ok(position)
}

/// Validates an optional snapshotted tax rate in thousandths of a percent.
/// Allows `None`, `0`, standard rates (`8875` = 8.875%), and rates `> 100_000`
/// (external systems may model surcharges as high rates); refuses negatives.
pub fn validate_tax_rate_snapshot(rate_millipercent: Option<i32>) -> Result<Option<i32>, InvoiceValidationError> {
    if let Some(rate) = rate_millipercent
        && rate < 0
    {
        return Err(InvoiceValidationError::NegativeTaxRateSnapshot);
    }
    Ok(rate_millipercent)
}

/// Formats an optional millipercent rate snapshot as a human-readable label
/// (`None` -> `None`, `10_000` -> `"10%"`, `7500` -> `"7.5%"`, `8875` -> `"8.875%"`).
pub fn format_tax_rate_label(rate_millipercent: Option<i32>) -> Option<String> {
    tax_rate::format_optional_rate_label(rate_millipercent)
}

/// Resolved unit price, revenue account, and tax rate for an invoice line after
/// applying service defaults and the invoice-level `default_tax_rate_id`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ResolvedLineFields {
    pub unit_price: Option<Cents>,
    pub revenue_account_id: Option<Uuid>,
    pub tax_rate_id: Option<Uuid>,
}

/// Resolves an invoice line's unit price, revenue account, and tax rate.
///
/// Precedence:
/// 1. Explicit value on the line (`InvoiceLineOverrides`).
/// 2. Referenced catalog service's default (`ServiceLineDefaults`, via
///    [`resolve_invoice_line_defaults`]).
/// 3. For `tax_rate_id` only: invoice-level `default_tax_rate_id`.
pub fn resolve_line_fields(
    line: InvoiceLineOverrides,
    service: Option<&ServiceLineDefaults>,
    invoice_default_tax_rate_id: Option<Uuid>,
) -> ResolvedLineFields {
    let from_service = resolve_invoice_line_defaults(line, service);
    ResolvedLineFields {
        unit_price: from_service.unit_price,
        revenue_account_id: from_service.revenue_account_id,
        tax_rate_id: from_service.tax_rate_id.or(invoice_default_tax_rate_id),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum InvoiceCalculationError {
    #[error("discount_cents must be zero or positive")]
    NegativeDiscount,
    #[error("amount_paid_cents must be zero or positive")]
    NegativeAmountPaid,
    #[error("tax calculation failed: {0}")]
    Tax(#[from] TaxCalculationError),
    #[error("invoice calculation overflowed Cents range")]
    Overflow,
}

/// Input for a single line passed to [`calculate_totals`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvoiceLineCalcInput {
    pub quantity: Quantity,
    pub unit_price: Cents,
    /// Effective per-line tax rate in thousandths of a percent
    /// (`rate_millipercent`), after resolving line -> service -> invoice
    /// default tax rate. `None` means no tax rate is applied (`tax_amount = 0`).
    pub tax_rate_millipercent: Option<i32>,
}

/// Computed monetary outputs for one line returned by [`calculate_totals`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ComputedInvoiceLine {
    pub amount: Cents,
    pub tax_amount: Cents,
}

/// Complete computed totals for an invoice returned by [`calculate_totals`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComputedInvoiceTotals {
    pub lines: Vec<ComputedInvoiceLine>,
    pub subtotal: Cents,
    pub discount: Cents,
    pub tax: Cents,
    pub total: Cents,
    pub amount_paid: Cents,
    pub balance_due: Cents,
}

/// Computes a single line's amount as `round_half_up(quantity * unit_price)`
/// using exact `i128` arithmetic (half away from zero for negative unit prices,
/// preserving `amount(q, -p) == -amount(q, p)`).
pub fn calculate_line_amount(quantity: Quantity, unit_price: Cents) -> Result<Cents, InvoiceCalculationError> {
    if unit_price.is_zero() {
        return Ok(Cents::ZERO);
    }
    let abs_price = i128::from(unit_price.0).abs();
    let prod = i128::from(quantity.scaled()) * abs_price;
    let half = i128::from(QUANTITY_SCALE) / 2;
    let rounded = (prod + half) / i128::from(QUANTITY_SCALE);
    let signed = if unit_price.0 < 0 { -rounded } else { rounded };
    let cents = i64::try_from(signed).map_err(|_| InvoiceCalculationError::Overflow)?;
    Ok(Cents(cents))
}

/// The single pure domain totals calculator for customer invoices.
///
/// Rules:
/// - Line amount = `round_half_up(quantity * unit_price)` (exact decimal math).
/// - Line tax = [`tax_rate::calculate_tax`] on the rounded line amount when a
///   per-line rate is present, else `0`.
/// - `subtotal = sum(line.amount)`.
/// - `tax = sum(line.tax_amount)` (ONE tax path: per-line rates only).
/// - `total = subtotal - discount + tax`.
/// - `balance_due = 0` when `status == InvoiceStatus::Void`, else
///   `total - amount_paid`.
pub fn calculate_totals(
    lines: &[InvoiceLineCalcInput],
    discount: Cents,
    amount_paid: Cents,
    status: InvoiceStatus,
) -> Result<ComputedInvoiceTotals, InvoiceCalculationError> {
    if discount.is_negative() {
        return Err(InvoiceCalculationError::NegativeDiscount);
    }
    if amount_paid.is_negative() {
        return Err(InvoiceCalculationError::NegativeAmountPaid);
    }

    let mut computed_lines = Vec::with_capacity(lines.len());
    let mut subtotal = Cents::ZERO;
    let mut tax = Cents::ZERO;

    for line in lines {
        let amount = calculate_line_amount(line.quantity, line.unit_price)?;
        let tax_amount = match line.tax_rate_millipercent {
            Some(rate) => tax_rate::calculate_tax(amount, rate)?,
            None => Cents::ZERO,
        };
        subtotal = subtotal.checked_add(amount).ok_or(InvoiceCalculationError::Overflow)?;
        tax = tax.checked_add(tax_amount).ok_or(InvoiceCalculationError::Overflow)?;
        computed_lines.push(ComputedInvoiceLine { amount, tax_amount });
    }

    let total = subtotal
        .checked_sub(discount)
        .and_then(|v| v.checked_add(tax))
        .ok_or(InvoiceCalculationError::Overflow)?;

    let balance_due = match status {
        InvoiceStatus::Void => Cents::ZERO,
        InvoiceStatus::Draft | InvoiceStatus::Posted => total
            .checked_sub(amount_paid)
            .ok_or(InvoiceCalculationError::Overflow)?,
    };

    Ok(ComputedInvoiceTotals {
        lines: computed_lines,
        subtotal,
        discount,
        tax,
        total,
        amount_paid,
        balance_due,
    })
}

/// Errors produced when validating or building the posting journal entry for a
/// customer invoice.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum InvoicePostingError {
    #[error("invoice must have at least one line to post")]
    EmptyInvoice,
    #[error("accounts receivable account is not configured in company settings")]
    MissingArAccount,
    #[error("default revenue account is not configured in company settings")]
    MissingDefaultRevenueAccount,
    #[error("tax payable account is not configured in company settings")]
    MissingTaxPayableAccount,
    #[error("sales discounts account is not configured in company settings")]
    MissingSalesDiscountsAccount,
    #[error("discount_cents must be zero or positive")]
    NegativeDiscount,
    #[error("invoice total cannot be negative; issue a credit note instead")]
    NegativeTotal,
    #[error("invoice produces no non-zero journal lines to post")]
    ZeroEntry,
    #[error("invoice posting entry does not balance (debits={debits}, credits={credits})")]
    UnbalancedEntry { debits: Cents, credits: Cents },
    #[error("invoice sequence prefix or next number is invalid")]
    InvalidSequence,
    #[error("invoice posting calculation overflowed Cents range")]
    Overflow,
}

impl InvoicePostingError {
    /// Stable error code returned by commands when invoice posting refuses.
    pub const fn code(&self) -> &'static str {
        match self {
            InvoicePostingError::EmptyInvoice => "invoice_has_no_lines",
            InvoicePostingError::MissingArAccount => "ar_account_not_configured",
            InvoicePostingError::MissingDefaultRevenueAccount => "default_revenue_account_not_configured",
            InvoicePostingError::MissingTaxPayableAccount => "tax_payable_account_not_configured",
            InvoicePostingError::MissingSalesDiscountsAccount => "sales_discounts_account_not_configured",
            InvoicePostingError::NegativeDiscount => "negative_discount",
            InvoicePostingError::NegativeTotal => "negative_invoice_total",
            InvoicePostingError::ZeroEntry => "invoice_entry_empty",
            InvoicePostingError::UnbalancedEntry { .. } => "unbalanced_invoice_entry",
            InvoicePostingError::InvalidSequence => "invalid_invoice_sequence",
            InvoicePostingError::Overflow => "amount_overflow",
        }
    }
}

/// Formats a sequential invoice number as `<prefix><zero-padded 5-digit number>`
/// (e.g. `("INV-", 1)` -> `"INV-00001"`, `("INV-", 123456)` -> `"INV-123456"`).
pub fn format_invoice_number(prefix: &str, number: i32) -> Result<String, InvoicePostingError> {
    let trimmed = prefix.trim();
    let len = trimmed.chars().count();
    if len == 0 || len > MAX_SEQUENCE_PREFIX_CHARS || number <= 0 {
        return Err(InvoicePostingError::InvalidSequence);
    }
    Ok(format!("{trimmed}{number:0width$}", width = INVOICE_NUMBER_PAD_WIDTH))
}

/// Computes the effective journal entry date for posting an invoice:
/// `issue_date`, or `ledger_start_date` when the invoice predates the ledger
/// start (so the invoice keeps its historical `issue_date` for aging while the
/// ledger entry stays inside the active books window).
pub fn effective_posting_date(issue_date: NaiveDate, ledger_start_date: NaiveDate) -> NaiveDate {
    if issue_date < ledger_start_date {
        ledger_start_date
    } else {
        issue_date
    }
}

/// Company-level posting accounts configured in `company_settings`.
/// No account is ever created on the fly during posting.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct InvoicePostingAccounts {
    pub ar_account_id: Option<Uuid>,
    pub default_revenue_account_id: Option<Uuid>,
    pub tax_payable_account_id: Option<Uuid>,
    pub sales_discounts_account_id: Option<Uuid>,
}

/// One resolved invoice line passed into [`build_posting_entry`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvoicePostingLine {
    pub description: String,
    pub amount_cents: Cents,
    pub tax_amount_cents: Cents,
    /// Explicit tax-collected account from the line's tax rate (resolved via
    /// [`tax_rate::tax_account_for`] on [`tax_rate::TaxSide::Sales`]). `None`
    /// falls back to [`InvoicePostingAccounts::tax_payable_account_id`].
    pub tax_collected_account_id: Option<Uuid>,
    /// Explicit revenue account on the line (or from its service). `None` falls
    /// back to [`InvoicePostingAccounts::default_revenue_account_id`].
    pub revenue_account_id: Option<Uuid>,
    /// Optional `(segment_type_id, segment_id)` carried as a journal line segment.
    pub segment: Option<(Uuid, Uuid)>,
}

/// Inputs to the single pure invoice posting journal-entry builder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvoicePostingInput<'a> {
    pub invoice_number: &'a str,
    pub customer_name: &'a str,
    pub contact_id: Uuid,
    pub issue_date: NaiveDate,
    pub ledger_start_date: NaiveDate,
    pub discount_cents: Cents,
    pub total_cents: Cents,
    /// Fallback invoice-level tax when every line has `tax_amount_cents == 0`
    /// (for externally-sourced invoices whose totals are trusted verbatim).
    pub fallback_tax_cents: Cents,
    pub lines: &'a [InvoicePostingLine],
    pub accounts: InvoicePostingAccounts,
}

/// One balanced journal line produced by [`build_posting_entry`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuiltInvoiceJournalLine {
    pub account_id: Uuid,
    pub side: Side,
    pub amount: Cents,
    pub memo: String,
    pub segments: Vec<(Uuid, Uuid)>,
}

/// Complete journal entry blueprint produced by [`build_posting_entry`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuiltInvoiceEntry {
    pub entry_date: NaiveDate,
    pub memo: String,
    pub contact_id: Uuid,
    pub lines: Vec<BuiltInvoiceJournalLine>,
}

/// The single pure domain function that builds the double-entry journal entry
/// for posting a customer invoice.
///
/// Rules:
/// - Refuses empty invoices, negative discounts, negative totals, and any
///   missing required account from `company_settings` (never creates accounts).
/// - Dated `max(issue_date, ledger_start_date)`.
/// - Memo `"Invoice <number> - <customer>"`, with `contact_id` set.
/// - Cr Revenue grouped by `(revenue_account_id, segment)` in first-seen order
///   (Dr if a group's net amount is negative; zero groups omitted).
/// - Cr Tax Payable (or the tax rate's `collected_account_id`) for line tax
///   (falling back to `fallback_tax_cents` when all line taxes are zero).
/// - Dr Sales Discounts for `discount_cents > 0`.
/// - Dr Accounts Receivable for `total_cents > 0`.
/// - Verifies the resulting entry has at least two strictly positive lines and
///   balances (`total_debits == total_credits`).
pub fn build_posting_entry(input: &InvoicePostingInput<'_>) -> Result<BuiltInvoiceEntry, InvoicePostingError> {
    if input.lines.is_empty() {
        return Err(InvoicePostingError::EmptyInvoice);
    }
    if input.discount_cents.is_negative() {
        return Err(InvoicePostingError::NegativeDiscount);
    }
    if input.total_cents.is_negative() {
        return Err(InvoicePostingError::NegativeTotal);
    }
    let ar_account_id = input
        .accounts
        .ar_account_id
        .ok_or(InvoicePostingError::MissingArAccount)?;

    let number = input.invoice_number.trim();
    let customer = input.customer_name.trim();
    let entry_date = effective_posting_date(input.issue_date, input.ledger_start_date);
    let memo = format!("Invoice {number} - {customer}");

    let mut journal_lines: Vec<BuiltInvoiceJournalLine> = Vec::new();

    // 1. Cr Revenue grouped by (resolved revenue account, optional segment),
    // preserving first-seen order for deterministic output.
    struct RevenueGroup<'a> {
        account_id: Uuid,
        segment: Option<(Uuid, Uuid)>,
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
                .ok_or(InvoicePostingError::MissingDefaultRevenueAccount)?,
        };
        if let Some(group) = rev_groups
            .iter_mut()
            .find(|g| g.account_id == account_id && g.segment == line.segment)
        {
            group.total = group
                .total
                .checked_add(line.amount_cents)
                .ok_or(InvoicePostingError::Overflow)?;
            group.count += 1;
        } else {
            rev_groups.push(RevenueGroup {
                account_id,
                segment: line.segment,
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
            (Side::Credit, group.total)
        } else {
            let neg = group.total.0.checked_neg().ok_or(InvoicePostingError::Overflow)?;
            (Side::Debit, Cents(neg))
        };
        let line_memo = if group.count == 1 {
            if group.first_description.is_empty() {
                "Invoice line".to_owned()
            } else {
                group.first_description.to_owned()
            }
        } else {
            format!("{} line items", group.count)
        };
        let segments = group.segment.into_iter().collect();
        journal_lines.push(BuiltInvoiceJournalLine {
            account_id: group.account_id,
            side,
            amount,
            memo: line_memo,
            segments,
        });
    }

    // 2. Cr Tax Payable (grouped by resolved tax account in first-seen order).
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
                .ok_or(InvoicePostingError::MissingTaxPayableAccount)?,
        };
        if let Some((_, sum)) = tax_groups.iter_mut().find(|(id, _)| *id == tax_account_id) {
            *sum = sum
                .checked_add(line.tax_amount_cents)
                .ok_or(InvoicePostingError::Overflow)?;
        } else {
            tax_groups.push((tax_account_id, line.tax_amount_cents));
        }
    }

    if !any_line_tax && !input.fallback_tax_cents.is_zero() {
        let tax_account_id = input
            .accounts
            .tax_payable_account_id
            .ok_or(InvoicePostingError::MissingTaxPayableAccount)?;
        tax_groups.push((tax_account_id, input.fallback_tax_cents));
    }

    for (tax_account_id, tax_sum) in tax_groups {
        if tax_sum.is_zero() {
            continue;
        }
        let (side, amount) = if tax_sum.is_positive() {
            (Side::Credit, tax_sum)
        } else {
            let neg = tax_sum.0.checked_neg().ok_or(InvoicePostingError::Overflow)?;
            (Side::Debit, Cents(neg))
        };
        journal_lines.push(BuiltInvoiceJournalLine {
            account_id: tax_account_id,
            side,
            amount,
            memo: format!("Tax on Invoice {number}"),
            segments: Vec::new(),
        });
    }

    // 3. Dr Sales Discounts when discount_cents > 0.
    if input.discount_cents.is_positive() {
        let discount_account_id = input
            .accounts
            .sales_discounts_account_id
            .ok_or(InvoicePostingError::MissingSalesDiscountsAccount)?;
        journal_lines.push(BuiltInvoiceJournalLine {
            account_id: discount_account_id,
            side: Side::Debit,
            amount: input.discount_cents,
            memo: format!("Discount on Invoice {number}"),
            segments: Vec::new(),
        });
    }

    // 4. Dr Accounts Receivable for total_cents > 0.
    if input.total_cents.is_positive() {
        journal_lines.push(BuiltInvoiceJournalLine {
            account_id: ar_account_id,
            side: Side::Debit,
            amount: input.total_cents,
            memo: format!("Invoice {number}"),
            segments: Vec::new(),
        });
    }

    let mut debits = Cents::ZERO;
    let mut credits = Cents::ZERO;
    for l in &journal_lines {
        match l.side {
            Side::Debit => {
                debits = debits.checked_add(l.amount).ok_or(InvoicePostingError::Overflow)?;
            }
            Side::Credit => {
                credits = credits.checked_add(l.amount).ok_or(InvoicePostingError::Overflow)?;
            }
        }
    }

    if journal_lines.len() < 2 || debits.is_zero() {
        return Err(InvoicePostingError::ZeroEntry);
    }
    if debits != credits {
        return Err(InvoicePostingError::UnbalancedEntry { debits, credits });
    }

    Ok(BuiltInvoiceEntry {
        entry_date,
        memo,
        contact_id: input.contact_id,
        lines: journal_lines,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn status_parsing_and_rails_enum() {
        for (s, raw, expected) in [
            ("draft", 0, InvoiceStatus::Draft),
            ("posted", 1, InvoiceStatus::Posted),
            ("void", 2, InvoiceStatus::Void),
        ] {
            assert_eq!(InvoiceStatus::parse(s), Some(expected));
            assert_eq!(s.parse::<InvoiceStatus>().unwrap(), expected);
            assert_eq!(InvoiceStatus::from_rails_enum(raw), Some(expected));
            assert_eq!(expected.as_str(), s);
            assert_eq!(expected.to_string(), s);
        }
        assert_eq!(InvoiceStatus::parse("open"), None);
        assert_eq!(InvoiceStatus::from_rails_enum(3), None);
        assert!(InvoiceStatus::Draft.is_draft());
        assert!(!InvoiceStatus::Posted.is_draft());
        assert!(!InvoiceStatus::Void.is_draft());
    }

    #[test]
    fn quantity_parses_exact_decimals_and_refuses_invalid() {
        assert_eq!("1".parse::<Quantity>().unwrap(), Quantity::ONE);
        assert_eq!("1.0000".parse::<Quantity>().unwrap().to_string(), "1");
        assert_eq!("2.5".parse::<Quantity>().unwrap().scaled(), 25_000);
        assert_eq!("2.500".parse::<Quantity>().unwrap().to_string(), "2.5");
        assert_eq!(".25".parse::<Quantity>().unwrap().to_string(), "0.25");
        assert_eq!("0.0001".parse::<Quantity>().unwrap().scaled(), 1);
        assert_eq!("0.0001".parse::<Quantity>().unwrap().to_string(), "0.0001");
        assert_eq!(
            "99999999.9999".parse::<Quantity>().unwrap().scaled(),
            MAX_QUANTITY_SCALED
        );

        // Refused inputs: zero, negative, sign, too many decimals, overflow, garbage.
        for bad in [
            "",
            "   ",
            "0",
            "0.0000",
            "-1",
            "+1",
            "1.23456",
            "100000000",
            "abc",
            ".",
            "1.2.3",
        ] {
            assert!(bad.parse::<Quantity>().is_err(), "expected {bad:?} to fail");
        }
    }

    #[test]
    fn line_amount_rounds_half_up_and_preserves_sign_symmetry() {
        // Exact integers.
        assert_eq!(
            calculate_line_amount("2".parse().unwrap(), Cents(15_000)),
            Ok(Cents(30_000))
        );
        // Fractional quantity, exact half -> rounds up (half away from zero).
        assert_eq!(calculate_line_amount("1.5".parse().unwrap(), Cents(1)), Ok(Cents(2)));
        assert_eq!(calculate_line_amount("0.5".parse().unwrap(), Cents(3)), Ok(Cents(2)));
        assert_eq!(calculate_line_amount("0.5".parse().unwrap(), Cents(5)), Ok(Cents(3)));
        // Negative unit price (credit line): sign-symmetric half away from zero.
        assert_eq!(calculate_line_amount("0.5".parse().unwrap(), Cents(-3)), Ok(Cents(-2)));
        assert_eq!(calculate_line_amount("1.5".parse().unwrap(), Cents(-1)), Ok(Cents(-2)));
        // Below half rounds down; above half rounds up.
        assert_eq!(
            calculate_line_amount("1.3335".parse().unwrap(), Cents(100)),
            Ok(Cents(133))
        );
        assert_eq!(
            calculate_line_amount("1.335".parse().unwrap(), Cents(100)),
            Ok(Cents(134))
        );
        // Zero unit price.
        assert_eq!(
            calculate_line_amount("3.75".parse().unwrap(), Cents::ZERO),
            Ok(Cents::ZERO)
        );
    }

    #[test]
    fn calculate_totals_single_per_line_tax_path() {
        // Two lines: 2 * $150.00 @ 8.25%, 1 * $50.00 @ no tax, discount $10.00.
        let lines = vec![
            InvoiceLineCalcInput {
                quantity: "2".parse().unwrap(),
                unit_price: Cents(15_000),
                tax_rate_millipercent: Some(8_250),
            },
            InvoiceLineCalcInput {
                quantity: "1".parse().unwrap(),
                unit_price: Cents(5_000),
                tax_rate_millipercent: None,
            },
        ];

        let totals = calculate_totals(&lines, Cents(1_000), Cents::ZERO, InvoiceStatus::Draft).unwrap();
        assert_eq!(totals.lines[0].amount, Cents(30_000));
        assert_eq!(totals.lines[0].tax_amount, Cents(2_475)); // 30000 * 8.25% = 2475
        assert_eq!(totals.lines[1].amount, Cents(5_000));
        assert_eq!(totals.lines[1].tax_amount, Cents::ZERO);
        assert_eq!(totals.subtotal, Cents(35_000));
        assert_eq!(totals.discount, Cents(1_000));
        assert_eq!(totals.tax, Cents(2_475));
        assert_eq!(totals.total, Cents(36_475)); // 35000 - 1000 + 2475
        assert_eq!(totals.amount_paid, Cents::ZERO);
        assert_eq!(totals.balance_due, Cents(36_475));

        // Posted with partial payment.
        let posted = calculate_totals(&lines, Cents(1_000), Cents(10_000), InvoiceStatus::Posted).unwrap();
        assert_eq!(posted.balance_due, Cents(26_475));

        // Void always clears balance_due to 0.
        let voided = calculate_totals(&lines, Cents(1_000), Cents::ZERO, InvoiceStatus::Void).unwrap();
        assert_eq!(voided.total, Cents(36_475));
        assert_eq!(voided.balance_due, Cents::ZERO);
    }

    #[test]
    fn calculate_totals_uses_round_half_up_per_line_tax() {
        // Two $2.00 lines at 8.25%: each line is 16.5c -> rounds half up to 17c (Rails truncated to 16c).
        let lines = vec![
            InvoiceLineCalcInput {
                quantity: Quantity::ONE,
                unit_price: Cents(200),
                tax_rate_millipercent: Some(8_250),
            },
            InvoiceLineCalcInput {
                quantity: Quantity::ONE,
                unit_price: Cents(200),
                tax_rate_millipercent: Some(8_250),
            },
        ];
        let totals = calculate_totals(&lines, Cents::ZERO, Cents::ZERO, InvoiceStatus::Draft).unwrap();
        assert_eq!(totals.lines[0].tax_amount, Cents(17));
        assert_eq!(totals.lines[1].tax_amount, Cents(17));
        assert_eq!(totals.tax, Cents(34));
        assert_eq!(totals.total, Cents(434));
    }

    #[test]
    fn resolve_line_fields_precedence_line_then_service_then_invoice_default() {
        let line_tax = Uuid::from_u128(1);
        let svc_tax = Uuid::from_u128(2);
        let inv_tax = Uuid::from_u128(3);
        let svc_rev = Uuid::from_u128(10);

        let svc_with_tax = ServiceLineDefaults {
            default_unit_price: Some(Cents(12_000)),
            revenue_account_id: Some(svc_rev),
            default_tax_rate_id: Some(svc_tax),
        };
        let svc_no_tax = ServiceLineDefaults {
            default_unit_price: Some(Cents(12_000)),
            revenue_account_id: Some(svc_rev),
            default_tax_rate_id: None,
        };

        // Explicit line tax wins over service and invoice default.
        let r = resolve_line_fields(
            InvoiceLineOverrides {
                unit_price: None,
                revenue_account_id: None,
                tax_rate_id: Some(line_tax),
            },
            Some(&svc_with_tax),
            Some(inv_tax),
        );
        assert_eq!(r.unit_price, Some(Cents(12_000)));
        assert_eq!(r.revenue_account_id, Some(svc_rev));
        assert_eq!(r.tax_rate_id, Some(line_tax));

        // Service default tax wins over invoice default when line omits tax.
        let r = resolve_line_fields(InvoiceLineOverrides::default(), Some(&svc_with_tax), Some(inv_tax));
        assert_eq!(r.tax_rate_id, Some(svc_tax));

        // Invoice default fills in when both line and service omit tax.
        let r = resolve_line_fields(InvoiceLineOverrides::default(), Some(&svc_no_tax), Some(inv_tax));
        assert_eq!(r.tax_rate_id, Some(inv_tax));

        // Invoice default fills in when no service is referenced.
        let r = resolve_line_fields(InvoiceLineOverrides::default(), None, Some(inv_tax));
        assert_eq!(r.tax_rate_id, Some(inv_tax));
    }

    #[test]
    fn tax_rate_snapshot_validation_and_labels_match_rails_spec() {
        // Ported from spec/models/books/invoice_tax_rate_spec.rb.
        assert_eq!(validate_tax_rate_snapshot(None), Ok(None));
        assert_eq!(validate_tax_rate_snapshot(Some(0)), Ok(Some(0)));
        assert_eq!(validate_tax_rate_snapshot(Some(8_875)), Ok(Some(8_875)));
        assert_eq!(validate_tax_rate_snapshot(Some(100_001)), Ok(Some(100_001)));
        assert_eq!(
            validate_tax_rate_snapshot(Some(-1)),
            Err(InvoiceValidationError::NegativeTaxRateSnapshot)
        );

        assert_eq!(format_tax_rate_label(None), None);
        assert_eq!(format_tax_rate_label(Some(10_000)), Some("10%".to_owned()));
        assert_eq!(format_tax_rate_label(Some(8_875)), Some("8.875%".to_owned()));
        assert_eq!(format_tax_rate_label(Some(7_500)), Some("7.5%".to_owned()));
    }

    #[test]
    fn field_normalizers() {
        assert_eq!(normalize_currency(None).unwrap(), "USD");
        assert_eq!(normalize_currency(Some(" cad ")).unwrap(), "CAD");
        assert_eq!(
            normalize_currency(Some("US")),
            Err(InvoiceValidationError::InvalidCurrency)
        );
        assert_eq!(
            normalize_currency(Some("123")),
            Err(InvoiceValidationError::InvalidCurrency)
        );

        assert_eq!(normalize_description("  Consulting  ").unwrap(), "Consulting");
        assert_eq!(
            normalize_description("   "),
            Err(InvoiceValidationError::InvalidDescription)
        );

        assert_eq!(validate_discount(Cents::ZERO), Ok(Cents::ZERO));
        assert_eq!(
            validate_discount(Cents(-1)),
            Err(InvoiceValidationError::NegativeDiscount)
        );
        assert_eq!(validate_position(0), Ok(0));
        assert_eq!(validate_position(-1), Err(InvoiceValidationError::NegativePosition));
    }

    proptest! {
        #[test]
        fn quantity_display_round_trips(scaled in 1i64..=MAX_QUANTITY_SCALED) {
            let q = Quantity::from_scaled(scaled).unwrap();
            let parsed: Quantity = q.to_string().parse().unwrap();
            prop_assert_eq!(parsed, q);
        }

        #[test]
        fn line_amount_is_sign_symmetric_and_within_half_cent(
            scaled in 1i64..=10_000_000i64,
            unit_price in 0i64..=10_000_000_000i64,
        ) {
            let q = Quantity::from_scaled(scaled).unwrap();
            let pos = calculate_line_amount(q, Cents(unit_price)).unwrap();
            let neg = calculate_line_amount(q, Cents(-unit_price)).unwrap();
            prop_assert_eq!(pos, -neg);

            let exact = i128::from(scaled) * i128::from(unit_price);
            let rounded = i128::from(pos.0) * i128::from(QUANTITY_SCALE);
            let diff = rounded - exact;
            prop_assert!(diff > -5_000 && diff <= 5_000);
        }

        #[test]
        fn totals_accounting_identity_always_holds(
            raw_lines in prop::collection::vec(
                (1i64..=1_000_000i64, -1_000_000i64..=1_000_000i64, prop::option::of(0i32..=25_000i32)),
                0..10
            ),
            discount in 0i64..=500_000i64,
            paid in 0i64..=500_000i64,
            status_idx in 0u8..3,
        ) {
            let lines: Vec<InvoiceLineCalcInput> = raw_lines
                .into_iter()
                .map(|(q, p, r)| InvoiceLineCalcInput {
                    quantity: Quantity::from_scaled(q).unwrap(),
                    unit_price: Cents(p),
                    tax_rate_millipercent: r,
                })
                .collect();
            let status = match status_idx {
                0 => InvoiceStatus::Draft,
                1 => InvoiceStatus::Posted,
                _ => InvoiceStatus::Void,
            };
            let totals = calculate_totals(&lines, Cents(discount), Cents(paid), status).unwrap();

            let sum_amounts: Cents = totals.lines.iter().map(|l| l.amount).sum();
            let sum_tax: Cents = totals.lines.iter().map(|l| l.tax_amount).sum();
            prop_assert_eq!(totals.subtotal, sum_amounts);
            prop_assert_eq!(totals.tax, sum_tax);
            prop_assert_eq!(totals.total, totals.subtotal - totals.discount + totals.tax);
            match status {
                InvoiceStatus::Void => prop_assert_eq!(totals.balance_due, Cents::ZERO),
                InvoiceStatus::Draft | InvoiceStatus::Posted => {
                    prop_assert_eq!(totals.balance_due, totals.total - totals.amount_paid);
                }
            }
        }

        #[test]
        fn build_posting_entry_always_balances_for_valid_invoices(
            raw_lines in prop::collection::vec(
                (
                    1i64..=100_000i64,
                    0i64..=100_000i64,
                    prop::option::of(0i32..=15_000i32),
                    0u8..3,
                    0u8..3,
                ),
                1..8
            ),
            discount_share_pct in 0i64..=50i64,
        ) {
            let ar = Uuid::from_u128(100);
            let def_rev = Uuid::from_u128(200);
            let rev_a = Uuid::from_u128(201);
            let rev_b = Uuid::from_u128(202);
            let tax_pay = Uuid::from_u128(300);
            let disc_acct = Uuid::from_u128(400);
            let seg_type = Uuid::from_u128(500);
            let seg_a = Uuid::from_u128(501);
            let seg_b = Uuid::from_u128(502);
            let contact = Uuid::from_u128(600);

            let calc_inputs: Vec<InvoiceLineCalcInput> = raw_lines
                .iter()
                .map(|&(q, p, r, _, _)| InvoiceLineCalcInput {
                    quantity: Quantity::from_scaled(q).unwrap(),
                    unit_price: Cents(p),
                    tax_rate_millipercent: r,
                })
                .collect();
            let base = calculate_totals(&calc_inputs, Cents::ZERO, Cents::ZERO, InvoiceStatus::Draft).unwrap();
            prop_assume!(base.subtotal.is_positive());

            let discount = Cents((base.subtotal.0 * discount_share_pct) / 100);
            let totals = calculate_totals(&calc_inputs, discount, Cents::ZERO, InvoiceStatus::Posted).unwrap();
            prop_assume!(!totals.total.is_negative());

            let posting_lines: Vec<InvoicePostingLine> = raw_lines
                .iter()
                .zip(totals.lines.iter())
                .enumerate()
                .map(|(i, (&(_, _, _, rev_idx, seg_idx), computed))| {
                    let revenue_account_id = match rev_idx {
                        0 => None,
                        1 => Some(rev_a),
                        _ => Some(rev_b),
                    };
                    let segment = match seg_idx {
                        0 => None,
                        1 => Some((seg_type, seg_a)),
                        _ => Some((seg_type, seg_b)),
                    };
                    InvoicePostingLine {
                        description: format!("Item {i}"),
                        amount_cents: computed.amount,
                        tax_amount_cents: computed.tax_amount,
                        tax_collected_account_id: None,
                        revenue_account_id,
                        segment,
                    }
                })
                .collect();

            let built = build_posting_entry(&InvoicePostingInput {
                invoice_number: "INV-00042",
                customer_name: "Acme Corp",
                contact_id: contact,
                issue_date: NaiveDate::from_ymd_opt(2026, 2, 10).unwrap(),
                ledger_start_date: NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(),
                discount_cents: totals.discount,
                total_cents: totals.total,
                fallback_tax_cents: Cents::ZERO,
                lines: &posting_lines,
                accounts: InvoicePostingAccounts {
                    ar_account_id: Some(ar),
                    default_revenue_account_id: Some(def_rev),
                    tax_payable_account_id: Some(tax_pay),
                    sales_discounts_account_id: Some(disc_acct),
                },
            })
            .unwrap();

            prop_assert!(built.lines.len() >= 2);
            let debits: Cents = built.lines.iter().filter(|l| l.side == Side::Debit).map(|l| l.amount).sum();
            let credits: Cents = built.lines.iter().filter(|l| l.side == Side::Credit).map(|l| l.amount).sum();
            prop_assert_eq!(debits, credits);
            prop_assert!(debits.is_positive());
            prop_assert!(built.lines.iter().all(|l| l.amount.is_positive()));
        }
    }

    #[test]
    fn sequence_formatting_and_effective_posting_date() {
        assert_eq!(format_invoice_number("INV-", 1).unwrap(), "INV-00001");
        assert_eq!(format_invoice_number("INV-", 42).unwrap(), "INV-00042");
        assert_eq!(format_invoice_number("INV-", 99_999).unwrap(), "INV-99999");
        assert_eq!(format_invoice_number("INV-", 100_000).unwrap(), "INV-100000");
        assert_eq!(format_invoice_number("  ACME- ", 7).unwrap(), "ACME-00007");
        assert_eq!(format_invoice_number("", 1), Err(InvoicePostingError::InvalidSequence));
        assert_eq!(
            format_invoice_number("INV-", 0),
            Err(InvoicePostingError::InvalidSequence)
        );
        assert_eq!(
            format_invoice_number("INV-", -5),
            Err(InvoicePostingError::InvalidSequence)
        );

        let start = NaiveDate::from_ymd_opt(2026, 3, 1).unwrap();
        let before = NaiveDate::from_ymd_opt(2025, 12, 19).unwrap();
        let after = NaiveDate::from_ymd_opt(2026, 4, 15).unwrap();
        assert_eq!(effective_posting_date(before, start), start);
        assert_eq!(effective_posting_date(start, start), start);
        assert_eq!(effective_posting_date(after, start), after);
    }

    #[test]
    fn build_posting_entry_groups_revenue_segments_tax_and_discounts() {
        let ar = Uuid::from_u128(1);
        let def_rev = Uuid::from_u128(2);
        let rev_consulting = Uuid::from_u128(3);
        let tax_pay = Uuid::from_u128(4);
        let custom_tax = Uuid::from_u128(5);
        let disc = Uuid::from_u128(6);
        let seg_type = Uuid::from_u128(7);
        let seg_east = Uuid::from_u128(8);
        let seg_west = Uuid::from_u128(9);
        let contact = Uuid::from_u128(10);

        let lines = vec![
            InvoicePostingLine {
                description: "Design A".into(),
                amount_cents: Cents(10_000),
                tax_amount_cents: Cents(825),
                tax_collected_account_id: None,
                revenue_account_id: Some(rev_consulting),
                segment: Some((seg_type, seg_east)),
            },
            InvoicePostingLine {
                description: "Design B".into(),
                amount_cents: Cents(5_000),
                tax_amount_cents: Cents(413),
                tax_collected_account_id: None,
                revenue_account_id: Some(rev_consulting),
                segment: Some((seg_type, seg_east)),
            },
            InvoicePostingLine {
                description: "West retainer".into(),
                amount_cents: Cents(20_000),
                tax_amount_cents: Cents(1_000),
                tax_collected_account_id: Some(custom_tax),
                revenue_account_id: None,
                segment: Some((seg_type, seg_west)),
            },
        ];

        // subtotal = 35_000, tax = 2_238, discount = 1_500 -> total = 35_738
        let built = build_posting_entry(&InvoicePostingInput {
            invoice_number: "INV-00001",
            customer_name: "Acme Corp",
            contact_id: contact,
            issue_date: NaiveDate::from_ymd_opt(2025, 12, 19).unwrap(),
            ledger_start_date: NaiveDate::from_ymd_opt(2026, 3, 1).unwrap(),
            discount_cents: Cents(1_500),
            total_cents: Cents(35_738),
            fallback_tax_cents: Cents::ZERO,
            lines: &lines,
            accounts: InvoicePostingAccounts {
                ar_account_id: Some(ar),
                default_revenue_account_id: Some(def_rev),
                tax_payable_account_id: Some(tax_pay),
                sales_discounts_account_id: Some(disc),
            },
        })
        .unwrap();

        assert_eq!(built.entry_date, NaiveDate::from_ymd_opt(2026, 3, 1).unwrap());
        assert_eq!(built.memo, "Invoice INV-00001 - Acme Corp");
        assert_eq!(built.contact_id, contact);
        assert_eq!(built.lines.len(), 6);

        // Group 1: rev_consulting + seg_east (2 items -> 15_000 Cr)
        assert_eq!(built.lines[0].account_id, rev_consulting);
        assert_eq!(built.lines[0].side, Side::Credit);
        assert_eq!(built.lines[0].amount, Cents(15_000));
        assert_eq!(built.lines[0].memo, "2 line items");
        assert_eq!(built.lines[0].segments, vec![(seg_type, seg_east)]);

        // Group 2: default revenue + seg_west (1 item -> 20_000 Cr)
        assert_eq!(built.lines[1].account_id, def_rev);
        assert_eq!(built.lines[1].side, Side::Credit);
        assert_eq!(built.lines[1].amount, Cents(20_000));
        assert_eq!(built.lines[1].memo, "West retainer");
        assert_eq!(built.lines[1].segments, vec![(seg_type, seg_west)]);

        // Tax Payable (825 + 413 = 1238 Cr)
        assert_eq!(built.lines[2].account_id, tax_pay);
        assert_eq!(built.lines[2].side, Side::Credit);
        assert_eq!(built.lines[2].amount, Cents(1_238));
        assert_eq!(built.lines[2].memo, "Tax on Invoice INV-00001");

        // Custom tax collected account (1000 Cr)
        assert_eq!(built.lines[3].account_id, custom_tax);
        assert_eq!(built.lines[3].side, Side::Credit);
        assert_eq!(built.lines[3].amount, Cents(1_000));

        // Sales Discounts (1500 Dr)
        assert_eq!(built.lines[4].account_id, disc);
        assert_eq!(built.lines[4].side, Side::Debit);
        assert_eq!(built.lines[4].amount, Cents(1_500));
        assert_eq!(built.lines[4].memo, "Discount on Invoice INV-00001");

        // Accounts Receivable (35_738 Dr)
        assert_eq!(built.lines[5].account_id, ar);
        assert_eq!(built.lines[5].side, Side::Debit);
        assert_eq!(built.lines[5].amount, Cents(35_738));
        assert_eq!(built.lines[5].memo, "Invoice INV-00001");
    }

    #[test]
    fn build_posting_entry_refuses_missing_configured_accounts_without_creating() {
        let ar = Uuid::from_u128(1);
        let rev = Uuid::from_u128(2);
        let contact = Uuid::from_u128(10);
        let d = NaiveDate::from_ymd_opt(2026, 1, 15).unwrap();

        let base_line = InvoicePostingLine {
            description: "Service".into(),
            amount_cents: Cents(10_000),
            tax_amount_cents: Cents::ZERO,
            tax_collected_account_id: None,
            revenue_account_id: None,
            segment: None,
        };

        // Missing AR
        assert_eq!(
            build_posting_entry(&InvoicePostingInput {
                invoice_number: "INV-00001",
                customer_name: "Acme",
                contact_id: contact,
                issue_date: d,
                ledger_start_date: d,
                discount_cents: Cents::ZERO,
                total_cents: Cents(10_000),
                fallback_tax_cents: Cents::ZERO,
                lines: std::slice::from_ref(&base_line),
                accounts: InvoicePostingAccounts::default(),
            })
            .unwrap_err(),
            InvoicePostingError::MissingArAccount
        );

        // Missing default revenue when a line has no revenue_account_id
        assert_eq!(
            build_posting_entry(&InvoicePostingInput {
                invoice_number: "INV-00001",
                customer_name: "Acme",
                contact_id: contact,
                issue_date: d,
                ledger_start_date: d,
                discount_cents: Cents::ZERO,
                total_cents: Cents(10_000),
                fallback_tax_cents: Cents::ZERO,
                lines: std::slice::from_ref(&base_line),
                accounts: InvoicePostingAccounts {
                    ar_account_id: Some(ar),
                    ..Default::default()
                },
            })
            .unwrap_err(),
            InvoicePostingError::MissingDefaultRevenueAccount
        );

        // Missing tax payable when tax > 0
        let taxed_line = InvoicePostingLine {
            revenue_account_id: Some(rev),
            tax_amount_cents: Cents(800),
            ..base_line.clone()
        };
        assert_eq!(
            build_posting_entry(&InvoicePostingInput {
                invoice_number: "INV-00001",
                customer_name: "Acme",
                contact_id: contact,
                issue_date: d,
                ledger_start_date: d,
                discount_cents: Cents::ZERO,
                total_cents: Cents(10_800),
                fallback_tax_cents: Cents::ZERO,
                lines: &[taxed_line],
                accounts: InvoicePostingAccounts {
                    ar_account_id: Some(ar),
                    ..Default::default()
                },
            })
            .unwrap_err(),
            InvoicePostingError::MissingTaxPayableAccount
        );

        // Missing sales discounts when discount > 0
        let untaxed_rev_line = InvoicePostingLine {
            revenue_account_id: Some(rev),
            ..base_line.clone()
        };
        assert_eq!(
            build_posting_entry(&InvoicePostingInput {
                invoice_number: "INV-00001",
                customer_name: "Acme",
                contact_id: contact,
                issue_date: d,
                ledger_start_date: d,
                discount_cents: Cents(500),
                total_cents: Cents(9_500),
                fallback_tax_cents: Cents::ZERO,
                lines: &[untaxed_rev_line],
                accounts: InvoicePostingAccounts {
                    ar_account_id: Some(ar),
                    ..Default::default()
                },
            })
            .unwrap_err(),
            InvoicePostingError::MissingSalesDiscountsAccount
        );

        // Empty lines
        assert_eq!(
            build_posting_entry(&InvoicePostingInput {
                invoice_number: "INV-00001",
                customer_name: "Acme",
                contact_id: contact,
                issue_date: d,
                ledger_start_date: d,
                discount_cents: Cents::ZERO,
                total_cents: Cents::ZERO,
                fallback_tax_cents: Cents::ZERO,
                lines: &[],
                accounts: InvoicePostingAccounts {
                    ar_account_id: Some(ar),
                    default_revenue_account_id: Some(rev),
                    ..Default::default()
                },
            })
            .unwrap_err(),
            InvoicePostingError::EmptyInvoice
        );
    }
}
