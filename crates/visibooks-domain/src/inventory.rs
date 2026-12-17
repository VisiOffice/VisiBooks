//! Pure inventory catalog, append-only stock movement, and moving
//! weighted-average valuation rules. No I/O, no clock, no database.
//!
//! ## Weighted-average costing & remainder rule
//!
//! Quantities are exact signed decimal ten-thousandths ([`StockQuantity`],
//! scale `10_000`, matching Postgres `numeric(12, 4)`), and values are exact
//! integer [`Cents`]. No floating-point arithmetic is used anywhere.
//!
//! On-hand quantity and value (optionally as of a date) are the exact sums of
//! all movements up to that date:
//!
//! - **Receipt (`quantity > 0`, `value >= 0`)**: adds `quantity` and `value` to
//!   the shelf. The moving weighted average updates automatically because
//!   average cost is `round_half_away_from_zero(value / quantity)`.
//! - **Exact clear (`issue_qty == held_qty`, `held_qty > 0`)**: takes the
//!   entire remaining `held_value` (`provisional = false`), leaving `(0, 0)`
//!   with zero rounding residue.
//! - **Partial draw (`0 < issue_qty < held_qty`)**: computes the relieved value
//!   directly as `round_half_away_from_zero(held_value * issue_qty / held_qty)`
//!   (`provisional = false`). Any sub-cent remainder stays on the shelf, so
//!   partial draws from a non-negative pool can never drive remaining value
//!   negative, and the final exact clear absorbs any accumulated remainder to
//!   exact zero.
//! - **Empty or negative shelf (`held_qty <= 0`)**: never divides by `<= 0`.
//!   Costs from `last_positive_unit_cost.or(item.default_cost_cents)` and marks
//!   the movement `provisional = true`. Refuses with
//!   [`CostingError::NoCostBasis`] if neither exists.
//! - **Overshoot (`issue_qty > held_qty > 0`)**: costs the held portion at its
//!   exact `held_value` and costs the overshoot (`issue_qty - held_qty`)
//!   provisionally from `last_positive_unit_cost.or(item.default_cost_cents)`
//!   (`provisional = true`). Refuses with [`CostingError::NoCostBasis`] if no
//!   basis exists for the overshoot.

use std::fmt;
use std::str::FromStr;

use chrono::NaiveDate;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::json;
use thiserror::Error;

use crate::Cents;
use crate::account::{AccountSubType, AccountType, ParseEnumError};
use crate::invariants::{
    CHECK_INVENTORY_TIES_TO_ITS_MOVEMENTS, CHECK_NOTHING_IS_ISSUED_FROM_AN_EMPTY_SHELF, CheckFailure, CheckOutcome,
    Severity,
};

pub const MAX_NAME_CHARS: usize = 200;
pub const MAX_SKU_CHARS: usize = 100;
pub const MAX_BASE_UNIT_CHARS: usize = 32;
pub const DEFAULT_BASE_UNIT: &str = "each";
pub const MAX_EXTERNAL_CHARS: usize = 200;
pub const MAX_MEMO_CHARS: usize = 2_000;

/// Segment dimension code representing a job consuming stock.
pub const JOB_SEGMENT_CODE: &str = "job";

/// Default account names created by explicit inventory account setup.
pub const DEFAULT_INVENTORY_ACCOUNT_NAME: &str = "Inventory";
pub const DEFAULT_COGS_ACCOUNT_NAME: &str = "Cost of Goods Sold";
pub const DEFAULT_ADJUSTMENT_ACCOUNT_NAME: &str = "Inventory Adjustments";

/// Fixed-point scale for [`StockQuantity`] (4 decimal places, matching Postgres `numeric(12, 4)`).
pub const QUANTITY_SCALE: i64 = 10_000;

/// Maximum magnitude for a single `numeric(12, 4)` movement row (`99_999_999.9999`).
pub const MAX_ROW_QUANTITY_SCALED: i64 = 999_999_999_999;

/// Exact signed decimal stock quantity with 4 decimal places (`1` = `10_000`,
/// `-2.5` = `-25_000`, `0.0001` = `1`).
///
/// Matches Postgres `numeric(12, 4)` without floating point anywhere.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct StockQuantity(i64);

impl StockQuantity {
    pub const ZERO: StockQuantity = StockQuantity(0);
    pub const ONE: StockQuantity = StockQuantity(QUANTITY_SCALE);

    /// Wraps a raw ten-thousandths value (used for sums / aggregates).
    pub const fn from_scaled(scaled: i64) -> Self {
        StockQuantity(scaled)
    }

    /// Constructs a single-row quantity, enforcing Postgres `numeric(12, 4)` bounds.
    pub fn from_row_scaled(scaled: i64) -> Option<Self> {
        if (-MAX_ROW_QUANTITY_SCALED..=MAX_ROW_QUANTITY_SCALED).contains(&scaled) {
            Some(StockQuantity(scaled))
        } else {
            None
        }
    }

    /// Underlying value in ten-thousandths (`1.0000` -> `10_000`).
    pub const fn scaled(self) -> i64 {
        self.0
    }

    pub const fn is_zero(self) -> bool {
        self.0 == 0
    }

    pub const fn is_positive(self) -> bool {
        self.0 > 0
    }

    pub const fn is_negative(self) -> bool {
        self.0 < 0
    }

    pub const fn checked_add(self, rhs: StockQuantity) -> Option<StockQuantity> {
        match self.0.checked_add(rhs.0) {
            Some(v) => Some(StockQuantity(v)),
            None => None,
        }
    }

    pub const fn checked_sub(self, rhs: StockQuantity) -> Option<StockQuantity> {
        match self.0.checked_sub(rhs.0) {
            Some(v) => Some(StockQuantity(v)),
            None => None,
        }
    }

    pub const fn checked_neg(self) -> Option<StockQuantity> {
        match self.0.checked_neg() {
            Some(v) => Some(StockQuantity(v)),
            None => None,
        }
    }

    pub const fn checked_abs(self) -> Option<StockQuantity> {
        match self.0.checked_abs() {
            Some(v) => Some(StockQuantity(v)),
            None => None,
        }
    }
}

impl fmt::Display for StockQuantity {
    /// Formats without unnecessary trailing zeros (`10_000` -> `"1"`,
    /// `-25_000` -> `"-2.5"`, `0` -> `"0"`, `-1` -> `"-0.0001"`).
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let sign = if self.0 < 0 { "-" } else { "" };
        let abs = self.0.unsigned_abs();
        let scale = QUANTITY_SCALE as u64;
        let whole = abs / scale;
        let frac = abs % scale;
        if frac == 0 {
            return write!(f, "{sign}{whole}");
        }
        let digits = format!("{frac:04}");
        write!(f, "{sign}{whole}.{}", digits.trim_end_matches('0'))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("invalid stock quantity {0:?} (expected a decimal string with at most 4 decimals, like \"10\" or \"2.5\")")]
pub struct ParseStockQuantityError(pub String);

impl FromStr for StockQuantity {
    type Err = ParseStockQuantityError;

    /// Parses signed or unsigned decimal strings with up to 4 decimal places
    /// (`"10"`, `"-4"`, `"+2.5"`, `".5"`, `"0"`, `"-0.2500"`).
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let err = || ParseStockQuantityError(s.to_owned());
        let t = s.trim();
        if t.is_empty() {
            return Err(err());
        }
        let (neg, rest) = if let Some(r) = t.strip_prefix('-') {
            (true, r)
        } else if let Some(r) = t.strip_prefix('+') {
            (false, r)
        } else {
            (false, t)
        };
        if rest.is_empty() {
            return Err(err());
        }
        let (whole, frac) = match rest.split_once('.') {
            Some((w, f)) => (w, f),
            None => (rest, ""),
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
        let mag = w
            .checked_mul(QUANTITY_SCALE)
            .and_then(|v| v.checked_add(f))
            .ok_or_else(err)?;
        let signed = if neg { mag.checked_neg().ok_or_else(err)? } else { mag };
        Ok(StockQuantity(signed))
    }
}

impl Serialize for StockQuantity {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for StockQuantity {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        raw.parse::<StockQuantity>().map_err(serde::de::Error::custom)
    }
}

/// Document kind that created an inventory movement.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MovementSourceType {
    JournalEntry,
    BillLine,
    DebitNoteLine,
}

impl MovementSourceType {
    pub const fn as_str(self) -> &'static str {
        match self {
            MovementSourceType::JournalEntry => "journal_entry",
            MovementSourceType::BillLine => "bill_line",
            MovementSourceType::DebitNoteLine => "debit_note_line",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "journal_entry" => MovementSourceType::JournalEntry,
            "bill_line" => MovementSourceType::BillLine,
            "debit_note_line" => MovementSourceType::DebitNoteLine,
            _ => return None,
        })
    }

    /// Maps legacy Rails polymorphic `books_inventory_movements.source_type` values.
    pub fn from_rails_source_type(raw: &str) -> Option<Self> {
        Some(match raw.trim() {
            "Books::JournalEntry" => MovementSourceType::JournalEntry,
            "Books::BillLine" => MovementSourceType::BillLine,
            "Books::DebitNoteLine" => MovementSourceType::DebitNoteLine,
            _ => return None,
        })
    }
}

impl fmt::Display for MovementSourceType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for MovementSourceType {
    type Err = ParseEnumError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| ParseEnumError {
            kind: "movement_source_type",
            value: s.to_owned(),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum InventoryValidationError {
    #[error("name is required and must be 1-{MAX_NAME_CHARS} characters")]
    InvalidName,
    #[error("sku must be at most {MAX_SKU_CHARS} characters")]
    SkuTooLong,
    #[error("base_unit must be at most {MAX_BASE_UNIT_CHARS} characters")]
    BaseUnitTooLong,
    #[error("default_cost_cents must be zero or positive")]
    NegativeDefaultCost,
    #[error("{field} must be at most {max_chars} characters")]
    FieldTooLong { field: &'static str, max_chars: usize },
    #[error("inventory_account_id must be an inventory or other-asset asset account")]
    InvalidInventoryAccount,
    #[error("cogs_account_id must be an expense account")]
    InvalidCogsAccount,
    #[error("movement must change either quantity or value")]
    EmptyMovement,
    #[error("quantity exceeds numeric(12, 4) storage bounds")]
    QuantityOutOfRange,
    #[error("receipt quantity must be strictly positive")]
    NonPositiveReceiptQuantity,
    #[error("provide either total_cost_cents or unit_cost_cents, not both")]
    AmbiguousReceiptCost,
    #[error("provide either total_cost_cents or unit_cost_cents")]
    MissingReceiptCost,
    #[error("receipt cost must be strictly positive")]
    NonPositiveReceiptCost,
}

impl InventoryValidationError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::InvalidName => "invalid_item_name",
            Self::SkuTooLong => "sku_too_long",
            Self::BaseUnitTooLong => "base_unit_too_long",
            Self::NegativeDefaultCost => "negative_default_cost",
            Self::FieldTooLong { .. } => "field_too_long",
            Self::InvalidInventoryAccount => "invalid_inventory_account",
            Self::InvalidCogsAccount => "invalid_cogs_account",
            Self::EmptyMovement => "empty_movement",
            Self::QuantityOutOfRange => "quantity_out_of_range",
            Self::NonPositiveReceiptQuantity => "non_positive_quantity",
            Self::AmbiguousReceiptCost => "ambiguous_receipt_cost",
            Self::MissingReceiptCost => "missing_receipt_cost",
            Self::NonPositiveReceiptCost => "non_positive_cost",
        }
    }
}

/// Trims and validates a required item name (1..=200 chars).
pub fn normalize_name(raw: &str) -> Result<&str, InventoryValidationError> {
    let trimmed = raw.trim();
    let len = trimmed.chars().count();
    if len == 0 || len > MAX_NAME_CHARS {
        return Err(InventoryValidationError::InvalidName);
    }
    Ok(trimmed)
}

/// Trims an optional SKU; blank/whitespace becomes `None` so it never claims a
/// unique-index slot.
pub fn normalize_sku(raw: Option<&str>) -> Result<Option<String>, InventoryValidationError> {
    let Some(trimmed) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    if trimmed.chars().count() > MAX_SKU_CHARS {
        return Err(InventoryValidationError::SkuTooLong);
    }
    Ok(Some(trimmed.to_owned()))
}

/// Trims and lowercases `base_unit`, defaulting `None` or blank to `"each"`.
pub fn normalize_base_unit(raw: Option<&str>) -> Result<String, InventoryValidationError> {
    let normalized = match raw.map(str::trim).filter(|s| !s.is_empty()) {
        Some(s) => s.to_lowercase(),
        None => DEFAULT_BASE_UNIT.to_owned(),
    };
    if normalized.chars().count() > MAX_BASE_UNIT_CHARS {
        return Err(InventoryValidationError::BaseUnitTooLong);
    }
    Ok(normalized)
}

/// Validates an optional default cost estimate (`>= 0` when present).
pub fn validate_default_cost(cost: Option<Cents>) -> Result<Option<Cents>, InventoryValidationError> {
    if let Some(c) = cost
        && c.0 < 0
    {
        return Err(InventoryValidationError::NegativeDefaultCost);
    }
    Ok(cost)
}

/// Trims an optional text field, turning blank into `None` and checking max chars.
pub fn normalize_optional_text(
    raw: Option<&str>,
    field: &'static str,
    max_chars: usize,
) -> Result<Option<String>, InventoryValidationError> {
    let Some(trimmed) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    if trimmed.chars().count() > max_chars {
        return Err(InventoryValidationError::FieldTooLong { field, max_chars });
    }
    Ok(Some(trimmed.to_owned()))
}

/// Held stock must live on an asset account with sub-type `inventory` or `other_asset`.
pub fn validate_inventory_account(
    account_type: AccountType,
    sub_type: Option<AccountSubType>,
) -> Result<(), InventoryValidationError> {
    if account_type == AccountType::Asset
        && matches!(sub_type, Some(AccountSubType::Inventory | AccountSubType::OtherAsset))
    {
        Ok(())
    } else {
        Err(InventoryValidationError::InvalidInventoryAccount)
    }
}

/// Consumed stock (COGS) must land on an expense account.
pub fn validate_cogs_account(account_type: AccountType) -> Result<(), InventoryValidationError> {
    if account_type == AccountType::Expense {
        Ok(())
    } else {
        Err(InventoryValidationError::InvalidCogsAccount)
    }
}

/// Validates that a movement row moves either quantity or value and fits storage bounds.
pub fn validate_movement(quantity: StockQuantity, value: Cents) -> Result<(), InventoryValidationError> {
    if quantity.is_zero() && value.is_zero() {
        return Err(InventoryValidationError::EmptyMovement);
    }
    if StockQuantity::from_row_scaled(quantity.scaled()).is_none() {
        return Err(InventoryValidationError::QuantityOutOfRange);
    }
    Ok(())
}

/// Resolved cost of a stock receipt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReceiptCost {
    pub value: Cents,
    pub unit_cost_snapshot: Option<Cents>,
}

/// Validates and computes a stock receipt's total value and unit-cost snapshot
/// from either an explicit `total_cost_cents` or `unit_cost_cents`.
pub fn resolve_receipt_cost(
    quantity: StockQuantity,
    total_cost_cents: Option<Cents>,
    unit_cost_cents_input: Option<Cents>,
) -> Result<ReceiptCost, InventoryValidationError> {
    if !quantity.is_positive() {
        return Err(InventoryValidationError::NonPositiveReceiptQuantity);
    }
    if StockQuantity::from_row_scaled(quantity.scaled()).is_none() {
        return Err(InventoryValidationError::QuantityOutOfRange);
    }

    let value = match (total_cost_cents, unit_cost_cents_input) {
        (Some(_), Some(_)) => return Err(InventoryValidationError::AmbiguousReceiptCost),
        (None, None) => return Err(InventoryValidationError::MissingReceiptCost),
        (Some(total), None) => {
            if total.0 <= 0 {
                return Err(InventoryValidationError::NonPositiveReceiptCost);
            }
            total
        }
        (None, Some(unit)) => {
            if unit.0 <= 0 {
                return Err(InventoryValidationError::NonPositiveReceiptCost);
            }
            let total =
                value_from_unit_cost(unit, quantity).map_err(|_| InventoryValidationError::NonPositiveReceiptCost)?;
            if total.0 <= 0 {
                return Err(InventoryValidationError::NonPositiveReceiptCost);
            }
            total
        }
    };

    let unit_snapshot = unit_cost_cents(value, quantity).unwrap_or(None);
    Ok(ReceiptCost {
        value,
        unit_cost_snapshot: unit_snapshot,
    })
}

/// Errors from weighted-average costing and shelf queries.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum CostingError {
    #[error("outbound quantity must be strictly positive")]
    NonPositiveQuantity,
    #[error("unit cost must be strictly positive")]
    NonPositiveUnitCost,
    #[error("no cost basis for {item_name}: nothing has been received and the item has no default cost")]
    NoCostBasis { item_name: String },
    #[error(
        "{item_name} has already left the shelf after {occurred_on} (latest outbound movement on {latest_outbound_on})"
    )]
    BackdatedOutbound {
        item_name: String,
        occurred_on: NaiveDate,
        latest_outbound_on: NaiveDate,
    },
    #[error("inventory valuation arithmetic overflow")]
    Overflow,
}

impl CostingError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::NonPositiveQuantity => "non_positive_quantity",
            Self::NonPositiveUnitCost => "non_positive_cost",
            Self::NoCostBasis { .. } => "no_cost_basis",
            Self::BackdatedOutbound { .. } => "backdated_outbound",
            Self::Overflow => "valuation_overflow",
        }
    }
}

/// Rounds `numerator / denominator` (`denominator > 0`) half away from zero,
/// matching Ruby's `BigDecimal#round` default (`ROUND_HALF_UP`).
pub fn round_half_away_from_zero(numerator: i128, denominator: i128) -> Result<i64, CostingError> {
    if denominator <= 0 {
        return Err(CostingError::Overflow);
    }
    let half = denominator / 2;
    let quotient = if numerator >= 0 {
        numerator.checked_add(half).ok_or(CostingError::Overflow)? / denominator
    } else {
        let pos = numerator.checked_neg().ok_or(CostingError::Overflow)?;
        let q = pos.checked_add(half).ok_or(CostingError::Overflow)? / denominator;
        q.checked_neg().ok_or(CostingError::Overflow)?
    };
    i64::try_from(quotient).map_err(|_| CostingError::Overflow)
}

/// Computes integer cents per 1 base unit: `round(value_cents / (qty_scaled / 10_000))`.
/// Returns `Ok(None)` when `quantity == 0`.
pub fn unit_cost_cents(value: Cents, quantity: StockQuantity) -> Result<Option<Cents>, CostingError> {
    if quantity.is_zero() {
        return Ok(None);
    }
    let (num, den) = if quantity.scaled() > 0 {
        (
            i128::from(value.0)
                .checked_mul(i128::from(QUANTITY_SCALE))
                .ok_or(CostingError::Overflow)?,
            i128::from(quantity.scaled()),
        )
    } else {
        (
            i128::from(value.0)
                .checked_neg()
                .and_then(|v| v.checked_mul(i128::from(QUANTITY_SCALE)))
                .ok_or(CostingError::Overflow)?,
            i128::from(quantity.scaled())
                .checked_neg()
                .ok_or(CostingError::Overflow)?,
        )
    };
    let rounded = round_half_away_from_zero(num, den)?;
    Ok(Some(Cents(rounded)))
}

/// Computes total integer cents for `quantity` base units at `unit_cost` cents/unit:
/// `round(unit_cost * qty_scaled / 10_000)`.
pub fn value_from_unit_cost(unit_cost: Cents, quantity: StockQuantity) -> Result<Cents, CostingError> {
    let num = i128::from(unit_cost.0)
        .checked_mul(i128::from(quantity.scaled()))
        .ok_or(CostingError::Overflow)?;
    let rounded = round_half_away_from_zero(num, i128::from(QUANTITY_SCALE))?;
    Ok(Cents(rounded))
}

/// What is currently held on the shelf for one item (as of some date).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShelfState {
    pub quantity: StockQuantity,
    pub value: Cents,
}

impl ShelfState {
    pub const EMPTY: ShelfState = ShelfState {
        quantity: StockQuantity::ZERO,
        value: Cents::ZERO,
    };

    /// Weighted-average unit cost in integer cents when `quantity > 0`, else `None`.
    pub fn unit_cost_cents(&self) -> Result<Option<Cents>, CostingError> {
        if !self.quantity.is_positive() {
            return Ok(None);
        }
        unit_cost_cents(self.value, self.quantity)
    }

    pub const fn is_negative(&self) -> bool {
        self.quantity.is_negative()
    }
}

/// Minimal projection of one movement row for pure domain calculations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MovementSnapshot {
    pub occurred_on: NaiveDate,
    pub quantity: StockQuantity,
    pub value: Cents,
    pub unit_cost_snapshot: Option<Cents>,
    pub provisional: bool,
}

/// On-hand valuation summary for one item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct OnHandSummary {
    pub quantity: StockQuantity,
    pub value_cents: Cents,
    pub unit_cost_cents: Option<Cents>,
    pub negative: bool,
    pub provisional_movements: i64,
}

/// Computes an item's on-hand quantity, value, weighted-average unit cost,
/// negative flag, and provisional movement count (optionally as of `as_of`).
pub fn compute_on_hand(
    movements: &[MovementSnapshot],
    as_of: Option<NaiveDate>,
) -> Result<OnHandSummary, CostingError> {
    let mut qty_scaled: i128 = 0;
    let mut value: i128 = 0;
    let mut provisional_movements: i64 = 0;

    for m in movements {
        if let Some(cutoff) = as_of
            && m.occurred_on > cutoff
        {
            continue;
        }
        qty_scaled = qty_scaled
            .checked_add(i128::from(m.quantity.scaled()))
            .ok_or(CostingError::Overflow)?;
        value = value.checked_add(i128::from(m.value.0)).ok_or(CostingError::Overflow)?;
        if m.provisional {
            provisional_movements = provisional_movements.checked_add(1).ok_or(CostingError::Overflow)?;
        }
    }

    let quantity = StockQuantity::from_scaled(i64::try_from(qty_scaled).map_err(|_| CostingError::Overflow)?);
    let value_cents = Cents(i64::try_from(value).map_err(|_| CostingError::Overflow)?);
    let shelf = ShelfState {
        quantity,
        value: value_cents,
    };

    Ok(OnHandSummary {
        quantity,
        value_cents,
        unit_cost_cents: shelf.unit_cost_cents()?,
        negative: shelf.is_negative(),
        provisional_movements,
    })
}

/// Finds the most recent positive-quantity movement's `unit_cost_snapshot` on or
/// before `as_of`. Assumes `movements` is in chronological order (ties broken by
/// insertion order / id); iterates from the end to pick the latest matching row.
pub fn last_positive_unit_cost(movements: &[MovementSnapshot], as_of: NaiveDate) -> Option<Cents> {
    let mut best: Option<(NaiveDate, usize, Cents)> = None;
    for (idx, m) in movements.iter().enumerate() {
        if m.quantity.is_positive()
            && m.occurred_on <= as_of
            && let Some(cost) = m.unit_cost_snapshot
        {
            match best {
                None => best = Some((m.occurred_on, idx, cost)),
                Some((best_date, best_idx, _))
                    if m.occurred_on > best_date || (m.occurred_on == best_date && idx > best_idx) =>
                {
                    best = Some((m.occurred_on, idx, cost));
                }
                _ => {}
            }
        }
    }
    best.map(|(_, _, c)| c)
}

/// Result of costing an outbound stock movement (issue to job, write-off, or
/// vendor return).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutboundCost {
    /// Positive cost magnitude relieved from the shelf (the movement stores `-value`).
    pub value: Cents,
    /// Rounded unit cost snapshot in cents per base unit.
    pub unit_cost: Cents,
    /// `true` when any part of the draw was estimated from a prior average or default cost.
    pub provisional: bool,
}

/// Prices `quantity` units leaving `shelf` using moving weighted-average cost.
///
/// See module documentation for the exact deterministic rounding and remainder
/// handling rules across empty/negative, exact-clear, partial, and overshoot
/// draws.
pub fn cost_outbound(
    item_name: &str,
    shelf: ShelfState,
    quantity: StockQuantity,
    last_known_unit_cost: Option<Cents>,
    default_cost: Option<Cents>,
) -> Result<OutboundCost, CostingError> {
    if !quantity.is_positive() {
        return Err(CostingError::NonPositiveQuantity);
    }

    let guess = |qty: StockQuantity| -> Result<OutboundCost, CostingError> {
        let unit = last_known_unit_cost
            .or(default_cost)
            .ok_or_else(|| CostingError::NoCostBasis {
                item_name: item_name.to_owned(),
            })?;
        let val = value_from_unit_cost(unit, qty)?;
        Ok(OutboundCost {
            value: val,
            unit_cost: unit,
            provisional: true,
        })
    };

    // Never divide by zero or negative quantity.
    if !shelf.quantity.is_positive() {
        return guess(quantity);
    }

    // Exact clear: take the entire remaining shelf value (zero rounding residue).
    if quantity == shelf.quantity {
        let unit = unit_cost_cents(shelf.value, quantity)?.unwrap_or(Cents::ZERO);
        return Ok(OutboundCost {
            value: shelf.value,
            unit_cost: unit,
            provisional: false,
        });
    }

    // Partial draw: round(held_value * issue_qty / held_qty), keeping any
    // sub-cent remainder on the shelf for subsequent issues / final clear.
    if quantity < shelf.quantity {
        let num = i128::from(shelf.value.0)
            .checked_mul(i128::from(quantity.scaled()))
            .ok_or(CostingError::Overflow)?;
        let den = i128::from(shelf.quantity.scaled());
        let val = Cents(round_half_away_from_zero(num, den)?);
        let unit = unit_cost_cents(val, quantity)?.unwrap_or(Cents::ZERO);
        return Ok(OutboundCost {
            value: val,
            unit_cost: unit,
            provisional: false,
        });
    }

    // Overshoot: held part costs its exact remaining value; overshoot is
    // provisionally costed from the last known average or item default.
    let overshoot_qty = quantity.checked_sub(shelf.quantity).ok_or(CostingError::Overflow)?;
    let overshoot = guess(overshoot_qty)?;
    let total_value = shelf.value.checked_add(overshoot.value).ok_or(CostingError::Overflow)?;
    let unit = unit_cost_cents(total_value, quantity)?.unwrap_or(Cents::ZERO);
    Ok(OutboundCost {
        value: total_value,
        unit_cost: unit,
        provisional: true,
    })
}

/// Refuses backdating an outbound movement behind one already costed on a later
/// date (because later issues were priced from a pool this one had not yet
/// emptied).
pub fn check_outbound_backdate(
    movements: &[MovementSnapshot],
    item_name: &str,
    occurred_on: NaiveDate,
) -> Result<(), CostingError> {
    let latest_after = movements
        .iter()
        .filter(|m| m.quantity.is_negative() && m.occurred_on > occurred_on)
        .map(|m| m.occurred_on)
        .max();

    if let Some(latest_outbound_on) = latest_after {
        return Err(CostingError::BackdatedOutbound {
            item_name: item_name.to_owned(),
            occurred_on,
            latest_outbound_on,
        });
    }
    Ok(())
}

/// Pure invariant check: stock GL accounts must tie to the sum of movement
/// ledger values.
///
/// Returns [`CheckOutcome::Passed`] when no movements exist yet (so companies
/// with a placeholder Inventory account do not fail before using inventory).
pub fn check_inventory_ties_to_movements(
    gl_balance: Cents,
    movements_value: Cents,
    movement_count: i64,
    account_labels: Vec<String>,
) -> CheckOutcome {
    if movement_count == 0 || account_labels.is_empty() {
        return CheckOutcome::Passed;
    }
    let diff = gl_balance.0 - movements_value.0;
    if diff == 0 {
        return CheckOutcome::Passed;
    }

    CheckOutcome::failed(CheckFailure {
        check: CHECK_INVENTORY_TIES_TO_ITS_MOVEMENTS.to_owned(),
        severity: Severity::Critical,
        summary: format!("Inventory is {} away from what its movements say", Cents(diff)),
        evidence: json!({
            "ledger_minor": gl_balance.0,
            "movements_minor": movements_value.0,
            "difference_minor": diff,
            "accounts": account_labels,
            "movement_count": movement_count,
        }),
        fix_hint: "Every posting that touches stock writes both sides. A gap means one was \
                   written without the other — find the entry, not the difference."
            .to_owned(),
    })
}

/// One deficit item snapshot for [`check_empty_shelf_deficits`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeficitItem {
    pub name: String,
    pub short_by: StockQuantity,
}

/// Pure invariant check seam for issue #120 (`nothing_is_issued_from_an_empty_shelf`):
/// flags items in negative on-hand or carrying provisional movements, escalating
/// from `warning` to `critical` once the oldest unresolved movement is more than
/// 7 days old.
pub fn check_empty_shelf_deficits(
    deficits: &[DeficitItem],
    provisional_count: i64,
    provisional_value_abs: Cents,
    affected_item_count: usize,
    oldest_on: Option<NaiveDate>,
    today: NaiveDate,
) -> CheckOutcome {
    if deficits.is_empty() && provisional_count == 0 {
        return CheckOutcome::Passed;
    }

    let age_days = oldest_on.map(|d| (today - d).num_days()).unwrap_or(0);
    let severity = if age_days > 7 {
        Severity::Critical
    } else {
        Severity::Warning
    };
    let plural = if affected_item_count == 1 { "" } else { "s" };

    CheckOutcome::failed(CheckFailure {
        check: CHECK_NOTHING_IS_ISSUED_FROM_AN_EMPTY_SHELF.to_owned(),
        severity,
        summary: format!("{affected_item_count} item{plural} issued from stock that was never received"),
        evidence: json!({
            "items": deficits
                .iter()
                .map(|d| json!({ "item": d.name, "short_by": d.short_by.to_string() }))
                .collect::<Vec<_>>(),
            "provisionally_costed": provisional_count,
            "provisional_value_minor": provisional_value_abs.0,
            "oldest_at": oldest_on.map(|d| d.to_string()),
            "oldest_age_days": age_days,
        }),
        fix_hint: "Either the receipt has not been entered yet, or the issue was wrong. \
                   Until one of them is fixed, the cost on those jobs is a guess."
            .to_owned(),
    })
}

/// Maximum length of a required adjustment reason.
pub const MAX_REASON_CHARS: usize = 500;

/// Result of valuing stock arriving through a positive inventory adjustment
/// (found stock, positive physical count variance, or opening-stock adjustment).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InboundAdjustmentCost {
    /// Positive total value added to the shelf.
    pub value: Cents,
    /// Unit cost snapshot in integer cents per base unit.
    pub unit_cost: Cents,
    /// `true` only when valued from the item's standing default cost estimate
    /// (stated unit cost and the shelf's own weighted average are both certain).
    pub provisional: bool,
}

/// Prices `quantity` (> 0) units arriving via a positive inventory adjustment.
///
/// Precedence (matching Rails `Books::Inventory::Adjust#arriving_unit_cost`):
/// 1. Explicit `stated_unit_cost` (`provisional = false`).
/// 2. Current shelf weighted-average unit cost when `shelf.quantity > 0`
///    and average > 0 (`provisional = false`).
/// 3. Item's standing `default_cost` (`provisional = true`).
/// 4. Otherwise refuses with [`CostingError::NoCostBasis`].
pub fn cost_adjustment_in(
    item_name: &str,
    shelf: ShelfState,
    quantity: StockQuantity,
    stated_unit_cost: Option<Cents>,
    default_cost: Option<Cents>,
) -> Result<InboundAdjustmentCost, CostingError> {
    if !quantity.is_positive() {
        return Err(CostingError::NonPositiveQuantity);
    }

    let (unit_cost, provisional) = if let Some(stated) = stated_unit_cost {
        if stated.0 <= 0 {
            return Err(CostingError::NonPositiveUnitCost);
        }
        (stated, false)
    } else if shelf.quantity.is_positive()
        && let Some(avg) = shelf.unit_cost_cents()?
        && avg.0 > 0
    {
        (avg, false)
    } else if let Some(default) = default_cost {
        if default.0 <= 0 {
            return Err(CostingError::NoCostBasis {
                item_name: item_name.to_owned(),
            });
        }
        (default, true)
    } else {
        return Err(CostingError::NoCostBasis {
            item_name: item_name.to_owned(),
        });
    };

    let value = value_from_unit_cost(unit_cost, quantity)?;
    if value.0 <= 0 {
        return Err(CostingError::NonPositiveUnitCost);
    }

    Ok(InboundAdjustmentCost {
        value,
        unit_cost,
        provisional,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn d(y: i32, m: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, day).unwrap()
    }

    fn qty(s: &str) -> StockQuantity {
        s.parse().unwrap()
    }

    #[test]
    fn stock_quantity_parse_and_display() {
        assert_eq!(qty("0"), StockQuantity::ZERO);
        assert_eq!(qty("1"), StockQuantity::ONE);
        assert_eq!(qty("10").to_string(), "10");
        assert_eq!(qty("-4").to_string(), "-4");
        assert_eq!(qty("+2.5000").to_string(), "2.5");
        assert_eq!(qty("-0.0001").to_string(), "-0.0001");
        assert_eq!(qty(".25").to_string(), "0.25");
        assert_eq!(qty("-.5").to_string(), "-0.5");

        assert!("".parse::<StockQuantity>().is_err());
        assert!(".".parse::<StockQuantity>().is_err());
        assert!("-".parse::<StockQuantity>().is_err());
        assert!("1.23456".parse::<StockQuantity>().is_err());
        assert!("abc".parse::<StockQuantity>().is_err());
    }

    #[test]
    fn item_field_normalizers_and_validators() {
        assert_eq!(normalize_name("  3-ton condenser  "), Ok("3-ton condenser"));
        assert_eq!(normalize_name("   "), Err(InventoryValidationError::InvalidName));

        assert_eq!(normalize_sku(None), Ok(None));
        assert_eq!(normalize_sku(Some("")), Ok(None));
        assert_eq!(normalize_sku(Some("   ")), Ok(None));
        assert_eq!(normalize_sku(Some(" CD-3T ")), Ok(Some("CD-3T".to_owned())));

        assert_eq!(normalize_base_unit(None), Ok("each".to_owned()));
        assert_eq!(normalize_base_unit(Some("   ")), Ok("each".to_owned()));
        assert_eq!(normalize_base_unit(Some("  EACH ")), Ok("each".to_owned()));
        assert_eq!(normalize_base_unit(Some("FT")), Ok("ft".to_owned()));
        assert_eq!(
            normalize_base_unit(Some(&"a".repeat(33))),
            Err(InventoryValidationError::BaseUnitTooLong)
        );

        assert_eq!(validate_default_cost(None), Ok(None));
        assert_eq!(validate_default_cost(Some(Cents(0))), Ok(Some(Cents(0))));
        assert_eq!(
            validate_default_cost(Some(Cents(-1))),
            Err(InventoryValidationError::NegativeDefaultCost)
        );

        assert_eq!(
            validate_inventory_account(AccountType::Asset, Some(AccountSubType::Inventory)),
            Ok(())
        );
        assert_eq!(
            validate_inventory_account(AccountType::Asset, Some(AccountSubType::OtherAsset)),
            Ok(())
        );
        assert_eq!(
            validate_inventory_account(AccountType::Asset, Some(AccountSubType::Bank)),
            Err(InventoryValidationError::InvalidInventoryAccount)
        );
        assert_eq!(
            validate_inventory_account(AccountType::Expense, Some(AccountSubType::Cogs)),
            Err(InventoryValidationError::InvalidInventoryAccount)
        );

        assert_eq!(validate_cogs_account(AccountType::Expense), Ok(()));
        assert_eq!(
            validate_cogs_account(AccountType::Asset),
            Err(InventoryValidationError::InvalidCogsAccount)
        );

        assert_eq!(
            validate_movement(StockQuantity::ZERO, Cents::ZERO),
            Err(InventoryValidationError::EmptyMovement)
        );
        assert_eq!(validate_movement(StockQuantity::ZERO, Cents(100)), Ok(()));
        assert_eq!(validate_movement(StockQuantity::ONE, Cents::ZERO), Ok(()));
    }

    #[test]
    fn weighted_average_blends_two_receipts() {
        let movements = vec![
            MovementSnapshot {
                occurred_on: d(2026, 3, 2),
                quantity: qty("5"),
                value: Cents(500_000),
                unit_cost_snapshot: Some(Cents(100_000)),
                provisional: false,
            },
            MovementSnapshot {
                occurred_on: d(2026, 3, 20),
                quantity: qty("5"),
                value: Cents(700_000),
                unit_cost_snapshot: Some(Cents(140_000)),
                provisional: false,
            },
        ];

        let on_hand = compute_on_hand(&movements, None).unwrap();
        assert_eq!(on_hand.quantity, qty("10"));
        assert_eq!(on_hand.value_cents, Cents(1_200_000));
        assert_eq!(on_hand.unit_cost_cents, Some(Cents(120_000)));
        assert!(!on_hand.negative);

        let shelf = ShelfState {
            quantity: on_hand.quantity,
            value: on_hand.value_cents,
        };
        let issue = cost_outbound("Condenser", shelf, qty("1"), Some(Cents(140_000)), None).unwrap();
        assert_eq!(issue.value, Cents(120_000));
        assert_eq!(issue.unit_cost, Cents(120_000));
        assert!(!issue.provisional);
    }

    #[test]
    fn exact_clear_leaves_zero_residue() {
        // 3 units for 100 cents -> partial draws of 1, 1, 1 leave exact (0, 0).
        let mut shelf = ShelfState {
            quantity: qty("3"),
            value: Cents(100),
        };
        let c1 = cost_outbound("Part", shelf, qty("1"), Some(Cents(33)), None).unwrap();
        assert_eq!(c1.value, Cents(33));
        shelf.quantity = shelf.quantity.checked_sub(qty("1")).unwrap();
        shelf.value = Cents(shelf.value.0 - c1.value.0);
        assert_eq!(
            shelf,
            ShelfState {
                quantity: qty("2"),
                value: Cents(67)
            }
        );

        let c2 = cost_outbound("Part", shelf, qty("1"), Some(Cents(33)), None).unwrap();
        assert_eq!(c2.value, Cents(34));
        shelf.quantity = shelf.quantity.checked_sub(qty("1")).unwrap();
        shelf.value = Cents(shelf.value.0 - c2.value.0);
        assert_eq!(
            shelf,
            ShelfState {
                quantity: qty("1"),
                value: Cents(33)
            }
        );

        let c3 = cost_outbound("Part", shelf, qty("1"), Some(Cents(33)), None).unwrap();
        assert_eq!(c3.value, Cents(33));
        assert!(!c3.provisional);
        assert_eq!(c1.value.0 + c2.value.0 + c3.value.0, 100);
    }

    #[test]
    fn empty_shelf_and_overshoot_are_provisional_or_refused() {
        // Empty shelf with last known cost -> provisional.
        let empty = cost_outbound("Condenser", ShelfState::EMPTY, qty("1"), Some(Cents(120_000)), None).unwrap();
        assert_eq!(empty.value, Cents(120_000));
        assert_eq!(empty.unit_cost, Cents(120_000));
        assert!(empty.provisional);

        // Empty shelf falling back to default cost -> provisional.
        let from_default = cost_outbound("Condenser", ShelfState::EMPTY, qty("2"), None, Some(Cents(99_000))).unwrap();
        assert_eq!(from_default.value, Cents(198_000));
        assert!(from_default.provisional);

        // Empty shelf with no basis -> refused.
        let err = cost_outbound("Condenser", ShelfState::EMPTY, qty("1"), None, None).unwrap_err();
        assert_eq!(err.code(), "no_cost_basis");

        // Overshoot: 3 held at 100_000 each, issue 5 -> 300_000 + 2 * 100_000 = 500_000 provisional.
        let held = ShelfState {
            quantity: qty("3"),
            value: Cents(300_000),
        };
        let over = cost_outbound("Condenser", held, qty("5"), Some(Cents(100_000)), None).unwrap();
        assert_eq!(over.value, Cents(500_000));
        assert_eq!(over.unit_cost, Cents(100_000));
        assert!(over.provisional);

        // Overshoot with no basis -> refused.
        let over_err = cost_outbound("Condenser", held, qty("5"), None, None).unwrap_err();
        assert_eq!(over_err.code(), "no_cost_basis");
    }

    #[test]
    fn as_of_isolates_earlier_shelf_and_backdate_check_refuses() {
        let movements = vec![
            MovementSnapshot {
                occurred_on: d(2026, 3, 2),
                quantity: qty("5"),
                value: Cents(500_000),
                unit_cost_snapshot: Some(Cents(100_000)),
                provisional: false,
            },
            MovementSnapshot {
                occurred_on: d(2026, 5, 2),
                quantity: qty("5"),
                value: Cents(1_500_000),
                unit_cost_snapshot: Some(Cents(300_000)),
                provisional: false,
            },
        ];

        let april = compute_on_hand(&movements, Some(d(2026, 4, 8))).unwrap();
        assert_eq!(april.quantity, qty("5"));
        assert_eq!(april.value_cents, Cents(500_000));
        assert_eq!(april.unit_cost_cents, Some(Cents(100_000)));
        assert_eq!(last_positive_unit_cost(&movements, d(2026, 4, 8)), Some(Cents(100_000)));

        let with_may_issue = vec![
            movements[0],
            MovementSnapshot {
                occurred_on: d(2026, 5, 10),
                quantity: qty("-2"),
                value: Cents(-200_000),
                unit_cost_snapshot: Some(Cents(100_000)),
                provisional: false,
            },
        ];
        assert!(check_outbound_backdate(&with_may_issue, "Condenser", d(2026, 5, 10)).is_ok());
        assert!(check_outbound_backdate(&with_may_issue, "Condenser", d(2026, 5, 11)).is_ok());
        let backdated = check_outbound_backdate(&with_may_issue, "Condenser", d(2026, 5, 9)).unwrap_err();
        assert_eq!(backdated.code(), "backdated_outbound");
    }

    #[test]
    fn invariant_helpers_cover_tie_out_and_deficits() {
        assert_eq!(
            check_inventory_ties_to_movements(Cents(500), Cents(0), 0, vec!["1200 Inventory".into()]),
            CheckOutcome::Passed
        );
        assert_eq!(
            check_inventory_ties_to_movements(Cents(1_200_000), Cents(1_200_000), 2, vec!["1200 Inventory".into()]),
            CheckOutcome::Passed
        );
        match check_inventory_ties_to_movements(Cents(1_200_000), Cents(1_000_000), 2, vec!["1200 Inventory".into()]) {
            CheckOutcome::Failed(failures) => {
                assert_eq!(failures.len(), 1);
                assert_eq!(failures[0].check, CHECK_INVENTORY_TIES_TO_ITS_MOVEMENTS);
                assert_eq!(failures[0].severity, Severity::Critical);
                assert_eq!(failures[0].evidence["difference_minor"], 200_000);
            }
            other => panic!("expected Failed, got {other:?}"),
        }

        // Deficit warning within 7 days, critical after 7 days.
        let deficits = vec![DeficitItem {
            name: "Condenser".into(),
            short_by: qty("2"),
        }];
        match check_empty_shelf_deficits(&deficits, 1, Cents(100_000), 1, Some(d(2026, 4, 1)), d(2026, 4, 8)) {
            CheckOutcome::Failed(f) => assert_eq!(f[0].severity, Severity::Warning),
            other => panic!("expected Warning, got {other:?}"),
        }
        match check_empty_shelf_deficits(&deficits, 1, Cents(100_000), 1, Some(d(2026, 4, 1)), d(2026, 4, 9)) {
            CheckOutcome::Failed(f) => assert_eq!(f[0].severity, Severity::Critical),
            other => panic!("expected Critical, got {other:?}"),
        }
    }

    #[derive(Debug, Clone)]
    enum Op {
        Receive { qty_scaled: i64, total_cents: i64 },
        Issue { qty_scaled: i64 },
        Clear,
    }

    fn op_strategy() -> impl Strategy<Value = Op> {
        prop_oneof![
            4 => (1i64..=500_000i64, 1i64..=5_000_000i64).prop_map(|(q, v)| Op::Receive {
                qty_scaled: q,
                total_cents: v,
            }),
            4 => (1i64..=200_000i64).prop_map(|q| Op::Issue { qty_scaled: q }),
            1 => Just(Op::Clear),
        ]
    }

    proptest! {
        #[test]
        fn stock_quantity_display_round_trips(scaled in -MAX_ROW_QUANTITY_SCALED..=MAX_ROW_QUANTITY_SCALED) {
            let q = StockQuantity::from_scaled(scaled);
            let parsed: StockQuantity = q.to_string().parse().unwrap();
            prop_assert_eq!(parsed, q);
        }

        #[test]
        fn non_negative_ledger_value_equals_sum_and_exact_clear_zeroes_residue(
            ops in prop::collection::vec(op_strategy(), 1..40),
        ) {
            let mut movements: Vec<MovementSnapshot> = Vec::new();
            let mut day = d(2026, 1, 1);

            for op in ops {
                let on_hand = compute_on_hand(&movements, None).unwrap();
                let shelf = ShelfState {
                    quantity: on_hand.quantity,
                    value: on_hand.value_cents,
                };
                match op {
                    Op::Receive { qty_scaled, total_cents } => {
                        let q = StockQuantity::from_scaled(qty_scaled);
                        let v = Cents(total_cents);
                        let unit = unit_cost_cents(v, q).unwrap();
                        movements.push(MovementSnapshot {
                            occurred_on: day,
                            quantity: q,
                            value: v,
                            unit_cost_snapshot: unit,
                            provisional: false,
                        });
                    }
                    Op::Issue { qty_scaled } => {
                        // Only draw up to what is held so shelf stays non-negative.
                        let draw = qty_scaled.min(shelf.quantity.scaled());
                        if draw <= 0 {
                            continue;
                        }
                        let q = StockQuantity::from_scaled(draw);
                        let cost = cost_outbound("Widget", shelf, q, None, None).unwrap();
                        prop_assert!(!cost.provisional);
                        prop_assert!(cost.value.0 >= 0);
                        prop_assert!(cost.value.0 <= shelf.value.0);

                        // Implied unit cost of a partial draw is consistent with the shelf average
                        // (for >= 1 base unit draws, value stays within 1 cent of exact ratio).
                        let exact_floor = (i128::from(shelf.value.0) * i128::from(q.scaled()))
                            / i128::from(shelf.quantity.scaled());
                        prop_assert!(i128::from(cost.value.0) == exact_floor || i128::from(cost.value.0) == exact_floor + 1);

                        movements.push(MovementSnapshot {
                            occurred_on: day,
                            quantity: q.checked_neg().unwrap(),
                            value: Cents(-cost.value.0),
                            unit_cost_snapshot: Some(cost.unit_cost),
                            provisional: cost.provisional,
                        });
                    }
                    Op::Clear => {
                        if !shelf.quantity.is_positive() {
                            continue;
                        }
                        let q = shelf.quantity;
                        let cost = cost_outbound("Widget", shelf, q, None, None).unwrap();
                        prop_assert!(!cost.provisional);
                        prop_assert_eq!(cost.value, shelf.value);
                        movements.push(MovementSnapshot {
                            occurred_on: day,
                            quantity: q.checked_neg().unwrap(),
                            value: Cents(-cost.value.0),
                            unit_cost_snapshot: Some(cost.unit_cost),
                            provisional: false,
                        });
                        let after = compute_on_hand(&movements, None).unwrap();
                        prop_assert_eq!(after.quantity, StockQuantity::ZERO);
                        prop_assert_eq!(after.value_cents, Cents::ZERO);
                        prop_assert_eq!(after.unit_cost_cents, None);
                    }
                }

                // Invariant: on_hand always equals exact sum of movements, and value stays >= 0.
                let sum_qty: i64 = movements.iter().map(|m| m.quantity.scaled()).sum();
                let sum_val: i64 = movements.iter().map(|m| m.value.0).sum();
                let after = compute_on_hand(&movements, None).unwrap();
                prop_assert_eq!(after.quantity.scaled(), sum_qty);
                prop_assert_eq!(after.value_cents.0, sum_val);
                prop_assert!(after.quantity.scaled() >= 0);
                prop_assert!(after.value_cents.0 >= 0);

                day = day.succ_opt().unwrap();
            }

            // Final exact clear always brings both quantity and value to exact zero.
            let before_final = compute_on_hand(&movements, None).unwrap();
            if before_final.quantity.is_positive() {
                let shelf = ShelfState {
                    quantity: before_final.quantity,
                    value: before_final.value_cents,
                };
                let cost = cost_outbound("Widget", shelf, shelf.quantity, None, None).unwrap();
                movements.push(MovementSnapshot {
                    occurred_on: day,
                    quantity: shelf.quantity.checked_neg().unwrap(),
                    value: Cents(-cost.value.0),
                    unit_cost_snapshot: Some(cost.unit_cost),
                    provisional: false,
                });
                let after_final = compute_on_hand(&movements, None).unwrap();
                prop_assert_eq!(after_final.quantity, StockQuantity::ZERO);
                prop_assert_eq!(after_final.value_cents, Cents::ZERO);
            }
        }

        #[test]
        fn receipt_updates_weighted_average_between_old_and_new_unit_cost(
            old_qty in 1i64..=10_000i64,
            old_unit in 1i64..=100_000i64,
            new_qty in 1i64..=10_000i64,
            new_unit in 1i64..=100_000i64,
        ) {
            let q1 = StockQuantity::from_scaled(old_qty * QUANTITY_SCALE);
            let q2 = StockQuantity::from_scaled(new_qty * QUANTITY_SCALE);
            let v1 = Cents(old_qty * old_unit);
            let v2 = Cents(new_qty * new_unit);
            let movements = vec![
                MovementSnapshot {
                    occurred_on: d(2026, 1, 1),
                    quantity: q1,
                    value: v1,
                    unit_cost_snapshot: Some(Cents(old_unit)),
                    provisional: false,
                },
                MovementSnapshot {
                    occurred_on: d(2026, 1, 2),
                    quantity: q2,
                    value: v2,
                    unit_cost_snapshot: Some(Cents(new_unit)),
                    provisional: false,
                },
            ];
            let on_hand = compute_on_hand(&movements, None).unwrap();
            let avg = on_hand.unit_cost_cents.unwrap().0;
            let lo = old_unit.min(new_unit);
            let hi = old_unit.max(new_unit);
            prop_assert!(avg >= lo && avg <= hi, "avg {avg} outside [{lo}, {hi}]");
        }

        #[test]
        fn provisional_draws_preserve_sum_invariant(
            ops in prop::collection::vec(op_strategy(), 1..30),
            default_cost in 1i64..=100_000i64,
        ) {
            let mut movements: Vec<MovementSnapshot> = Vec::new();
            let mut day = d(2026, 1, 1);

            for op in ops {
                let on_hand = compute_on_hand(&movements, None).unwrap();
                let shelf = ShelfState {
                    quantity: on_hand.quantity,
                    value: on_hand.value_cents,
                };
                match op {
                    Op::Receive { qty_scaled, total_cents } => {
                        let q = StockQuantity::from_scaled(qty_scaled);
                        let v = Cents(total_cents);
                        movements.push(MovementSnapshot {
                            occurred_on: day,
                            quantity: q,
                            value: v,
                            unit_cost_snapshot: unit_cost_cents(v, q).unwrap(),
                            provisional: false,
                        });
                    }
                    Op::Issue { qty_scaled } => {
                        let q = StockQuantity::from_scaled(qty_scaled);
                        let last_pos = last_positive_unit_cost(&movements, day);
                        let cost = cost_outbound("Widget", shelf, q, last_pos, Some(Cents(default_cost))).unwrap();
                        let expected_provisional = !shelf.quantity.is_positive() || q > shelf.quantity;
                        prop_assert_eq!(cost.provisional, expected_provisional);
                        movements.push(MovementSnapshot {
                            occurred_on: day,
                            quantity: q.checked_neg().unwrap(),
                            value: Cents(-cost.value.0),
                            unit_cost_snapshot: Some(cost.unit_cost),
                            provisional: cost.provisional,
                        });
                    }
                    Op::Clear => {}
                }

                let sum_qty: i64 = movements.iter().map(|m| m.quantity.scaled()).sum();
                let sum_val: i64 = movements.iter().map(|m| m.value.0).sum();
                let after = compute_on_hand(&movements, None).unwrap();
                prop_assert_eq!(after.quantity.scaled(), sum_qty);
                prop_assert_eq!(after.value_cents.0, sum_val);
                day = day.succ_opt().unwrap();
            }
        }

        #[test]
        fn cost_adjustment_in_precedence_and_provisional_flag(
            qty_units in 1i64..=1_000i64,
            shelf_qty_units in 0i64..=1_000i64,
            shelf_unit in 1i64..=100_000i64,
            stated in prop::option::of(1i64..=100_000i64),
            default in prop::option::of(1i64..=100_000i64),
        ) {
            let qty = StockQuantity::from_scaled(qty_units * QUANTITY_SCALE);
            let shelf = ShelfState {
                quantity: StockQuantity::from_scaled(shelf_qty_units * QUANTITY_SCALE),
                value: Cents(shelf_qty_units * shelf_unit),
            };
            let res = cost_adjustment_in(
                "Condenser",
                shelf,
                qty,
                stated.map(Cents),
                default.map(Cents),
            );
            if let Some(u) = stated {
                let c = res.unwrap();
                prop_assert_eq!(c.unit_cost, Cents(u));
                prop_assert_eq!(c.value, Cents(u * qty_units));
                prop_assert!(!c.provisional);
            } else if shelf_qty_units > 0 {
                let c = res.unwrap();
                prop_assert_eq!(c.unit_cost, Cents(shelf_unit));
                prop_assert_eq!(c.value, Cents(shelf_unit * qty_units));
                prop_assert!(!c.provisional);
            } else if let Some(d_cost) = default {
                let c = res.unwrap();
                prop_assert_eq!(c.unit_cost, Cents(d_cost));
                prop_assert_eq!(c.value, Cents(d_cost * qty_units));
                prop_assert!(c.provisional);
            } else {
                prop_assert!(
                    matches!(res, Err(CostingError::NoCostBasis { .. })),
                    "expected NoCostBasis, got {res:?}"
                );
            }
        }
    }

    #[test]
    fn cost_adjustment_in_edge_cases() {
        let shelf = ShelfState {
            quantity: qty("10"),
            value: Cents(1_200_000),
        };
        // Stated unit cost overrides shelf average and is not provisional.
        let stated = cost_adjustment_in("Condenser", shelf, qty("2"), Some(Cents(90_000)), None).unwrap();
        assert_eq!(stated.value, Cents(180_000));
        assert_eq!(stated.unit_cost, Cents(90_000));
        assert!(!stated.provisional);

        // Shelf average is used when no stated cost is given and is NOT provisional.
        let from_shelf = cost_adjustment_in("Condenser", shelf, qty("2"), None, Some(Cents(50_000))).unwrap();
        assert_eq!(from_shelf.value, Cents(240_000));
        assert_eq!(from_shelf.unit_cost, Cents(120_000));
        assert!(!from_shelf.provisional);

        // Empty shelf falls back to default cost and IS provisional.
        let from_default =
            cost_adjustment_in("Condenser", ShelfState::EMPTY, qty("2"), None, Some(Cents(99_000))).unwrap();
        assert_eq!(from_default.value, Cents(198_000));
        assert_eq!(from_default.unit_cost, Cents(99_000));
        assert!(from_default.provisional);

        // Empty shelf with no basis refuses.
        assert!(matches!(
            cost_adjustment_in("Condenser", ShelfState::EMPTY, qty("2"), None, None),
            Err(CostingError::NoCostBasis { .. })
        ));

        // Non-positive stated unit cost refuses.
        assert!(matches!(
            cost_adjustment_in("Condenser", shelf, qty("2"), Some(Cents(0)), None),
            Err(CostingError::NonPositiveUnitCost)
        ));
    }
}
