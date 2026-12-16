//! Loans: terms validation, amortization schedule generation, direction
//! mirroring (borrowed vs. lent), and agent summary calculations.
//!
//! Pure domain rules: no I/O, no clock, no database.
//!
//! ## Rate representation
//!
//! `annual_rate_millipercent` follows the legacy Rails schema convention: thousandths of
//! a percent (`1 / 100_000`). For example, `6_500` represents `6.50%`
//! (`6_500 / 100_000 = 0.065`) and `6_080` represents `6.08%`.
//!
//! ## Rounding rule
//!
//! All money is integer [`Cents`] and all schedule arithmetic runs in exact
//! integer / fixed-point arithmetic (no floating-point numbers):
//!
//! - **Period interest** is computed as an exact rational in `i128` and rounded
//!   **half away from zero** to the nearest cent (matching Ruby's `Float#round`
//!   default used by Rails):
//!   - `thirty_360`: `round(balance * annual_rate_millipercent / 1_200_000)`
//!   - `actual_365`: `round(balance * annual_rate_millipercent * days / 36_500_000)`
//!   - `actual_360`: `round(balance * annual_rate_millipercent * days / 36_000_000)`
//! - **Level amortizing payment (PMT)** uses the 30/360 monthly rate
//!   `r = annual_rate_millipercent / 1_200_000` over `amortization_months` with Q96
//!   fixed-point exponentiation of `(1 + r)^(-n)` (~28 decimal digits of
//!   precision), rounded **half away from zero** to the nearest cent.
//! - **Final period** absorbs any remaining balance (rounding drift or balloon)
//!   so `sum(principal_minor)` across regular periods equals the balance
//!   entering amortization and `ending_balance_minor` reaches `0`.

use std::collections::HashSet;
use std::fmt;
use std::str::FromStr;

use chrono::{Days, Months, NaiveDate};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::Cents;
use crate::account::AccountType;
use crate::ledger::{JournalLine, Side};

/// Maximum character length of a loan name or lender name.
pub const MAX_NAME_CHARS: usize = 200;

/// Maximum character length of loan notes.
pub const MAX_NOTES_CHARS: usize = 5_000;

/// Maximum periods allowed when generating an override-payment schedule.
pub const MAX_OVERRIDE_PERIODS: i32 = 600;

/// Default look-ahead horizon (in days) for `loan.get` `unpaid_periods`.
pub const DEFAULT_UNPAID_HORIZON_DAYS: u64 = 31;

/// Denominator converting `annual_rate_millipercent` (thousandths of a percent) to a
/// fractional annual rate.
const RATE_SCALE: u128 = 100_000;

/// Monthly rate denominator for 30/360 (`100_000 * 12`).
const THIRTY_360_DENOM: u128 = RATE_SCALE * 12;

/// Daily rate denominator for Actual/365 (`100_000 * 365`).
const ACTUAL_365_DENOM: u128 = RATE_SCALE * 365;

/// Daily rate denominator for Actual/360 (`100_000 * 360`).
const ACTUAL_360_DENOM: u128 = RATE_SCALE * 360;

/// Q96 fixed-point `1.0` (`2^96`), giving ~28.9 decimal digits of precision.
const ONE_Q96: u128 = 1u128 << 96;

/// Which side of the loan the company sits on.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LoanDirection {
    /// The company owes the money (liability payable, interest expense, money out).
    #[default]
    Borrowed,
    /// The company is owed the money (asset note receivable, interest income, money in).
    Lent,
}

impl LoanDirection {
    pub const fn as_str(self) -> &'static str {
        match self {
            LoanDirection::Borrowed => "borrowed",
            LoanDirection::Lent => "lent",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "borrowed" => Some(LoanDirection::Borrowed),
            "lent" => Some(LoanDirection::Lent),
            _ => None,
        }
    }

    pub const fn from_rails_enum(v: i32) -> Option<Self> {
        match v {
            0 => Some(LoanDirection::Borrowed),
            1 => Some(LoanDirection::Lent),
            _ => None,
        }
    }
}

impl fmt::Display for LoanDirection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for LoanDirection {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| format!("unknown loan direction: {s:?}"))
    }
}

/// Lifecycle state of a loan: `draft -> active -> closed`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LoanStatus {
    #[default]
    Draft,
    Active,
    Closed,
}

impl LoanStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            LoanStatus::Draft => "draft",
            LoanStatus::Active => "active",
            LoanStatus::Closed => "closed",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "draft" => Some(LoanStatus::Draft),
            "active" => Some(LoanStatus::Active),
            "closed" => Some(LoanStatus::Closed),
            _ => None,
        }
    }

    pub const fn from_rails_enum(v: i32) -> Option<Self> {
        match v {
            0 => Some(LoanStatus::Draft),
            1 => Some(LoanStatus::Active),
            2 => Some(LoanStatus::Closed),
            _ => None,
        }
    }

    /// Returns `true` when the loan is live (`active` or `closed`) and its
    /// schedule-driving terms are locked.
    pub const fn is_locked(self) -> bool {
        matches!(self, LoanStatus::Active | LoanStatus::Closed)
    }
}

impl fmt::Display for LoanStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for LoanStatus {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| format!("unknown loan status: {s:?}"))
    }
}

/// Day-count convention for periodic interest accrual.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum DayCountConvention {
    /// Monthly rate `annual_rate / 12` regardless of calendar month length.
    #[default]
    #[serde(rename = "thirty_360")]
    Thirty360,
    /// Actual calendar days in the period at `annual_rate / 365`.
    #[serde(rename = "actual_365")]
    Actual365,
    /// Actual calendar days in the period at `annual_rate / 360`.
    #[serde(rename = "actual_360")]
    Actual360,
}

impl DayCountConvention {
    pub const fn as_str(self) -> &'static str {
        match self {
            DayCountConvention::Thirty360 => "thirty_360",
            DayCountConvention::Actual365 => "actual_365",
            DayCountConvention::Actual360 => "actual_360",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "thirty_360" => Some(DayCountConvention::Thirty360),
            "actual_365" => Some(DayCountConvention::Actual365),
            "actual_360" => Some(DayCountConvention::Actual360),
            _ => None,
        }
    }

    pub const fn from_rails_enum(v: i32) -> Option<Self> {
        match v {
            0 => Some(DayCountConvention::Thirty360),
            1 => Some(DayCountConvention::Actual365),
            2 => Some(DayCountConvention::Actual360),
            _ => None,
        }
    }

    pub const fn uses_actual_days(self) -> bool {
        matches!(self, DayCountConvention::Actual365 | DayCountConvention::Actual360)
    }
}

impl fmt::Display for DayCountConvention {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for DayCountConvention {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| format!("unknown day_count_convention: {s:?}"))
    }
}

/// Pure validation or schedule-generation error with a stable error code.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct LoanError {
    pub code: &'static str,
    pub message: String,
}

impl LoanError {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

/// Complete set of loan terms validated before persisting or generating a
/// schedule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoanTerms {
    pub name: String,
    pub lender_name: Option<String>,
    pub direction: LoanDirection,
    pub day_count_convention: DayCountConvention,
    pub principal_minor: Cents,
    pub annual_rate_millipercent: i32,
    pub term_months: Option<i32>,
    pub interest_only_months: i32,
    pub amortization_months: Option<i32>,
    pub origination_date: NaiveDate,
    pub first_payment_date: NaiveDate,
    pub original_amount_minor: Option<Cents>,
    pub stub_interest_minor: Option<Cents>,
    pub stub_interest_date: Option<NaiveDate>,
    pub payment_override_minor: Option<Cents>,
    pub checkpoint_date: Option<NaiveDate>,
    pub monthly_escrow_minor: Option<Cents>,
    pub escrow_checkpoint_minor: Option<Cents>,
    pub has_escrow_account: bool,
    pub notes: Option<String>,
}

impl LoanTerms {
    /// True when the loan is an existing loan entered from a balance checkpoint
    /// with a fixed statement payment.
    pub fn is_existing_loan(&self) -> bool {
        self.payment_override_minor.is_some()
    }

    pub fn has_escrow(&self) -> bool {
        self.monthly_escrow_minor.is_some_and(Cents::is_positive)
    }
}

/// Account types checked against the loan's direction rules.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LoanAccountTypes {
    pub liability_account_type: AccountType,
    pub interest_account_type: AccountType,
    pub has_escrow_account: bool,
}

/// One generated amortization schedule period.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SchedulePeriod {
    pub period_number: i32,
    pub due_date: NaiveDate,
    pub beginning_balance_minor: Cents,
    pub payment_minor: Cents,
    pub interest_minor: Cents,
    pub principal_minor: Cents,
    pub ending_balance_minor: Cents,
}

/// Output of [`generate_schedule`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GeneratedSchedule {
    /// Level periodic P&I payment (or the override payment for existing loans).
    pub payment_minor: Cents,
    /// Schedule periods ordered by `period_number` ascending.
    pub periods: Vec<SchedulePeriod>,
}

/// Validates loan terms (independent of account types).
pub fn validate_terms(terms: &LoanTerms) -> Result<(), LoanError> {
    let trimmed_name = terms.name.trim();
    if trimmed_name.is_empty() {
        return Err(LoanError::new("invalid_name", "name is required"));
    }
    if trimmed_name.chars().count() > MAX_NAME_CHARS {
        return Err(LoanError::new(
            "invalid_name",
            format!("name must be at most {MAX_NAME_CHARS} characters"),
        ));
    }
    if let Some(ref lender) = terms.lender_name
        && lender.trim().chars().count() > MAX_NAME_CHARS
    {
        return Err(LoanError::new(
            "invalid_lender_name",
            format!("lender_name must be at most {MAX_NAME_CHARS} characters"),
        ));
    }
    if let Some(ref notes) = terms.notes
        && notes.chars().count() > MAX_NOTES_CHARS
    {
        return Err(LoanError::new(
            "invalid_notes",
            format!("notes must be at most {MAX_NOTES_CHARS} characters"),
        ));
    }

    if !terms.principal_minor.is_positive() {
        return Err(LoanError::new("invalid_principal", "principal_minor must be positive"));
    }
    if terms.annual_rate_millipercent <= 0 {
        return Err(LoanError::new(
            "invalid_rate",
            "annual_rate_millipercent must be positive",
        ));
    }
    if terms.first_payment_date <= terms.origination_date {
        return Err(LoanError::new(
            "invalid_first_payment_date",
            "first_payment_date must be after origination_date",
        ));
    }

    if let Some(orig) = terms.original_amount_minor
        && orig.is_negative()
    {
        return Err(LoanError::new(
            "invalid_original_amount",
            "original_amount_minor must be non-negative",
        ));
    }

    if let Some(stub) = terms.stub_interest_minor {
        if stub.is_negative() {
            return Err(LoanError::new(
                "invalid_stub_interest",
                "stub_interest_minor must be non-negative",
            ));
        }
        if stub.is_positive() && terms.stub_interest_date.is_none() {
            return Err(LoanError::new(
                "stub_interest_date_required",
                "stub_interest_date is required when stub_interest_minor is positive",
            ));
        }
    }

    if let Some(override_pmt) = terms.payment_override_minor {
        if !override_pmt.is_positive() {
            return Err(LoanError::new(
                "invalid_payment_override",
                "payment_override_minor must be positive",
            ));
        }
        if terms.checkpoint_date.is_none() {
            return Err(LoanError::new(
                "checkpoint_date_required",
                "checkpoint_date is required when payment_override_minor is provided",
            ));
        }
    }

    if let Some(escrow) = terms.monthly_escrow_minor {
        if !escrow.is_positive() {
            return Err(LoanError::new(
                "invalid_monthly_escrow",
                "monthly_escrow_minor must be positive",
            ));
        }
        if !terms.has_escrow_account {
            return Err(LoanError::new(
                "escrow_account_required",
                "escrow_account_id is required when monthly_escrow_minor is provided",
            ));
        }
    }

    if let Some(ec) = terms.escrow_checkpoint_minor
        && ec.is_negative()
    {
        return Err(LoanError::new(
            "invalid_escrow_checkpoint",
            "escrow_checkpoint_minor must be non-negative",
        ));
    }

    if terms.direction == LoanDirection::Lent
        && (terms.monthly_escrow_minor.is_some()
            || terms.has_escrow_account
            || terms.escrow_checkpoint_minor.is_some_and(Cents::is_positive))
    {
        return Err(LoanError::new(
            "escrow_not_supported_for_lent_loan",
            "escrow isn't supported on a loan you lent",
        ));
    }

    if terms.interest_only_months < 0 {
        return Err(LoanError::new(
            "invalid_interest_only_months",
            "interest_only_months must be non-negative",
        ));
    }
    if let Some(am) = terms.amortization_months
        && am <= 0
    {
        return Err(LoanError::new(
            "invalid_amortization_months",
            "amortization_months must be positive",
        ));
    }

    if terms.is_existing_loan() {
        if terms.interest_only_months > 0 {
            return Err(LoanError::new(
                "interest_only_with_override",
                "interest_only_months can't be combined with a payment override",
            ));
        }
        if terms.amortization_months.is_some() {
            return Err(LoanError::new(
                "amortization_with_override",
                "amortization_months can't be combined with a payment override",
            ));
        }
        if let Some(tm) = terms.term_months
            && tm < 0
        {
            return Err(LoanError::new(
                "invalid_term_months",
                "term_months must be non-negative",
            ));
        }
    } else {
        let Some(term) = terms.term_months else {
            return Err(LoanError::new(
                "invalid_term_months",
                "term_months is required and must be positive",
            ));
        };
        if term <= 0 {
            return Err(LoanError::new("invalid_term_months", "term_months must be positive"));
        }
        if terms.interest_only_months >= term {
            return Err(LoanError::new(
                "interest_only_exceeds_term",
                "interest_only_months must be less than term_months",
            ));
        }
        if let Some(am) = terms.amortization_months
            && am < term - terms.interest_only_months
        {
            return Err(LoanError::new(
                "amortization_shorter_than_remaining_term",
                "amortization_months must cover at least the months left after the interest-only period",
            ));
        }
    }

    Ok(())
}

/// Validates that the mapped GL accounts match the loan's direction rules:
/// - `borrowed`: liability account must be `Liability`, interest account must be `Expense`.
/// - `lent`: liability account must be `Asset` (note receivable), interest account must be `Revenue`,
///   and no escrow account may be attached.
pub fn validate_account_types(direction: LoanDirection, accounts: LoanAccountTypes) -> Result<(), LoanError> {
    match direction {
        LoanDirection::Borrowed => {
            if accounts.liability_account_type != AccountType::Liability {
                return Err(LoanError::new(
                    "invalid_liability_account_type",
                    "liability_account must be a liability account on a borrowed loan",
                ));
            }
            if accounts.interest_account_type != AccountType::Expense {
                return Err(LoanError::new(
                    "invalid_interest_account_type",
                    "interest_account must be an expense account on a borrowed loan",
                ));
            }
        }
        LoanDirection::Lent => {
            if accounts.has_escrow_account {
                return Err(LoanError::new(
                    "escrow_not_supported_for_lent_loan",
                    "escrow isn't supported on a loan you lent",
                ));
            }
            if accounts.liability_account_type != AccountType::Asset {
                return Err(LoanError::new(
                    "invalid_liability_account_type",
                    "liability_account must be an asset (note receivable) on a loan you lent",
                ));
            }
            if accounts.interest_account_type != AccountType::Revenue {
                return Err(LoanError::new(
                    "invalid_interest_account_type",
                    "interest_account must be a revenue (income) account on a loan you lent",
                ));
            }
        }
    }
    Ok(())
}

/// Adds `months` calendar months to `date`, clamping day-of-month to the target
/// month's length (matching Ruby's `Date#>>`).
pub fn add_months(date: NaiveDate, months: u32) -> Result<NaiveDate, LoanError> {
    date.checked_add_months(Months::new(months))
        .ok_or_else(|| LoanError::new("date_overflow", "schedule date overflow"))
}

/// Subtracts `months` calendar months from `date`, clamping day-of-month to the
/// target month's length (matching Ruby's `Date#<<`).
pub fn sub_months(date: NaiveDate, months: u32) -> Result<NaiveDate, LoanError> {
    date.checked_sub_months(Months::new(months))
        .ok_or_else(|| LoanError::new("date_overflow", "schedule date underflow"))
}

/// Divides `numerator / denominator` with **half away from zero** rounding for
/// non-negative integers.
fn div_round_half_up_u128(numerator: u128, denominator: u128) -> Result<Cents, LoanError> {
    debug_assert!(denominator > 0);
    let q = numerator / denominator;
    let r = numerator % denominator;
    let rounded = if r.saturating_mul(2) >= denominator { q + 1 } else { q };
    i64::try_from(rounded)
        .map(Cents)
        .map_err(|_| LoanError::new("amount_overflow", "calculated amount exceeds Cents range"))
}

/// Exact 128×128 → 256-bit unsigned multiplication, returning `(hi, lo)`.
fn mul_wide_u128(a: u128, b: u128) -> (u128, u128) {
    let a_lo = a as u64 as u128;
    let a_hi = a >> 64;
    let b_lo = b as u64 as u128;
    let b_hi = b >> 64;

    let ll = a_lo * b_lo;
    let lh = a_lo * b_hi;
    let hl = a_hi * b_lo;
    let hh = a_hi * b_hi;

    let mid = (ll >> 64) + (lh as u64 as u128) + (hl as u64 as u128);
    let lo = (ll & u64::MAX as u128) | (mid << 64);
    let hi = hh + (lh >> 64) + (hl >> 64) + (mid >> 64);
    (hi, lo)
}

/// Exact 256-bit by 128-bit unsigned division returning `(quotient, remainder)`.
/// Requires `den > 0` and `hi < den` so the quotient fits in `u128`.
fn div_rem_u256_by_u128(hi: u128, lo: u128, den: u128) -> (u128, u128) {
    debug_assert!(den > 0 && hi < den);
    let mut rem = hi;
    let mut quot = 0u128;
    for i in (0..128).rev() {
        let bit = (lo >> i) & 1;
        let overflow = (rem >> 127) != 0;
        rem = (rem << 1) | bit;
        if overflow || rem >= den {
            rem = rem.wrapping_sub(den);
            quot |= 1u128 << i;
        }
    }
    (quot, rem)
}

/// Multiplies two Q96 fixed-point values in `[0, 2^96]`, rounding half up.
fn mul_q96(a: u128, b: u128) -> u128 {
    let (mut hi, lo) = mul_wide_u128(a, b);
    let (lo_rounded, carry) = lo.overflowing_add(1u128 << 95);
    if carry {
        hi += 1;
    }
    (hi << 32) | (lo_rounded >> 96)
}

/// Computes `base^exp` in Q96 fixed-point for `base in [0, 2^96]`.
fn pow_q96(mut base: u128, mut exp: u32) -> u128 {
    let mut acc = ONE_Q96;
    while exp > 0 {
        if (exp & 1) == 1 {
            acc = mul_q96(acc, base);
        }
        exp >>= 1;
        if exp > 0 {
            base = mul_q96(base, base);
        }
    }
    acc
}

/// Computes periodic interest in integer cents using exact integer rational
/// arithmetic, rounded half away from zero.
pub fn period_interest_cents(
    balance: Cents,
    annual_rate_millipercent: i32,
    convention: DayCountConvention,
    period_start: NaiveDate,
    period_end: NaiveDate,
) -> Result<Cents, LoanError> {
    if balance.0 <= 0 {
        return Ok(Cents::ZERO);
    }
    let bal = balance.0 as u128;
    let bps = annual_rate_millipercent as u128;
    match convention {
        DayCountConvention::Thirty360 => {
            let num = bal
                .checked_mul(bps)
                .ok_or_else(|| LoanError::new("amount_overflow", "interest calculation overflow"))?;
            div_round_half_up_u128(num, THIRTY_360_DENOM)
        }
        DayCountConvention::Actual365 | DayCountConvention::Actual360 => {
            let days_i64 = (period_end - period_start).num_days();
            if days_i64 <= 0 {
                return Ok(Cents::ZERO);
            }
            let days = days_i64 as u128;
            let denom = if convention == DayCountConvention::Actual360 {
                ACTUAL_360_DENOM
            } else {
                ACTUAL_365_DENOM
            };
            let num = bal
                .checked_mul(bps)
                .and_then(|v| v.checked_mul(days))
                .ok_or_else(|| LoanError::new("amount_overflow", "interest calculation overflow"))?;
            div_round_half_up_u128(num, denom)
        }
    }
}

/// Computes the level amortizing payment (PMT) in integer cents using the
/// 30/360 monthly rate `r = annual_rate_millipercent / 1_200_000` over `months`,
/// rounded half away from zero with zero floating-point arithmetic.
pub fn amortizing_payment_cents(
    principal_after_deferral: Cents,
    annual_rate_millipercent: i32,
    months: i32,
) -> Result<Cents, LoanError> {
    if !principal_after_deferral.is_positive() {
        return Err(LoanError::new("invalid_principal", "principal must be positive"));
    }
    if annual_rate_millipercent <= 0 {
        return Err(LoanError::new(
            "invalid_rate",
            "annual_rate_millipercent must be positive",
        ));
    }
    if months <= 0 {
        return Err(LoanError::new(
            "invalid_amortization_months",
            "amortization months must be positive",
        ));
    }

    let p = principal_after_deferral.0 as u128;
    let n_rate = annual_rate_millipercent as u128;

    // Single-period payoff: PMT = P * (1 + r) = P + round(P * r).
    if months == 1 {
        let interest = div_round_half_up_u128(
            p.checked_mul(n_rate)
                .ok_or_else(|| LoanError::new("amount_overflow", "PMT calculation overflow"))?,
            THIRTY_360_DENOM,
        )?;
        return principal_after_deferral
            .checked_add(interest)
            .ok_or_else(|| LoanError::new("amount_overflow", "PMT calculation overflow"));
    }

    // d = 1 / (1 + r) = D / (D + bps), represented in Q96 fixed-point.
    // D * 2^96 = 1_200_000 * 2^96 < 2^117 < 2^128, so this never overflows u128.
    let d_plus_n = THIRTY_360_DENOM + n_rate;
    let d_num = THIRTY_360_DENOM << 96;
    let d_q96 = (d_num + (d_plus_n / 2)) / d_plus_n;

    let d_pow_n = pow_q96(d_q96, months as u32);
    let one_minus_d_pow = ONE_Q96.saturating_sub(d_pow_n);
    if one_minus_d_pow == 0 {
        return Err(LoanError::new(
            "invalid_rate",
            "rate and amortization period produce a degenerate payment",
        ));
    }

    // PMT = round( (P * bps * 2^96) / (D * (1 - d^n)) )
    let p_times_n = p
        .checked_mul(n_rate)
        .ok_or_else(|| LoanError::new("amount_overflow", "PMT calculation overflow"))?;
    let (num_hi, num_lo) = mul_wide_u128(p_times_n, ONE_Q96);
    let denom = THIRTY_360_DENOM
        .checked_mul(one_minus_d_pow)
        .ok_or_else(|| LoanError::new("amount_overflow", "PMT calculation overflow"))?;
    if num_hi >= denom {
        return Err(LoanError::new("amount_overflow", "PMT exceeds Cents range"));
    }
    let (q, r) = div_rem_u256_by_u128(num_hi, num_lo, denom);
    let rounded = if r.saturating_mul(2) >= denom { q + 1 } else { q };
    i64::try_from(rounded)
        .map(Cents)
        .map_err(|_| LoanError::new("amount_overflow", "PMT exceeds Cents range"))
}

/// Counts whole deferral months between `origination_date` and the start of the
/// first regular period (`first_payment_date << 1`).
///
/// Counts whole months rather than calendar-month differences so a loan funded
/// Sep 30 and first due Nov 1 (or funded Jan 15 and first due Mar 1) has `0`
/// deferral months.
pub fn deferral_months(origination_date: NaiveDate, first_payment_date: NaiveDate) -> Result<u32, LoanError> {
    let regular_start = sub_months(first_payment_date, 1)?;
    let mut months = 0u32;
    while add_months(origination_date, months + 1)? <= regular_start {
        months += 1;
        if months > 600 {
            return Err(LoanError::new(
                "deferral_exceeded_max_months",
                "deferral period exceeded 600 months",
            ));
        }
    }
    Ok(months)
}

/// Generates the full amortization schedule from validated [`LoanTerms`].
pub fn generate_schedule(terms: &LoanTerms) -> Result<GeneratedSchedule, LoanError> {
    validate_terms(terms)?;

    if terms.is_existing_loan() {
        build_override_schedule(terms)
    } else {
        build_pmt_schedule(terms)
    }
}

fn build_pmt_schedule(terms: &LoanTerms) -> Result<GeneratedSchedule, LoanError> {
    let term = terms
        .term_months
        .ok_or_else(|| LoanError::new("invalid_term_months", "term_months must be positive"))?;
    let io_months = terms.interest_only_months;
    let amort_months = terms.amortization_months.unwrap_or(term - io_months);

    let gap = deferral_months(terms.origination_date, terms.first_payment_date)?;

    let mut rows = Vec::with_capacity((term as usize) + (gap as usize) + 1);

    // Deferral periods (negative period numbers: -gap ..= -1) where interest
    // accrues and capitalizes into the balance.
    let mut balance_after_deferral = terms.principal_minor;
    if gap > 0 {
        let mut current_date = terms.origination_date;
        for i in 0..gap {
            let next_date = add_months(terms.origination_date, i + 1)?;
            let interest = period_interest_cents(
                balance_after_deferral,
                terms.annual_rate_millipercent,
                terms.day_count_convention,
                current_date,
                next_date,
            )?;
            let ending = balance_after_deferral
                .checked_add(interest)
                .ok_or_else(|| LoanError::new("amount_overflow", "capitalized balance overflow"))?;
            rows.push(SchedulePeriod {
                period_number: -((gap - i) as i32),
                due_date: next_date,
                beginning_balance_minor: balance_after_deferral,
                payment_minor: Cents::ZERO,
                interest_minor: interest,
                principal_minor: Cents::ZERO,
                ending_balance_minor: ending,
            });
            balance_after_deferral = ending;
            current_date = next_date;
        }
    }

    // Period 0 (prepaid stub interest at closing), if positive.
    if let Some(stub) = terms.stub_interest_minor
        && stub.is_positive()
    {
        let stub_date = terms
            .stub_interest_date
            .ok_or_else(|| LoanError::new("stub_interest_date_required", "stub_interest_date is required"))?;
        rows.push(SchedulePeriod {
            period_number: 0,
            due_date: stub_date,
            beginning_balance_minor: terms.principal_minor,
            payment_minor: stub,
            interest_minor: stub,
            principal_minor: Cents::ZERO,
            ending_balance_minor: terms.principal_minor,
        });
    }

    let payment_cents = amortizing_payment_cents(balance_after_deferral, terms.annual_rate_millipercent, amort_months)?;

    // Regular periods 1..=term.
    let mut beginning_balance = balance_after_deferral;
    let mut due_date = terms.first_payment_date;
    let mut prev_due_date = if gap > 0 {
        add_months(terms.origination_date, gap)?
    } else {
        sub_months(terms.first_payment_date, 1)?
    };

    for i in 0..term {
        let period_number = i + 1;
        let is_final = period_number == term;

        let interest_cents = period_interest_cents(
            beginning_balance,
            terms.annual_rate_millipercent,
            terms.day_count_convention,
            prev_due_date,
            due_date,
        )?;

        let (principal_cents, period_payment) = if is_final {
            let principal = beginning_balance;
            let payment = principal
                .checked_add(interest_cents)
                .ok_or_else(|| LoanError::new("amount_overflow", "final payment overflow"))?;
            (principal, payment)
        } else if period_number <= io_months {
            (Cents::ZERO, interest_cents)
        } else {
            let principal = payment_cents
                .checked_sub(interest_cents)
                .ok_or_else(|| LoanError::new("amount_overflow", "principal calculation overflow"))?;
            (principal, payment_cents)
        };

        let ending_balance = beginning_balance
            .checked_sub(principal_cents)
            .ok_or_else(|| LoanError::new("amount_overflow", "ending balance overflow"))?;

        rows.push(SchedulePeriod {
            period_number,
            due_date,
            beginning_balance_minor: beginning_balance,
            payment_minor: period_payment,
            interest_minor: interest_cents,
            principal_minor: principal_cents,
            ending_balance_minor: ending_balance,
        });

        beginning_balance = ending_balance;
        prev_due_date = due_date;
        due_date = add_months(terms.first_payment_date, period_number as u32)?;
    }

    rows.sort_by_key(|r| r.period_number);

    Ok(GeneratedSchedule {
        payment_minor: payment_cents,
        periods: rows,
    })
}

fn build_override_schedule(terms: &LoanTerms) -> Result<GeneratedSchedule, LoanError> {
    let override_payment = terms
        .payment_override_minor
        .ok_or_else(|| LoanError::new("invalid_payment_override", "payment_override_minor must be positive"))?;

    let mut rows = Vec::new();
    let mut beginning_balance = terms.principal_minor;
    let mut due_date = terms.first_payment_date;
    let mut prev_due_date = sub_months(due_date, 1)?;
    let mut period_number = 0i32;

    loop {
        period_number += 1;
        let interest_cents = period_interest_cents(
            beginning_balance,
            terms.annual_rate_millipercent,
            terms.day_count_convention,
            prev_due_date,
            due_date,
        )?;

        if period_number == 1 && (override_payment - interest_cents) <= Cents::ZERO {
            return Err(LoanError::new(
                "payment_does_not_cover_interest",
                "Payment does not cover interest",
            ));
        }

        let (principal_cents, period_payment) =
            if beginning_balance <= interest_cents || beginning_balance <= (override_payment - interest_cents) {
                let principal = beginning_balance;
                let payment = principal
                    .checked_add(interest_cents)
                    .ok_or_else(|| LoanError::new("amount_overflow", "final payment overflow"))?;
                (principal, payment)
            } else {
                (override_payment - interest_cents, override_payment)
            };

        let ending_balance = beginning_balance - principal_cents;

        rows.push(SchedulePeriod {
            period_number,
            due_date,
            beginning_balance_minor: beginning_balance,
            payment_minor: period_payment,
            interest_minor: interest_cents,
            principal_minor: principal_cents,
            ending_balance_minor: ending_balance,
        });

        beginning_balance = ending_balance;
        prev_due_date = due_date;
        due_date = add_months(terms.first_payment_date, period_number as u32)?;

        if beginning_balance <= Cents::ZERO {
            break;
        }
        if period_number >= MAX_OVERRIDE_PERIODS {
            return Err(LoanError::new(
                "schedule_exceeded_max_periods",
                "Schedule exceeded 600 periods",
            ));
        }
    }

    Ok(GeneratedSchedule {
        payment_minor: override_payment,
        periods: rows,
    })
}

/// Maps borrower-side journal line memos to lender-side memos when a loan has
/// `direction == LoanDirection::Lent`.
pub fn lent_memo(memo: &str) -> &str {
    match memo {
        "Interest expense" => "Interest income",
        "Principal repayment" => "Principal received",
        "Principal paydown" => "Principal paydown received",
        "Cash disbursement" => "Cash received",
        "Prepaid interest at closing" => "Interest received at closing",
        "Loan payable opening balance" => "Loan receivable opening balance",
        other => other,
    }
}

/// Orients borrower-side journal lines for the loan's direction.
///
/// For `Borrowed`, lines are returned unchanged. For `Lent`, every debit
/// becomes a credit (and vice versa) and borrower memos are rewritten via
/// [`lent_memo`].
pub fn orient_lines(direction: LoanDirection, lines: Vec<JournalLine>) -> Vec<JournalLine> {
    if direction == LoanDirection::Borrowed {
        return lines;
    }
    lines
        .into_iter()
        .map(|line| JournalLine {
            account_id: line.account_id,
            side: match line.side {
                Side::Debit => Side::Credit,
                Side::Credit => Side::Debit,
            },
            amount: line.amount,
            memo: line.memo.map(|m| lent_memo(&m).to_owned()),
        })
        .collect()
}

/// Inputs required to build the activation opening snapshot journal lines for
/// an existing loan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ActivationOpeningInput {
    pub direction: LoanDirection,
    pub principal_minor: Cents,
    pub liability_account_id: Uuid,
    pub escrow_checkpoint_minor: Option<Cents>,
    pub escrow_account_id: Option<Uuid>,
    pub opening_equity_account_id: Option<Uuid>,
}

/// Computes the signed opening-equity plug (`principal - escrow_checkpoint`)
/// needed for an existing loan's activation opening entry.
pub fn activation_opening_equity_plug(
    principal_minor: Cents,
    escrow_checkpoint_minor: Option<Cents>,
    escrow_account_id: Option<Uuid>,
) -> Cents {
    let escrow = match (escrow_checkpoint_minor, escrow_account_id) {
        (Some(amt), Some(_)) if amt.is_positive() => amt,
        _ => Cents::ZERO,
    };
    principal_minor - escrow
}

/// Builds the balanced activation opening-snapshot journal lines for an
/// existing loan:
///
/// From the borrower's perspective:
/// - `Dr` Escrow asset (when `escrow_checkpoint_minor > 0` and `escrow_account_id` is set)
/// - `Cr` Loan payable (`principal_minor`)
/// - `Dr` / `Cr` Opening Equity plug (`principal_minor - escrow_checkpoint_minor`)
///
/// Then mirrored via [`orient_lines`] for a `lent` loan.
pub fn build_activation_opening_lines(input: ActivationOpeningInput) -> Result<Vec<JournalLine>, LoanError> {
    if !input.principal_minor.is_positive() {
        return Err(LoanError::new("invalid_principal", "principal_minor must be positive"));
    }

    let mut lines = Vec::with_capacity(3);

    let escrow_amt = match (input.escrow_checkpoint_minor, input.escrow_account_id) {
        (Some(amt), Some(escrow_id)) if amt.is_positive() => {
            lines.push(JournalLine {
                account_id: escrow_id,
                side: Side::Debit,
                amount: amt,
                memo: Some("Escrow asset opening balance".to_owned()),
            });
            amt
        }
        _ => Cents::ZERO,
    };

    lines.push(JournalLine {
        account_id: input.liability_account_id,
        side: Side::Credit,
        amount: input.principal_minor,
        memo: Some("Loan payable opening balance".to_owned()),
    });

    let equity_plug = input.principal_minor - escrow_amt;
    if !equity_plug.is_zero() {
        let oe_id = input.opening_equity_account_id.ok_or_else(|| {
            LoanError::new(
                "opening_equity_missing",
                "opening_equity_account_id is required when opening plug is non-zero",
            )
        })?;
        if equity_plug.is_positive() {
            lines.push(JournalLine {
                account_id: oe_id,
                side: Side::Debit,
                amount: equity_plug,
                memo: Some("Opening equity".to_owned()),
            });
        } else {
            lines.push(JournalLine {
                account_id: oe_id,
                side: Side::Credit,
                amount: -equity_plug,
                memo: Some("Opening equity".to_owned()),
            });
        }
    }

    Ok(orient_lines(input.direction, lines))
}

/// Expected total cash for one schedule period: P&I plus escrow (period 0
/// never includes escrow).
pub fn expected_period_total(period: &SchedulePeriod, monthly_escrow_minor: Option<Cents>) -> Cents {
    let escrow = if period.period_number == 0 {
        Cents::ZERO
    } else {
        monthly_escrow_minor.filter(|e| e.is_positive()).unwrap_or(Cents::ZERO)
    };
    period.payment_minor + escrow
}

/// Summary of the next unpaid schedule period.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NextUnpaidPeriod {
    pub period_number: i32,
    pub due_date: NaiveDate,
    pub expected_total_minor: Cents,
}

/// Summary of the most recent payment (always `None` until payments land in #116).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LastPaymentSummary {
    pub period_number: i32,
    pub payment_date: NaiveDate,
    pub total_minor: Cents,
}

/// Agent-facing summary for a loan as of a given date.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LoanSummary {
    pub periods_total: usize,
    pub periods_paid: usize,
    pub periods_due_unpaid: usize,
    pub due_unpaid_minor: Cents,
    pub next_unpaid: Option<NextUnpaidPeriod>,
    pub last_payment: Option<LastPaymentSummary>,
    pub monthly_escrow_minor: Cents,
    pub remaining_balance_minor: Cents,
}

/// One unpaid schedule period within the requested `until` horizon.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UnpaidPeriodView {
    pub period_number: i32,
    pub due_date: NaiveDate,
    pub overdue: bool,
    pub interest_minor: Cents,
    pub principal_minor: Cents,
    pub escrow_minor: Cents,
    pub expected_total_minor: Cents,
}

/// Computes the agent summary for a loan as of `as_of`.
///
/// Until loan payments are implemented (#116), `paid_period_numbers` is empty,
/// `last_payment` is `None`, and `remaining_balance_minor` equals `principal_minor`.
pub fn compute_loan_summary(
    principal_minor: Cents,
    monthly_escrow_minor: Option<Cents>,
    periods: &[SchedulePeriod],
    paid_period_numbers: &HashSet<i32>,
    paid_principal_total: Cents,
    last_payment: Option<LastPaymentSummary>,
    as_of: NaiveDate,
) -> LoanSummary {
    let mut sorted: Vec<&SchedulePeriod> = periods.iter().collect();
    sorted.sort_by_key(|p| p.period_number);

    let unpaid: Vec<&SchedulePeriod> = sorted
        .iter()
        .copied()
        .filter(|p| !paid_period_numbers.contains(&p.period_number))
        .collect();

    let mut periods_due_unpaid = 0usize;
    let mut due_unpaid_minor = Cents::ZERO;
    for sp in &unpaid {
        if sp.due_date <= as_of {
            periods_due_unpaid += 1;
            due_unpaid_minor += expected_period_total(sp, monthly_escrow_minor);
        }
    }

    let next_unpaid = unpaid.first().map(|sp| NextUnpaidPeriod {
        period_number: sp.period_number,
        due_date: sp.due_date,
        expected_total_minor: expected_period_total(sp, monthly_escrow_minor),
    });

    LoanSummary {
        periods_total: sorted.len(),
        periods_paid: paid_period_numbers.len(),
        periods_due_unpaid,
        due_unpaid_minor,
        next_unpaid,
        last_payment,
        monthly_escrow_minor: monthly_escrow_minor.filter(|e| e.is_positive()).unwrap_or(Cents::ZERO),
        remaining_balance_minor: principal_minor - paid_principal_total,
    }
}

/// Computes the unpaid schedule periods due on or before `horizon` (which
/// defaults to `as_of + 31 days`).
pub fn compute_unpaid_periods(
    monthly_escrow_minor: Option<Cents>,
    periods: &[SchedulePeriod],
    paid_period_numbers: &HashSet<i32>,
    as_of: NaiveDate,
    until: Option<NaiveDate>,
) -> Vec<UnpaidPeriodView> {
    let horizon = until.unwrap_or_else(|| {
        as_of
            .checked_add_days(Days::new(DEFAULT_UNPAID_HORIZON_DAYS))
            .unwrap_or(as_of)
    });

    let mut sorted: Vec<&SchedulePeriod> = periods.iter().collect();
    sorted.sort_by_key(|p| p.period_number);

    sorted
        .into_iter()
        .filter(|sp| !paid_period_numbers.contains(&sp.period_number) && sp.due_date <= horizon)
        .map(|sp| {
            let expected = expected_period_total(sp, monthly_escrow_minor);
            UnpaidPeriodView {
                period_number: sp.period_number,
                due_date: sp.due_date,
                overdue: sp.due_date < as_of,
                interest_minor: sp.interest_minor,
                principal_minor: sp.principal_minor,
                escrow_minor: expected - sp.payment_minor,
                expected_total_minor: expected,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn d(y: i32, m: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, day).unwrap()
    }

    fn golden_terms() -> LoanTerms {
        LoanTerms {
            name: "Golden Fixture Loan".into(),
            lender_name: Some("First National Bank".into()),
            direction: LoanDirection::Borrowed,
            day_count_convention: DayCountConvention::Thirty360,
            principal_minor: Cents(10_000_000),
            annual_rate_millipercent: 6_500,
            term_months: Some(60),
            interest_only_months: 0,
            amortization_months: None,
            origination_date: d(2026, 1, 1),
            first_payment_date: d(2026, 2, 1),
            original_amount_minor: None,
            stub_interest_minor: None,
            stub_interest_date: None,
            payment_override_minor: None,
            checkpoint_date: None,
            monthly_escrow_minor: None,
            escrow_checkpoint_minor: None,
            has_escrow_account: false,
            notes: None,
        }
    }

    fn commercial_io_terms() -> LoanTerms {
        LoanTerms {
            name: "Commercial Note".into(),
            lender_name: Some("Commercial Bank".into()),
            direction: LoanDirection::Borrowed,
            day_count_convention: DayCountConvention::Thirty360,
            principal_minor: Cents(250_000_000), // $2,500,000
            annual_rate_millipercent: 6_080,     // 6.08%
            term_months: Some(120),
            interest_only_months: 36,
            amortization_months: Some(360),
            origination_date: d(2025, 9, 30),
            first_payment_date: d(2025, 11, 1),
            original_amount_minor: None,
            stub_interest_minor: None,
            stub_interest_date: None,
            payment_override_minor: None,
            checkpoint_date: None,
            monthly_escrow_minor: None,
            escrow_checkpoint_minor: None,
            has_escrow_account: false,
            notes: None,
        }
    }

    fn existing_mortgage_terms() -> LoanTerms {
        LoanTerms {
            name: "Existing Mortgage".into(),
            lender_name: Some("Mortgage Co".into()),
            direction: LoanDirection::Borrowed,
            day_count_convention: DayCountConvention::Thirty360,
            principal_minor: Cents(18_500_000), // $185,000 checkpoint balance
            annual_rate_millipercent: 6_500,
            term_months: Some(360),
            interest_only_months: 0,
            amortization_months: None,
            origination_date: d(2013, 3, 1),
            first_payment_date: d(2026, 4, 1),
            original_amount_minor: None,
            stub_interest_minor: None,
            stub_interest_date: None,
            payment_override_minor: Some(Cents(158_000)), // $1,580 P&I
            checkpoint_date: Some(d(2026, 3, 1)),
            monthly_escrow_minor: None,
            escrow_checkpoint_minor: None,
            has_escrow_account: false,
            notes: None,
        }
    }

    // ── Rails spec/services/books/loans/generate_schedule_spec.rb ─────────────

    #[test]
    fn day_count_convention_serde_matches_wire_strings() {
        for (variant, wire) in [
            (DayCountConvention::Thirty360, "\"thirty_360\""),
            (DayCountConvention::Actual365, "\"actual_365\""),
            (DayCountConvention::Actual360, "\"actual_360\""),
        ] {
            assert_eq!(serde_json::to_string(&variant).unwrap(), wire);
            assert_eq!(serde_json::from_str::<DayCountConvention>(wire).unwrap(), variant);
        }
    }

    #[test]
    fn golden_fixture_schedule_matches_rails_spec() {
        let terms = golden_terms();
        let sched = generate_schedule(&terms).unwrap();

        // Period count
        assert_eq!(sched.periods.len(), 60);

        // PMT(6500/100000/12, 60, 100000) = $1,956.61
        assert_eq!(sched.payment_minor, Cents(195_661));

        // First period beginning balance and interest:
        // 100000 * (6500/100000)/12 = $541.6667 -> $541.67
        let first = &sched.periods[0];
        assert_eq!(first.period_number, 1);
        assert_eq!(first.beginning_balance_minor, Cents(10_000_000));
        assert_eq!(first.interest_minor, Cents(54_167));

        // Ends with zero balance
        let last = sched.periods.last().unwrap();
        assert_eq!(last.period_number, 60);
        assert_eq!(last.ending_balance_minor, Cents::ZERO);

        // Sums all principal to original principal
        let total_principal: Cents = sched.periods.iter().map(|p| p.principal_minor).sum();
        assert_eq!(total_principal, terms.principal_minor);

        // interest + principal == payment for every period
        for sp in &sched.periods {
            assert_eq!(sp.interest_minor + sp.principal_minor, sp.payment_minor);
        }

        // Balance continuity and monotonically decreasing ending balance
        for pair in sched.periods.windows(2) {
            assert_eq!(pair[1].beginning_balance_minor, pair[0].ending_balance_minor);
            assert!(pair[1].ending_balance_minor < pair[0].ending_balance_minor);
        }

        // Due dates advance monthly from first_payment_date
        for sp in &sched.periods {
            let expected = add_months(terms.first_payment_date, (sp.period_number - 1) as u32).unwrap();
            assert_eq!(sp.due_date, expected);
        }

        // Skips period 0 when stub_interest_minor is None
        assert!(!sched.periods.iter().any(|p| p.period_number == 0));
    }

    #[test]
    fn stub_interest_generates_period_zero_matches_rails_spec() {
        let mut terms = golden_terms();
        terms.name = "Stub Interest Loan".into();
        terms.stub_interest_minor = Some(Cents(16_815));
        terms.stub_interest_date = Some(d(2026, 1, 15));

        let sched = generate_schedule(&terms).unwrap();
        assert_eq!(sched.periods.len(), 61);

        let p0 = sched.periods.iter().find(|p| p.period_number == 0).unwrap();
        assert_eq!(p0.interest_minor, Cents(16_815));
        assert_eq!(p0.payment_minor, Cents(16_815));
        assert_eq!(p0.principal_minor, Cents::ZERO);
        assert_eq!(p0.beginning_balance_minor, terms.principal_minor);
        assert_eq!(p0.ending_balance_minor, terms.principal_minor);
        assert_eq!(p0.due_date, d(2026, 1, 15));

        let regular_principal: Cents = sched
            .periods
            .iter()
            .filter(|p| p.period_number > 0)
            .map(|p| p.principal_minor)
            .sum();
        assert_eq!(regular_principal, terms.principal_minor);

        let last = sched.periods.iter().find(|p| p.period_number == 60).unwrap();
        assert_eq!(last.ending_balance_minor, Cents::ZERO);
    }

    #[test]
    fn existing_loan_override_schedule_matches_rails_spec() {
        let terms = existing_mortgage_terms();
        let sched = generate_schedule(&terms).unwrap();

        assert!(!sched.periods.is_empty());
        assert_ne!(sched.periods.len(), terms.term_months.unwrap() as usize);
        assert_eq!(sched.payment_minor, Cents(158_000));
        assert_eq!(sched.periods[0].beginning_balance_minor, Cents(18_500_000));
        assert_eq!(sched.periods.last().unwrap().ending_balance_minor, Cents::ZERO);

        let total_principal: Cents = sched.periods.iter().map(|p| p.principal_minor).sum();
        assert_eq!(total_principal, terms.principal_minor);

        for sp in &sched.periods {
            assert_eq!(sp.interest_minor + sp.principal_minor, sp.payment_minor);
            let expected = add_months(terms.first_payment_date, (sp.period_number - 1) as u32).unwrap();
            assert_eq!(sp.due_date, expected);
        }
        for pair in sched.periods.windows(2) {
            assert_eq!(pair[1].beginning_balance_minor, pair[0].ending_balance_minor);
        }
    }

    #[test]
    fn existing_loan_errors_matches_rails_spec() {
        // Missing checkpoint_date
        let mut missing_cp = existing_mortgage_terms();
        missing_cp.checkpoint_date = None;
        let err = generate_schedule(&missing_cp).unwrap_err();
        assert_eq!(err.code, "checkpoint_date_required");

        // Without override, falls back to PMT path when term_months is set
        let mut no_override = existing_mortgage_terms();
        no_override.payment_override_minor = None;
        no_override.origination_date = d(2026, 3, 1);
        no_override.first_payment_date = d(2026, 4, 1);
        assert!(generate_schedule(&no_override).is_ok());

        // Override payment too small to cover interest ($10)
        let mut tiny_override = existing_mortgage_terms();
        tiny_override.payment_override_minor = Some(Cents(1_000));
        let err = generate_schedule(&tiny_override).unwrap_err();
        assert_eq!(err.code, "payment_does_not_cover_interest");
        assert!(err.message.contains("Payment does not cover interest"));
    }

    // ── Rails spec/services/books/loans/generate_schedule_interest_only_spec.rb

    #[test]
    fn commercial_note_interest_only_and_balloon_matches_rails_spec() {
        let terms = commercial_io_terms();
        let sched = generate_schedule(&terms).unwrap();

        // First 36 periods are interest-only: $2,500,000 * 6.08% / 12 = $12,666.67
        let io: Vec<&SchedulePeriod> = sched
            .periods
            .iter()
            .filter(|p| (1..=36).contains(&p.period_number))
            .collect();
        assert_eq!(io.len(), 36);
        for p in &io {
            assert_eq!(p.principal_minor, Cents::ZERO);
            assert_eq!(p.payment_minor, Cents(1_266_667));
        }
        assert_eq!(io.last().unwrap().ending_balance_minor, Cents(250_000_000));

        // PMT(6.08%/12, 360, 2,500,000) = $15,117.59
        assert_eq!(sched.payment_minor, Cents(1_511_759));
        let p37 = sched.periods.iter().find(|p| p.period_number == 37).unwrap();
        assert_eq!(p37.payment_minor, Cents(1_511_759));
        assert_eq!(p37.principal_minor, Cents(1_511_759 - 1_266_667));

        // Period 120 balloons and pays off to zero
        assert_eq!(sched.periods.len(), 120);
        let last = sched.periods.iter().find(|p| p.period_number == 120).unwrap();
        assert_eq!(last.ending_balance_minor, Cents::ZERO);
        assert!(last.principal_minor > Cents(200_000_000));
        let total_principal: Cents = sched.periods.iter().map(|p| p.principal_minor).sum();
        assert_eq!(total_principal, Cents(250_000_000));
    }

    #[test]
    fn actual_360_accrual_matches_rails_spec() {
        let mut terms = commercial_io_terms();
        terms.day_count_convention = DayCountConvention::Actual360;
        let sched = generate_schedule(&terms).unwrap();

        // Oct 1 -> Nov 1 is 31 days: 2,500,000 * 6.08% / 360 * 31 = $13,088.89
        let p1 = sched.periods.iter().find(|p| p.period_number == 1).unwrap();
        assert_eq!(p1.interest_minor, Cents(1_308_889));

        // Feb 1 -> Mar 1 2026 is 28 days: 2,500,000 * 6.08% / 360 * 28 = $11,822.22
        let p5 = sched.periods.iter().find(|p| p.period_number == 5).unwrap();
        assert_eq!(p5.interest_minor, Cents(1_182_222));
    }

    #[test]
    fn actual_365_accrual_uses_actual_days_over_365() {
        let mut terms = golden_terms();
        terms.day_count_convention = DayCountConvention::Actual365;
        let sched = generate_schedule(&terms).unwrap();

        // Jan 1 -> Feb 1 is 31 days: 100,000 * 6.5% / 365 * 31 = $552.05479... -> $552.05
        assert_eq!(sched.periods[0].interest_minor, Cents(55_205));
        assert_eq!(sched.periods.last().unwrap().ending_balance_minor, Cents::ZERO);
        let total_principal: Cents = sched.periods.iter().map(|p| p.principal_minor).sum();
        assert_eq!(total_principal, terms.principal_minor);
    }

    #[test]
    fn interest_only_without_separate_amortization_pays_off_at_maturity_matches_rails_spec() {
        let mut terms = commercial_io_terms();
        terms.amortization_months = None;
        terms.term_months = Some(60);
        terms.interest_only_months = 12;

        let sched = generate_schedule(&terms).unwrap();
        assert_eq!(sched.periods.len(), 60);

        let level_payments: HashSet<Cents> = sched
            .periods
            .iter()
            .filter(|p| (13..=59).contains(&p.period_number))
            .map(|p| p.payment_minor)
            .collect();
        assert_eq!(level_payments.len(), 1);

        let last = sched.periods.last().unwrap();
        assert_eq!(last.ending_balance_minor, Cents::ZERO);
        assert!((last.payment_minor - sched.payment_minor).abs() <= Cents(100));
    }

    #[test]
    fn deferral_rules_match_rails_spec() {
        // Month-end closing (Sep 30) with first payment on Nov 1 -> 0 deferral periods.
        let sched = generate_schedule(&commercial_io_terms()).unwrap();
        assert_eq!(sched.periods.iter().filter(|p| p.period_number < 0).count(), 0);

        // Mid-month origination (Jan 15) with ~45-day first period (Mar 1) -> 0 deferral periods.
        let mut mid = golden_terms();
        mid.origination_date = d(2026, 1, 15);
        mid.first_payment_date = d(2026, 3, 1);
        let sched = generate_schedule(&mid).unwrap();
        assert_eq!(sched.periods.iter().filter(|p| p.period_number < 0).count(), 0);
        let p1 = sched.periods.iter().find(|p| p.period_number == 1).unwrap();
        assert_eq!(p1.beginning_balance_minor, mid.principal_minor);

        // Funded Jan 1, first payment Jan 1 next year -> 11 deferral periods, balance capitalizes.
        let mut deferred = golden_terms();
        deferred.origination_date = d(2026, 1, 1);
        deferred.first_payment_date = d(2027, 1, 1);
        let sched = generate_schedule(&deferred).unwrap();
        let def_periods: Vec<&SchedulePeriod> = sched.periods.iter().filter(|p| p.period_number < 0).collect();
        assert_eq!(def_periods.len(), 11);
        assert_eq!(def_periods[0].period_number, -11);
        assert_eq!(def_periods[10].period_number, -1);
        for dp in &def_periods {
            assert_eq!(dp.payment_minor, Cents::ZERO);
            assert_eq!(dp.principal_minor, Cents::ZERO);
            assert_eq!(dp.ending_balance_minor, dp.beginning_balance_minor + dp.interest_minor);
        }
        let p1 = sched.periods.iter().find(|p| p.period_number == 1).unwrap();
        assert!(p1.beginning_balance_minor > deferred.principal_minor);
        assert_eq!(p1.beginning_balance_minor, def_periods[10].ending_balance_minor);
        assert_eq!(sched.periods.last().unwrap().ending_balance_minor, Cents::ZERO);
        let reg_principal: Cents = sched
            .periods
            .iter()
            .filter(|p| p.period_number > 0)
            .map(|p| p.principal_minor)
            .sum();
        assert_eq!(reg_principal, p1.beginning_balance_minor);
    }

    // ── Rails spec/services/books/loans/generate_schedule_vgrid_spec.rb ───────
    //
    // Spreadsheet formula expectations for $100,000 at 6.5% over 60 months:
    // - =PMT(0.065/12, 60, -100000)         = 1956.614777... -> 195_661 cents
    // - =IPMT(0.065/12, 1, 60, -100000)     = -541.666667... ->  54_167 cents
    // - =CUMPRINC(0.065/12, 60, 100000, 1, 60, 0) = -100000.00 -> 10_000_000 cents

    #[test]
    fn vgrid_spreadsheet_formulas_match_rails_spec() {
        let sched = generate_schedule(&golden_terms()).unwrap();
        assert_eq!(sched.payment_minor, Cents(195_661));
        assert_eq!(sched.periods[0].interest_minor, Cents(54_167));
        let total_principal: Cents = sched.periods.iter().map(|p| p.principal_minor).sum();
        assert_eq!(total_principal, Cents(10_000_000));
    }

    // ── Term & account validations ────────────────────────────────────────────

    #[test]
    fn validations_reject_invalid_combinations() {
        // interest_only_months >= term_months
        let mut t = golden_terms();
        t.interest_only_months = 60;
        assert_eq!(validate_terms(&t).unwrap_err().code, "interest_only_exceeds_term");

        // amortization_months < term_months - interest_only_months
        let mut t = commercial_io_terms();
        t.amortization_months = Some(60); // 120 - 36 = 84 required
        assert_eq!(
            validate_terms(&t).unwrap_err().code,
            "amortization_shorter_than_remaining_term"
        );

        // interest_only_months combined with payment_override
        let mut t = existing_mortgage_terms();
        t.interest_only_months = 12;
        assert_eq!(validate_terms(&t).unwrap_err().code, "interest_only_with_override");

        // amortization_months combined with payment_override
        let mut t = existing_mortgage_terms();
        t.amortization_months = Some(360);
        assert_eq!(validate_terms(&t).unwrap_err().code, "amortization_with_override");

        // first_payment_date <= origination_date
        let mut t = golden_terms();
        t.first_payment_date = t.origination_date;
        assert_eq!(validate_terms(&t).unwrap_err().code, "invalid_first_payment_date");

        // stub interest requires stub date
        let mut t = golden_terms();
        t.stub_interest_minor = Some(Cents(16_815));
        t.stub_interest_date = None;
        assert_eq!(validate_terms(&t).unwrap_err().code, "stub_interest_date_required");

        // monthly escrow requires escrow account
        let mut t = golden_terms();
        t.monthly_escrow_minor = Some(Cents(23_596));
        t.has_escrow_account = false;
        assert_eq!(validate_terms(&t).unwrap_err().code, "escrow_account_required");

        // lent loan refuses escrow
        let mut t = golden_terms();
        t.direction = LoanDirection::Lent;
        t.monthly_escrow_minor = Some(Cents(10_000));
        t.has_escrow_account = true;
        assert_eq!(
            validate_terms(&t).unwrap_err().code,
            "escrow_not_supported_for_lent_loan"
        );
    }

    #[test]
    fn account_type_validation_enforces_borrowed_and_lent_shapes() {
        assert!(
            validate_account_types(
                LoanDirection::Borrowed,
                LoanAccountTypes {
                    liability_account_type: AccountType::Liability,
                    interest_account_type: AccountType::Expense,
                    has_escrow_account: true,
                }
            )
            .is_ok()
        );
        assert_eq!(
            validate_account_types(
                LoanDirection::Borrowed,
                LoanAccountTypes {
                    liability_account_type: AccountType::Asset,
                    interest_account_type: AccountType::Expense,
                    has_escrow_account: false,
                }
            )
            .unwrap_err()
            .code,
            "invalid_liability_account_type"
        );
        assert_eq!(
            validate_account_types(
                LoanDirection::Borrowed,
                LoanAccountTypes {
                    liability_account_type: AccountType::Liability,
                    interest_account_type: AccountType::Revenue,
                    has_escrow_account: false,
                }
            )
            .unwrap_err()
            .code,
            "invalid_interest_account_type"
        );

        assert!(
            validate_account_types(
                LoanDirection::Lent,
                LoanAccountTypes {
                    liability_account_type: AccountType::Asset,
                    interest_account_type: AccountType::Revenue,
                    has_escrow_account: false,
                }
            )
            .is_ok()
        );
        assert_eq!(
            validate_account_types(
                LoanDirection::Lent,
                LoanAccountTypes {
                    liability_account_type: AccountType::Liability,
                    interest_account_type: AccountType::Revenue,
                    has_escrow_account: false,
                }
            )
            .unwrap_err()
            .code,
            "invalid_liability_account_type"
        );
        assert_eq!(
            validate_account_types(
                LoanDirection::Lent,
                LoanAccountTypes {
                    liability_account_type: AccountType::Asset,
                    interest_account_type: AccountType::Expense,
                    has_escrow_account: false,
                }
            )
            .unwrap_err()
            .code,
            "invalid_interest_account_type"
        );
        assert_eq!(
            validate_account_types(
                LoanDirection::Lent,
                LoanAccountTypes {
                    liability_account_type: AccountType::Asset,
                    interest_account_type: AccountType::Revenue,
                    has_escrow_account: true,
                }
            )
            .unwrap_err()
            .code,
            "escrow_not_supported_for_lent_loan"
        );
    }

    #[test]
    fn activation_opening_lines_borrowed_and_lent_mirror() {
        let liab = Uuid::from_u128(1);
        let escrow = Uuid::from_u128(2);
        let oe = Uuid::from_u128(3);

        // Borrowed with escrow checkpoint
        let borrowed_lines = build_activation_opening_lines(ActivationOpeningInput {
            direction: LoanDirection::Borrowed,
            principal_minor: Cents(10_000_000),
            liability_account_id: liab,
            escrow_checkpoint_minor: Some(Cents(110_078)),
            escrow_account_id: Some(escrow),
            opening_equity_account_id: Some(oe),
        })
        .unwrap();
        assert_eq!(borrowed_lines.len(), 3);
        assert_eq!(borrowed_lines[0].side, Side::Debit);
        assert_eq!(borrowed_lines[0].amount, Cents(110_078));
        assert_eq!(borrowed_lines[1].side, Side::Credit);
        assert_eq!(borrowed_lines[1].amount, Cents(10_000_000));
        assert_eq!(borrowed_lines[1].memo.as_deref(), Some("Loan payable opening balance"));
        assert_eq!(borrowed_lines[2].side, Side::Debit);
        assert_eq!(borrowed_lines[2].amount, Cents(9_889_922));

        // Lent mirrors sides and memos
        let lent_lines = build_activation_opening_lines(ActivationOpeningInput {
            direction: LoanDirection::Lent,
            principal_minor: Cents(10_000_000),
            liability_account_id: liab,
            escrow_checkpoint_minor: None,
            escrow_account_id: None,
            opening_equity_account_id: Some(oe),
        })
        .unwrap();
        assert_eq!(lent_lines.len(), 2);
        assert_eq!(lent_lines[0].side, Side::Debit);
        assert_eq!(lent_lines[0].amount, Cents(10_000_000));
        assert_eq!(lent_lines[0].memo.as_deref(), Some("Loan receivable opening balance"));
        assert_eq!(lent_lines[1].side, Side::Credit);
        assert_eq!(lent_lines[1].amount, Cents(10_000_000));
        assert_eq!(lent_lines[1].memo.as_deref(), Some("Opening equity"));
    }

    #[test]
    fn rounding_half_away_from_zero_at_exact_half_cent() {
        // Balance = 1_200 cents ($12.00), rate = 500 (0.50%), 30/360:
        // 1_200 * 500 / 1_200_000 = 0.5 cents -> rounds up to 1 cent.
        let interest = period_interest_cents(
            Cents(1_200),
            500,
            DayCountConvention::Thirty360,
            d(2026, 1, 1),
            d(2026, 2, 1),
        )
        .unwrap();
        assert_eq!(interest, Cents(1));

        // 1_200 * 499 / 1_200_000 = 0.499 cents -> rounds down to 0 cents.
        let interest = period_interest_cents(
            Cents(1_200),
            499,
            DayCountConvention::Thirty360,
            d(2026, 1, 1),
            d(2026, 2, 1),
        )
        .unwrap();
        assert_eq!(interest, Cents::ZERO);
    }

    #[test]
    fn agent_summary_counts_due_unpaid_and_horizon() {
        let terms = golden_terms();
        let sched = generate_schedule(&terms).unwrap();
        let as_of = d(2026, 4, 15);
        let paid = HashSet::new();

        let summary = compute_loan_summary(
            terms.principal_minor,
            None,
            &sched.periods,
            &paid,
            Cents::ZERO,
            None,
            as_of,
        );
        assert_eq!(summary.periods_total, 60);
        assert_eq!(summary.periods_paid, 0);
        // Feb 1, Mar 1, Apr 1 are due on 2026-04-15.
        assert_eq!(summary.periods_due_unpaid, 3);
        assert_eq!(summary.due_unpaid_minor, Cents(195_661 * 3));
        assert_eq!(
            summary.next_unpaid,
            Some(NextUnpaidPeriod {
                period_number: 1,
                due_date: d(2026, 2, 1),
                expected_total_minor: Cents(195_661),
            })
        );
        assert!(summary.last_payment.is_none());
        assert_eq!(summary.remaining_balance_minor, Cents(10_000_000));

        let unpaid = compute_unpaid_periods(None, &sched.periods, &paid, as_of, None);
        // Default horizon is 31 days out (May 16): Feb, Mar, Apr, May.
        let nums: Vec<i32> = unpaid.iter().map(|p| p.period_number).collect();
        assert_eq!(nums, vec![1, 2, 3, 4]);
        assert!(unpaid[0].overdue);
        assert!(!unpaid[3].overdue);
        assert_eq!(unpaid[0].expected_total_minor, Cents(195_661));
        assert_eq!(unpaid[0].escrow_minor, Cents::ZERO);
    }

    proptest! {
        #[test]
        fn wide_mul_div_round_trips(a in 1u128..1_000_000_000_000_000_000u128, b in 1u128..1_000_000_000_000_000_000u128) {
            let (hi, lo) = mul_wide_u128(a, b);
            let (q, r) = div_rem_u256_by_u128(hi, lo, b);
            prop_assert_eq!(q, a);
            prop_assert_eq!(r, 0);
        }

        #[test]
        fn standard_pmt_schedule_invariants_hold(
            principal in 10_000i64..100_000_000i64,
            rate_bps in 100i32..25_000i32,
            term in 1i32..240i32,
            conv_idx in 0u8..3u8,
        ) {
            let conv = match conv_idx {
                0 => DayCountConvention::Thirty360,
                1 => DayCountConvention::Actual365,
                _ => DayCountConvention::Actual360,
            };
            let mut terms = golden_terms();
            terms.principal_minor = Cents(principal);
            terms.annual_rate_millipercent = rate_bps;
            terms.term_months = Some(term);
            terms.day_count_convention = conv;

            let sched = generate_schedule(&terms).unwrap();
            prop_assert_eq!(sched.periods.len(), term as usize);
            prop_assert_eq!(sched.periods[0].beginning_balance_minor, Cents(principal));
            prop_assert_eq!(sched.periods.last().unwrap().ending_balance_minor, Cents::ZERO);

            let total_principal: Cents = sched.periods.iter().map(|p| p.principal_minor).sum();
            prop_assert_eq!(total_principal, Cents(principal));

            for sp in &sched.periods {
                prop_assert_eq!(sp.interest_minor + sp.principal_minor, sp.payment_minor);
            }
            for pair in sched.periods.windows(2) {
                prop_assert_eq!(pair[1].beginning_balance_minor, pair[0].ending_balance_minor);
            }
        }
    }
}
