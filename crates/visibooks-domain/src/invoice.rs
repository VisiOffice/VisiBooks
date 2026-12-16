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

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use thiserror::Error;
use uuid::Uuid;

use crate::Cents;
use crate::account::ParseEnumError;
use crate::service::{InvoiceLineOverrides, ServiceLineDefaults, resolve_invoice_line_defaults};
use crate::tax_rate::{self, TaxCalculationError};

pub const MAX_INVOICE_NUMBER_CHARS: usize = 100;
pub const MAX_NOTES_CHARS: usize = 10_000;
pub const MAX_DESCRIPTION_CHARS: usize = 2_000;
pub const MAX_EXTERNAL_CHARS: usize = 200;
pub const DEFAULT_CURRENCY: &str = "USD";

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
    }
}
