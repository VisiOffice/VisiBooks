//! Pure tax rate rules: millipercent rate math, round-half-up line tax
//! calculation, side/recoverability validation, posting account resolution,
//! and label formatting.
//!
//! No I/O, no clock, no database.
//!
//! ## Unit
//!
//! `rate_millipercent` is the rate in thousandths of a percent: 1% = 1000,
//! 8.25% = 8250, 8.875% = 8875, 100% = 100_000. Three decimals of a percent
//! are needed for real combined sales tax rates (8.875% is common), which basis
//! points cannot represent. Values above 100_000 are allowed because external
//! systems occasionally model flat/high surcharges as rates.
//!
//! Legacy Rails stored the same scale under the misleading column name
//! `rate_bps`, so the importer copies the value unchanged.
//!
//! ## Rounding rule
//!
//! Tax is computed **per line** using exact `i128` integer arithmetic and
//! **rounded half up** (half away from zero for negative amounts, preserving
//! sign symmetry `tax(-amount, rate) == -tax(amount, rate)` so reversals and
//! credit lines cancel identically):
//!
//! ```text
//! abs_tax = (|amount_cents| * rate_millipercent + 50_000) / 100_000
//! ```
//!
//! Exact half-cent remainders (e.g., $2.00 at 8.25% = 16.5 cents) always round
//! up (`17` cents). This eliminates the legacy Rails inconsistency where
//! line-level tax truncated via integer division while document-level tax
//! rounded via floating-point `.round`.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

use crate::Cents;
use crate::account::ParseEnumError;

pub const MAX_NAME_CHARS: usize = 200;
pub const MAX_EXTERNAL_CHARS: usize = 200;

/// Thousandths of a percent per 1% (1% = 1000, 100% = 100_000).
pub const MILLIPERCENT_PER_PERCENT: i32 = 1000;

/// Denominator for millipercent arithmetic (`100% = 100_000`).
pub const MILLIPERCENT_DENOMINATOR: i128 = 100_000;

/// Which side(s) of the books a tax rate may be charged on.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaxRateKind {
    #[default]
    Sales,
    Purchase,
    Both,
}

impl TaxRateKind {
    pub fn as_str(self) -> &'static str {
        match self {
            TaxRateKind::Sales => "sales",
            TaxRateKind::Purchase => "purchase",
            TaxRateKind::Both => "both",
        }
    }

    pub fn parse(s: &str) -> Option<TaxRateKind> {
        Some(match s {
            "sales" => TaxRateKind::Sales,
            "purchase" => TaxRateKind::Purchase,
            "both" => TaxRateKind::Both,
            _ => return None,
        })
    }

    pub fn charged_on_sales(self) -> bool {
        matches!(self, TaxRateKind::Sales | TaxRateKind::Both)
    }

    pub fn charged_on_purchases(self) -> bool {
        matches!(self, TaxRateKind::Purchase | TaxRateKind::Both)
    }

    pub fn applies_to_side(self, side: TaxSide) -> bool {
        match side {
            TaxSide::Sales => self.charged_on_sales(),
            TaxSide::Purchase => self.charged_on_purchases(),
        }
    }

    /// True if two active default tax rates with these kinds would compete for
    /// the same default side slot. A `both` rate claims both the sales and
    /// purchase default slots.
    pub fn default_slots_overlap(self, other: TaxRateKind) -> bool {
        (self.charged_on_sales() && other.charged_on_sales())
            || (self.charged_on_purchases() && other.charged_on_purchases())
    }
}

impl fmt::Display for TaxRateKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for TaxRateKind {
    type Err = ParseEnumError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| ParseEnumError {
            kind: "tax_rate_kind",
            value: s.to_owned(),
        })
    }
}

/// One side of the books when filtering rates or resolving posting accounts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaxSide {
    Sales,
    Purchase,
}

impl TaxSide {
    pub fn as_str(self) -> &'static str {
        match self {
            TaxSide::Sales => "sales",
            TaxSide::Purchase => "purchase",
        }
    }

    pub fn parse(s: &str) -> Option<TaxSide> {
        Some(match s {
            "sales" => TaxSide::Sales,
            "purchase" => TaxSide::Purchase,
            _ => return None,
        })
    }
}

impl fmt::Display for TaxSide {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for TaxSide {
    type Err = ParseEnumError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| ParseEnumError {
            kind: "tax_side",
            value: s.to_owned(),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum TaxRateRuleError {
    #[error("name must be 1-{MAX_NAME_CHARS} characters")]
    InvalidName,
    #[error("{field} must be at most {max_chars} characters")]
    FieldTooLong { field: &'static str, max_chars: usize },
    #[error("rate_millipercent must be non-negative")]
    NegativeRate,
    #[error("recoverable only applies to a rate charged on purchases")]
    RecoverableOnSalesOnly,
    #[error("reclaimable_account_id is required when recoverable is true")]
    ReclaimableAccountRequired,
}

impl TaxRateRuleError {
    pub fn code(&self) -> &'static str {
        match self {
            TaxRateRuleError::InvalidName => "invalid_name",
            TaxRateRuleError::FieldTooLong { .. } => "field_too_long",
            TaxRateRuleError::NegativeRate => "negative_rate",
            TaxRateRuleError::RecoverableOnSalesOnly => "recoverable_on_sales_only",
            TaxRateRuleError::ReclaimableAccountRequired => "reclaimable_account_required",
        }
    }

    /// True when the error is malformed input (mapped to `invalid_input`)
    /// rather than a business rule refusal.
    pub fn is_input_error(&self) -> bool {
        matches!(
            self,
            TaxRateRuleError::InvalidName | TaxRateRuleError::FieldTooLong { .. } | TaxRateRuleError::NegativeRate
        )
    }
}

/// Trims and validates a tax rate's required display name.
pub fn normalize_name(raw: &str) -> Result<&str, TaxRateRuleError> {
    let trimmed = raw.trim();
    let len = trimmed.chars().count();
    if len == 0 || len > MAX_NAME_CHARS {
        return Err(TaxRateRuleError::InvalidName);
    }
    Ok(trimmed)
}

/// Trims an optional text field, converting blanks to `None`, and enforces a
/// character length limit.
pub fn normalize_optional_text(
    raw: Option<&str>,
    field: &'static str,
    max_chars: usize,
) -> Result<Option<String>, TaxRateRuleError> {
    let Some(trimmed) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    if trimmed.chars().count() > max_chars {
        return Err(TaxRateRuleError::FieldTooLong { field, max_chars });
    }
    Ok(Some(trimmed.to_owned()))
}

/// Validates a tax rate in thousandths of a percent (`rate_millipercent >= 0`).
///
/// Rates above `100_000` (100%) are permitted because external systems
/// occasionally represent high fees or surcharges using tax rate fields.
pub fn validate_rate_millipercent(rate_millipercent: i32) -> Result<i32, TaxRateRuleError> {
    if rate_millipercent < 0 {
        return Err(TaxRateRuleError::NegativeRate);
    }
    Ok(rate_millipercent)
}

/// Validates the core invariants of a tax rate: non-negative rate, recoverable
/// only on purchase-capable kinds, and reclaimable account present whenever
/// recoverable is true.
pub fn validate_tax_rate(
    kind: TaxRateKind,
    rate_millipercent: i32,
    recoverable: bool,
    reclaimable_account_id: Option<Uuid>,
) -> Result<(), TaxRateRuleError> {
    validate_rate_millipercent(rate_millipercent)?;
    if recoverable && !kind.charged_on_purchases() {
        return Err(TaxRateRuleError::RecoverableOnSalesOnly);
    }
    if recoverable && reclaimable_account_id.is_none() {
        return Err(TaxRateRuleError::ReclaimableAccountRequired);
    }
    Ok(())
}

/// True when input tax paid under this rate is reclaimable on a tax return
/// (VAT/GST style), as opposed to non-recoverable purchase tax (US sales tax
/// paid on a purchase, which is part of cost/expense).
pub fn is_reclaimable(kind: TaxRateKind, recoverable: bool) -> bool {
    recoverable && kind.charged_on_purchases()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum TaxCalculationError {
    #[error("rate_millipercent must be non-negative")]
    NegativeRate,
    #[error("tax calculation overflowed Cents range")]
    Overflow,
}

/// Computes tax on a single line amount at `rate_millipercent` (thousandths of
/// a percent: 1% = 1000, 8.25% = 8250) using exact integer arithmetic,
/// **rounding half up** (half away from zero for negative amounts so
/// `tax(-a, r) == -tax(a, r)`).
///
/// Examples:
/// - `$1.00` (`Cents(100)`) at `8250` (8.25%) -> `8.25` cents -> `Cents(8)`
/// - `$2.00` (`Cents(200)`) at `8250` (8.25%) -> `16.5` cents -> `Cents(17)` (exact half rounds up)
/// - `$10.00` (`Cents(1000)`) at `8875` (8.875%) -> `88.75` cents -> `Cents(89)`
/// - `-$2.00` (`Cents(-200)`) at `8250` (8.25%) -> `-16.5` cents -> `Cents(-17)`
pub fn calculate_tax(amount: Cents, rate_millipercent: i32) -> Result<Cents, TaxCalculationError> {
    if rate_millipercent < 0 {
        return Err(TaxCalculationError::NegativeRate);
    }
    if amount.0 == 0 || rate_millipercent == 0 {
        return Ok(Cents::ZERO);
    }
    let abs_amount = i128::from(amount.0).abs();
    let num = abs_amount * i128::from(rate_millipercent);
    let rounded = (num + MILLIPERCENT_DENOMINATOR / 2) / MILLIPERCENT_DENOMINATOR;
    let signed = if amount.0 < 0 { -rounded } else { rounded };
    let cents = i64::try_from(signed).map_err(|_| TaxCalculationError::Overflow)?;
    Ok(Cents(cents))
}

/// Sums per-line rounded tax across a sequence of `(line_amount,
/// rate_millipercent)` pairs. Each line is rounded half up individually before
/// summing.
pub fn calculate_lines_tax(lines: &[(Cents, i32)]) -> Result<Cents, TaxCalculationError> {
    let mut total = Cents::ZERO;
    for &(amount, rate_millipercent) in lines {
        let line_tax = calculate_tax(amount, rate_millipercent)?;
        total = total.checked_add(line_tax).ok_or(TaxCalculationError::Overflow)?;
    }
    Ok(total)
}

/// Formats a millipercent rate as a human-readable percentage label without
/// using floating-point arithmetic, keeping up to three decimals and trimming
/// trailing zeros (`10_000` -> `"10%"`, `7_500` -> `"7.5%"`, `8_250` ->
/// `"8.25%"`, `8_875` -> `"8.875%"`, `50` -> `"0.05%"`).
pub fn format_rate_label(rate_millipercent: i32) -> String {
    let sign = if rate_millipercent < 0 { "-" } else { "" };
    let abs = rate_millipercent.unsigned_abs();
    let whole = abs / 1000;
    let frac = abs % 1000;
    if frac == 0 {
        return format!("{sign}{whole}%");
    }
    let digits = format!("{frac:03}");
    format!("{sign}{whole}.{}%", digits.trim_end_matches('0'))
}

/// Formats an optional millipercent rate as a label, returning `None` when
/// absent.
pub fn format_optional_rate_label(rate_millipercent: Option<i32>) -> Option<String> {
    rate_millipercent.map(format_rate_label)
}

/// Minimal tax rate attributes needed to decide which GL account receives tax
/// when posting an invoice, credit note, bill, or debit note.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TaxRateAccounts {
    pub kind: TaxRateKind,
    pub recoverable: bool,
    pub collected_account_id: Option<Uuid>,
    pub reclaimable_account_id: Option<Uuid>,
}

/// Destination GL account decision for posting tax on a sale or purchase.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaxAccountDestination {
    /// Post directly to this account configured on the tax rate
    /// (`collected_account_id` on a sale; `reclaimable_account_id` on a
    /// recoverable purchase).
    Account(Uuid),
    /// Sales tax rate has no explicit `collected_account_id`; fall back to the
    /// company's Tax Payable liability account (`sub_type = tax_payable`).
    DefaultTaxPayable,
    /// Purchase tax is not recoverable (e.g. US sales tax paid on a bill):
    /// capitalize onto the purchased item's account on an inventory line, or
    /// debit the company's Tax Expense account (`account_type = expense`,
    /// `sub_type = tax`) otherwise.
    NonRecoverablePurchaseTax,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum TaxAccountError {
    #[error("tax rate of kind '{kind}' cannot be used on the {side} side")]
    WrongSide { side: TaxSide, kind: TaxRateKind },
    #[error("recoverable tax rate is missing reclaimable_account_id")]
    MissingReclaimableAccount,
}

impl TaxAccountError {
    pub fn code(&self) -> &'static str {
        match self {
            TaxAccountError::WrongSide { .. } => "tax_rate_wrong_side",
            TaxAccountError::MissingReclaimableAccount => "reclaimable_account_required",
        }
    }
}

/// Resolves which account receives tax for `rate` on `side`.
///
/// - On [`TaxSide::Sales`] (invoices and credit notes): refuses `purchase`-only
///   rates; returns `collected_account_id` when set, otherwise
///   [`TaxAccountDestination::DefaultTaxPayable`].
/// - On [`TaxSide::Purchase`] (bills and debit notes): refuses `sales`-only
///   rates; returns `reclaimable_account_id` when the rate is recoverable
///   (VAT/GST), or [`TaxAccountDestination::NonRecoverablePurchaseTax`] when
///   non-recoverable.
pub fn tax_account_for(rate: TaxRateAccounts, side: TaxSide) -> Result<TaxAccountDestination, TaxAccountError> {
    if !rate.kind.applies_to_side(side) {
        return Err(TaxAccountError::WrongSide { side, kind: rate.kind });
    }
    match side {
        TaxSide::Sales => Ok(match rate.collected_account_id {
            Some(id) => TaxAccountDestination::Account(id),
            None => TaxAccountDestination::DefaultTaxPayable,
        }),
        TaxSide::Purchase => {
            if is_reclaimable(rate.kind, rate.recoverable) {
                let id = rate
                    .reclaimable_account_id
                    .ok_or(TaxAccountError::MissingReclaimableAccount)?;
                Ok(TaxAccountDestination::Account(id))
            } else {
                Ok(TaxAccountDestination::NonRecoverablePurchaseTax)
            }
        }
    }
}

/// Convenience wrapper for [`tax_account_for`] on [`TaxSide::Sales`] (invoices
/// and credit notes).
pub fn sales_tax_account(rate: TaxRateAccounts) -> Result<TaxAccountDestination, TaxAccountError> {
    tax_account_for(rate, TaxSide::Sales)
}

/// Convenience wrapper for [`tax_account_for`] on [`TaxSide::Purchase`] (bills
/// and debit notes).
pub fn purchase_tax_account(rate: TaxRateAccounts) -> Result<TaxAccountDestination, TaxAccountError> {
    tax_account_for(rate, TaxSide::Purchase)
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn kind_defaults_parsing_sides_and_default_slot_overlap() {
        assert_eq!(TaxRateKind::default(), TaxRateKind::Sales);

        for (s, expected) in [
            ("sales", TaxRateKind::Sales),
            ("purchase", TaxRateKind::Purchase),
            ("both", TaxRateKind::Both),
        ] {
            assert_eq!(TaxRateKind::parse(s), Some(expected));
            assert_eq!(s.parse::<TaxRateKind>().unwrap(), expected);
            assert_eq!(expected.as_str(), s);
            assert_eq!(expected.to_string(), s);
        }
        assert_eq!(TaxRateKind::parse("vat"), None);
        assert!("vat".parse::<TaxRateKind>().is_err());

        assert!(TaxRateKind::Sales.charged_on_sales());
        assert!(!TaxRateKind::Sales.charged_on_purchases());
        assert!(!TaxRateKind::Purchase.charged_on_sales());
        assert!(TaxRateKind::Purchase.charged_on_purchases());
        assert!(TaxRateKind::Both.charged_on_sales());
        assert!(TaxRateKind::Both.charged_on_purchases());

        // Default slot overlap matrix: sales & purchase are disjoint; both overlaps everything.
        assert!(TaxRateKind::Sales.default_slots_overlap(TaxRateKind::Sales));
        assert!(!TaxRateKind::Sales.default_slots_overlap(TaxRateKind::Purchase));
        assert!(TaxRateKind::Sales.default_slots_overlap(TaxRateKind::Both));
        assert!(!TaxRateKind::Purchase.default_slots_overlap(TaxRateKind::Sales));
        assert!(TaxRateKind::Purchase.default_slots_overlap(TaxRateKind::Purchase));
        assert!(TaxRateKind::Purchase.default_slots_overlap(TaxRateKind::Both));
        assert!(TaxRateKind::Both.default_slots_overlap(TaxRateKind::Sales));
        assert!(TaxRateKind::Both.default_slots_overlap(TaxRateKind::Purchase));
        assert!(TaxRateKind::Both.default_slots_overlap(TaxRateKind::Both));
    }

    #[test]
    fn side_parsing_and_display() {
        assert_eq!(TaxSide::parse("sales"), Some(TaxSide::Sales));
        assert_eq!(TaxSide::parse("purchase"), Some(TaxSide::Purchase));
        assert_eq!(TaxSide::parse("both"), None);
        assert_eq!("sales".parse::<TaxSide>().unwrap(), TaxSide::Sales);
        assert_eq!("purchase".parse::<TaxSide>().unwrap(), TaxSide::Purchase);
        assert!("both".parse::<TaxSide>().is_err());
        assert_eq!(TaxSide::Sales.to_string(), "sales");
        assert_eq!(TaxSide::Purchase.to_string(), "purchase");
    }

    #[test]
    fn validation_rules_cover_recoverable_rate_and_name() {
        let acct = Uuid::from_u128(1);

        // Plain sales rate (non-recoverable) is valid without accounts.
        assert!(validate_tax_rate(TaxRateKind::Sales, 8250, false, None).is_ok());
        assert!(validate_tax_rate(TaxRateKind::Sales, 0, false, None).is_ok());
        // High rate > 100% is accepted (ported from invoice_tax_rate_spec.rb).
        assert!(validate_tax_rate(TaxRateKind::Sales, 100_010, false, None).is_ok());
        // Negative rate is refused.
        assert_eq!(
            validate_tax_rate(TaxRateKind::Sales, -1, false, None),
            Err(TaxRateRuleError::NegativeRate)
        );

        // Recoverable on sales-only is refused.
        assert_eq!(
            validate_tax_rate(TaxRateKind::Sales, 20_000, true, Some(acct)),
            Err(TaxRateRuleError::RecoverableOnSalesOnly)
        );
        assert_eq!(
            validate_tax_rate(TaxRateKind::Sales, 20_000, true, None),
            Err(TaxRateRuleError::RecoverableOnSalesOnly)
        );

        // Recoverable on purchase/both requires reclaimable_account_id.
        assert_eq!(
            validate_tax_rate(TaxRateKind::Purchase, 20_000, true, None),
            Err(TaxRateRuleError::ReclaimableAccountRequired)
        );
        assert_eq!(
            validate_tax_rate(TaxRateKind::Both, 20_000, true, None),
            Err(TaxRateRuleError::ReclaimableAccountRequired)
        );
        assert!(validate_tax_rate(TaxRateKind::Purchase, 20_000, true, Some(acct)).is_ok());
        assert!(validate_tax_rate(TaxRateKind::Both, 20_000, true, Some(acct)).is_ok());

        // Non-recoverable purchase rate (US sales tax) does not require reclaimable account.
        assert!(validate_tax_rate(TaxRateKind::Purchase, 8250, false, None).is_ok());
        assert!(!is_reclaimable(TaxRateKind::Purchase, false));
        assert!(is_reclaimable(TaxRateKind::Purchase, true));
        assert!(is_reclaimable(TaxRateKind::Both, true));
        assert!(!is_reclaimable(TaxRateKind::Sales, true));

        // Name normalization.
        assert_eq!(normalize_name("  Sales Tax  ").unwrap(), "Sales Tax");
        assert_eq!(normalize_name("   "), Err(TaxRateRuleError::InvalidName));
        assert_eq!(
            normalize_name(&"x".repeat(MAX_NAME_CHARS + 1)),
            Err(TaxRateRuleError::InvalidName)
        );
    }

    #[test]
    fn calculate_tax_rounds_half_up_including_rails_truncation_edge_cases() {
        // Zero cases.
        assert_eq!(calculate_tax(Cents(0), 8250), Ok(Cents(0)));
        assert_eq!(calculate_tax(Cents(10_000), 0), Ok(Cents(0)));

        // Below half: rounds down.
        // $1.00 * 8.25% = 8.25 cents -> 8 cents.
        assert_eq!(calculate_tax(Cents(100), 8250), Ok(Cents(8)));
        // $0.01 * 49.99% = 0.4999 cents -> 0 cents.
        assert_eq!(calculate_tax(Cents(1), 49_990), Ok(Cents(0)));
        // $1.00 * 8.49% = 8.49 cents -> 8 cents.
        assert_eq!(calculate_tax(Cents(100), 8490), Ok(Cents(8)));

        // Exact half (0.5 cents): rounds UP!
        // Legacy Rails truncated line tax via integer division (16 and 82) while
        // rounding invoice-level tax (17 and 83). VisiBooks always rounds half up per line.
        // $2.00 * 8.25% = 16.5 cents -> 17 cents (Rails line tax gave 16!).
        assert_eq!(calculate_tax(Cents(200), 8250), Ok(Cents(17)));
        // $10.00 * 8.25% = 82.5 cents -> 83 cents (Rails line tax gave 82!).
        assert_eq!(calculate_tax(Cents(1_000), 8250), Ok(Cents(83)));
        // $0.01 * 50% = 0.5 cents -> 1 cent (Rails line tax gave 0!).
        assert_eq!(calculate_tax(Cents(1), 50_000), Ok(Cents(1)));
        // $0.03 * 50% = 1.5 cents -> 2 cents (half up, not half-to-even!).
        assert_eq!(calculate_tax(Cents(3), 50_000), Ok(Cents(2)));
        // $0.05 * 50% = 2.5 cents -> 3 cents (even-vs-odd tie check: both 1.5 and 2.5 round up).
        assert_eq!(calculate_tax(Cents(5), 50_000), Ok(Cents(3)));
        // $0.01 * 50.01% = 0.5001 cents -> 1 cent.
        assert_eq!(calculate_tax(Cents(1), 50_010), Ok(Cents(1)));

        // High fee rate > 100% (100.01% = 100_010).
        assert_eq!(calculate_tax(Cents(10_000), 100_010), Ok(Cents(10_001)));

        // Three-decimal rates: $10.00 * 8.875% = 88.75 cents -> 89 cents;
        // $2.00 * 8.875% = 17.75 cents -> 18 cents.
        assert_eq!(calculate_tax(Cents(1_000), 8_875), Ok(Cents(89)));
        assert_eq!(calculate_tax(Cents(200), 8_875), Ok(Cents(18)));

        // Negative amounts preserve sign symmetry (half away from zero).
        assert_eq!(calculate_tax(Cents(-200), 8250), Ok(Cents(-17)));
        assert_eq!(calculate_tax(Cents(-1_000), 8250), Ok(Cents(-83)));
        assert_eq!(calculate_tax(Cents(-100), 8250), Ok(Cents(-8)));

        // Per-line rounding sums line taxes rather than rounding only the combined sum:
        // Two $2.00 lines at 8.25% -> 17 + 17 = 34 cents (whereas $4.00 * 8.25% = 33 cents).
        assert_eq!(
            calculate_lines_tax(&[(Cents(200), 8250), (Cents(200), 8250)]),
            Ok(Cents(34))
        );

        // Negative rate is refused.
        assert_eq!(calculate_tax(Cents(100), -1), Err(TaxCalculationError::NegativeRate));
    }

    #[test]
    fn format_rate_label_matches_invoice_tax_rate_spec() {
        assert_eq!(format_optional_rate_label(None), None);
        assert_eq!(format_optional_rate_label(Some(10_000)), Some("10%".to_owned()));
        assert_eq!(format_rate_label(0), "0%");
        assert_eq!(format_rate_label(10_000), "10%");
        assert_eq!(format_rate_label(20_000), "20%");
        assert_eq!(format_rate_label(100_000), "100%");
        assert_eq!(format_rate_label(7500), "7.5%");
        assert_eq!(format_rate_label(8250), "8.25%");
        assert_eq!(format_rate_label(50), "0.05%");
        assert_eq!(format_rate_label(100_010), "100.01%");
        // Three decimals are representable (combined sales tax rates like 8.875%).
        assert_eq!(format_rate_label(8_875), "8.875%");
        assert_eq!(format_rate_label(7), "0.007%");
        assert_eq!(format_rate_label(9_250), "9.25%");
    }

    #[test]
    fn tax_account_resolution_for_sales_and_purchases() {
        let collected = Uuid::from_u128(10);
        let reclaimable = Uuid::from_u128(20);

        // Sales rate with explicit collected account honors it (fixing Rails bug).
        let sales_explicit = TaxRateAccounts {
            kind: TaxRateKind::Sales,
            recoverable: false,
            collected_account_id: Some(collected),
            reclaimable_account_id: None,
        };
        assert_eq!(
            sales_tax_account(sales_explicit),
            Ok(TaxAccountDestination::Account(collected))
        );
        assert_eq!(
            purchase_tax_account(sales_explicit),
            Err(TaxAccountError::WrongSide {
                side: TaxSide::Purchase,
                kind: TaxRateKind::Sales,
            })
        );

        // Sales rate without explicit collected account falls back to default Tax Payable.
        let sales_default = TaxRateAccounts {
            kind: TaxRateKind::Sales,
            recoverable: false,
            collected_account_id: None,
            reclaimable_account_id: None,
        };
        assert_eq!(
            sales_tax_account(sales_default),
            Ok(TaxAccountDestination::DefaultTaxPayable)
        );

        // Recoverable purchase rate routes to reclaimable account; refused on sales.
        let vat_purchase = TaxRateAccounts {
            kind: TaxRateKind::Purchase,
            recoverable: true,
            collected_account_id: None,
            reclaimable_account_id: Some(reclaimable),
        };
        assert_eq!(
            purchase_tax_account(vat_purchase),
            Ok(TaxAccountDestination::Account(reclaimable))
        );
        assert_eq!(
            sales_tax_account(vat_purchase),
            Err(TaxAccountError::WrongSide {
                side: TaxSide::Sales,
                kind: TaxRateKind::Purchase,
            })
        );

        // Non-recoverable purchase rate (US sales tax) routes to non-recoverable purchase tax.
        let us_purchase = TaxRateAccounts {
            kind: TaxRateKind::Purchase,
            recoverable: false,
            collected_account_id: None,
            reclaimable_account_id: None,
        };
        assert_eq!(
            purchase_tax_account(us_purchase),
            Ok(TaxAccountDestination::NonRecoverablePurchaseTax)
        );

        // Dual-sided VAT rate routes sales to collected and purchases to reclaimable.
        let dual_vat = TaxRateAccounts {
            kind: TaxRateKind::Both,
            recoverable: true,
            collected_account_id: Some(collected),
            reclaimable_account_id: Some(reclaimable),
        };
        assert_eq!(
            sales_tax_account(dual_vat),
            Ok(TaxAccountDestination::Account(collected))
        );
        assert_eq!(
            purchase_tax_account(dual_vat),
            Ok(TaxAccountDestination::Account(reclaimable))
        );

        // Defensive check: recoverable without reclaimable_account_id errors.
        let broken = TaxRateAccounts {
            kind: TaxRateKind::Purchase,
            recoverable: true,
            collected_account_id: None,
            reclaimable_account_id: None,
        };
        assert_eq!(
            purchase_tax_account(broken),
            Err(TaxAccountError::MissingReclaimableAccount)
        );
    }

    proptest! {
        #[test]
        fn calculate_tax_is_sign_symmetric_and_monotonic(
            amount in 0i64..1_000_000_000_000i64,
            rate_millipercent in 0i32..500_000i32,
        ) {
            let pos = calculate_tax(Cents(amount), rate_millipercent).unwrap();
            let neg = calculate_tax(Cents(-amount), rate_millipercent).unwrap();
            prop_assert_eq!(pos, -neg);
            prop_assert!(pos.0 >= 0);

            // Rounding error relative to exact rational (amount * rate_millipercent / 100_000)
            // is strictly within [-0.5, +0.5] cents, and exact 0.5 rounds up.
            let exact_scaled = i128::from(amount) * i128::from(rate_millipercent);
            let rounded_scaled = i128::from(pos.0) * MILLIPERCENT_DENOMINATOR;
            let diff = rounded_scaled - exact_scaled;
            prop_assert!(diff > -50_000 && diff <= 50_000);
        }
    }
}
