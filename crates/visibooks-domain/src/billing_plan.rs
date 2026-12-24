//! Pure domain rules for billing plans and scheduled invoices (issue #82).
//!
//! No I/O, no clock, no database.
//!
//! ## Escalation rounding rule
//!
//! Percentage escalation compounds over whole escalation intervals since the
//! segment's start month using exact `i128` integer arithmetic (zero floats):
//!
//! - Rates are stored as [`EscalationPercentage`] in parts per million of the
//!   base amount (ten-thousandths of a percent: `1% = 10_000`, `3.5% = 35_000`,
//!   `0.0001% = 1`, matching Rails `decimal(8, 4)` exactly).
//! - At each compounding interval `k`, the amount is escalated and rounded
//!   **half up** to the nearest cent:
//!   `next_cents = (current_cents * (1_000_000 + ppm) + 500_000) / 1_000_000`.
//! - Iterative per-interval rounding matches real-world lease/contract
//!   schedules (each year's rent escalates from the prior year's billed cents)
//!   and prevents intermediate integer overflow across arbitrarily long
//!   horizons.

use std::collections::HashMap;
use std::fmt;
use std::str::FromStr;

use chrono::{DateTime, Datelike, Days, NaiveDate, Utc};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use thiserror::Error;
use uuid::Uuid;

use crate::Cents;
use crate::account::ParseEnumError;

pub const MAX_PLAN_NAME_CHARS: usize = 200;
pub const MAX_PLAN_DESCRIPTION_CHARS: usize = 10_000;
pub const MAX_SEGMENT_DESCRIPTION_CHARS: usize = 2_000;
pub const MAX_FAILURE_REASON_CHARS: usize = 1_000;
pub const MIN_HORIZON_MONTHS: u8 = 1;
pub const MAX_HORIZON_MONTHS: u8 = 60;
pub const DEFAULT_HORIZON_MONTHS: u8 = 3;
pub const DEFAULT_NET_TERMS_DAYS: i32 = 30;
pub const MIN_BILLING_DAY: u8 = 1;
pub const MAX_BILLING_DAY: u8 = 28;
pub const DEFAULT_BILLING_DAY: u8 = 1;
pub const DEFAULT_ESCALATION_INTERVAL_MONTHS: i32 = 12;

/// Scale factor for [`EscalationPercentage`]: `1% = 10_000` (ten-thousandths of
/// a percent, i.e. parts per million of the principal amount).
pub const ESCALATION_PERCENTAGE_SCALE: i32 = 10_000;
/// `100.0000%` in parts per million (`1_000_000`).
pub const ESCALATION_PERCENTAGE_FULL: i128 = 1_000_000;
/// Maximum representable percentage (`9999.9999%`, matching Rails `decimal(8, 4)`).
pub const MAX_ESCALATION_PERCENTAGE_PPM: i32 = 99_999_999;

/// Lifecycle state of a billing plan.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BillingPlanStatus {
    #[default]
    Active,
    Paused,
    Terminated,
}

impl BillingPlanStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            BillingPlanStatus::Active => "active",
            BillingPlanStatus::Paused => "paused",
            BillingPlanStatus::Terminated => "terminated",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "active" => BillingPlanStatus::Active,
            "paused" => BillingPlanStatus::Paused,
            "terminated" => BillingPlanStatus::Terminated,
            _ => return None,
        })
    }

    pub fn from_rails_enum(raw: i32) -> Option<Self> {
        Some(match raw {
            0 => BillingPlanStatus::Active,
            1 => BillingPlanStatus::Paused,
            2 => BillingPlanStatus::Terminated,
            _ => return None,
        })
    }

    pub const fn is_active(self) -> bool {
        matches!(self, BillingPlanStatus::Active)
    }

    pub const fn is_paused(self) -> bool {
        matches!(self, BillingPlanStatus::Paused)
    }

    pub const fn is_terminated(self) -> bool {
        matches!(self, BillingPlanStatus::Terminated)
    }
}

impl fmt::Display for BillingPlanStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for BillingPlanStatus {
    type Err = ParseEnumError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| ParseEnumError {
            kind: "billing_plan_status",
            value: s.to_owned(),
        })
    }
}

/// How an invoice's due date is calculated from its scheduled issue date.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DueMode {
    #[default]
    NetTerms,
    DayOfMonth,
}

impl DueMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            DueMode::NetTerms => "net_terms",
            DueMode::DayOfMonth => "day_of_month",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "net_terms" => DueMode::NetTerms,
            "day_of_month" => DueMode::DayOfMonth,
            _ => return None,
        })
    }
}

impl fmt::Display for DueMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for DueMode {
    type Err = ParseEnumError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| ParseEnumError {
            kind: "due_mode",
            value: s.to_owned(),
        })
    }
}

/// Billing cadence for a billing plan segment.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BillingFrequency {
    #[default]
    Monthly,
    Quarterly,
    Annually,
    Weekly,
}

impl BillingFrequency {
    pub const fn as_str(self) -> &'static str {
        match self {
            BillingFrequency::Monthly => "monthly",
            BillingFrequency::Quarterly => "quarterly",
            BillingFrequency::Annually => "annually",
            BillingFrequency::Weekly => "weekly",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "monthly" => BillingFrequency::Monthly,
            "quarterly" => BillingFrequency::Quarterly,
            "annually" => BillingFrequency::Annually,
            "weekly" => BillingFrequency::Weekly,
            _ => return None,
        })
    }

    pub fn from_rails_enum(raw: i32) -> Option<Self> {
        Some(match raw {
            0 => BillingFrequency::Monthly,
            1 => BillingFrequency::Quarterly,
            2 => BillingFrequency::Annually,
            3 => BillingFrequency::Weekly,
            _ => return None,
        })
    }

    /// Number of calendar months between billing dates, or `None` for weekly.
    pub const fn months(self) -> Option<u32> {
        match self {
            BillingFrequency::Monthly => Some(1),
            BillingFrequency::Quarterly => Some(3),
            BillingFrequency::Annually => Some(12),
            BillingFrequency::Weekly => None,
        }
    }
}

impl fmt::Display for BillingFrequency {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for BillingFrequency {
    type Err = ParseEnumError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| ParseEnumError {
            kind: "billing_frequency",
            value: s.to_owned(),
        })
    }
}

/// Whether a segment generates scheduled invoices (`active`) or stays on the
/// plan for reference only (`inactive`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SegmentStatus {
    #[default]
    Active,
    Inactive,
}

impl SegmentStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            SegmentStatus::Active => "active",
            SegmentStatus::Inactive => "inactive",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "active" => SegmentStatus::Active,
            "inactive" => SegmentStatus::Inactive,
            _ => return None,
        })
    }

    pub fn from_rails_enum(raw: i32) -> Option<Self> {
        Some(match raw {
            0 => SegmentStatus::Active,
            1 => SegmentStatus::Inactive,
            _ => return None,
        })
    }

    pub const fn is_active(self) -> bool {
        matches!(self, SegmentStatus::Active)
    }
}

impl fmt::Display for SegmentStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for SegmentStatus {
    type Err = ParseEnumError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| ParseEnumError {
            kind: "segment_status",
            value: s.to_owned(),
        })
    }
}

/// How a segment's billing amount escalates over whole intervals.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EscalationType {
    #[default]
    None,
    FixedAmount,
    Percentage,
}

impl EscalationType {
    pub const fn as_str(self) -> &'static str {
        match self {
            EscalationType::None => "none",
            EscalationType::FixedAmount => "fixed_amount",
            EscalationType::Percentage => "percentage",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "none" => EscalationType::None,
            "fixed_amount" => EscalationType::FixedAmount,
            "percentage" => EscalationType::Percentage,
            _ => return None,
        })
    }

    pub fn from_rails_enum(raw: i32) -> Option<Self> {
        Some(match raw {
            0 => EscalationType::None,
            1 => EscalationType::FixedAmount,
            2 => EscalationType::Percentage,
            _ => return None,
        })
    }
}

impl fmt::Display for EscalationType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for EscalationType {
    type Err = ParseEnumError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| ParseEnumError {
            kind: "escalation_type",
            value: s.to_owned(),
        })
    }
}

/// Lifecycle state of a scheduled invoice row.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScheduledInvoiceStatus {
    #[default]
    Pending,
    Posted,
    Skipped,
    SkippedWhilePaused,
    Failed,
}

impl ScheduledInvoiceStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            ScheduledInvoiceStatus::Pending => "pending",
            ScheduledInvoiceStatus::Posted => "posted",
            ScheduledInvoiceStatus::Skipped => "skipped",
            ScheduledInvoiceStatus::SkippedWhilePaused => "skipped_while_paused",
            ScheduledInvoiceStatus::Failed => "failed",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "pending" => ScheduledInvoiceStatus::Pending,
            "posted" => ScheduledInvoiceStatus::Posted,
            "skipped" => ScheduledInvoiceStatus::Skipped,
            "skipped_while_paused" => ScheduledInvoiceStatus::SkippedWhilePaused,
            "failed" => ScheduledInvoiceStatus::Failed,
            _ => return None,
        })
    }

    pub fn from_rails_enum(raw: i32) -> Option<Self> {
        Some(match raw {
            0 => ScheduledInvoiceStatus::Pending,
            1 => ScheduledInvoiceStatus::Posted,
            2 => ScheduledInvoiceStatus::Skipped,
            _ => return None,
        })
    }

    pub const fn is_pending(self) -> bool {
        matches!(self, ScheduledInvoiceStatus::Pending)
    }

    pub const fn is_posted(self) -> bool {
        matches!(self, ScheduledInvoiceStatus::Posted)
    }
}

impl fmt::Display for ScheduledInvoiceStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ScheduledInvoiceStatus {
    type Err = ParseEnumError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| ParseEnumError {
            kind: "scheduled_invoice_status",
            value: s.to_owned(),
        })
    }
}

/// Non-negative escalation percentage with up to 4 decimal places, stored as
/// exact parts per million of the base amount (`1%` = `10_000`, `3.5%` = `35_000`,
/// `0.0001%` = `1`, max `9999.9999%` = `99_999_999`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct EscalationPercentage(i32);

impl EscalationPercentage {
    pub const ZERO: EscalationPercentage = EscalationPercentage(0);

    pub fn from_ppm(ppm: i32) -> Option<Self> {
        if (0..=MAX_ESCALATION_PERCENTAGE_PPM).contains(&ppm) {
            Some(EscalationPercentage(ppm))
        } else {
            None
        }
    }

    pub const fn ppm(self) -> i32 {
        self.0
    }
}

impl fmt::Display for EscalationPercentage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let whole = self.0 / ESCALATION_PERCENTAGE_SCALE;
        let frac = self.0 % ESCALATION_PERCENTAGE_SCALE;
        if frac == 0 {
            return write!(f, "{whole}");
        }
        let digits = format!("{frac:04}");
        write!(f, "{whole}.{}", digits.trim_end_matches('0'))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error(
    "invalid escalation_percentage {0:?} (expected a non-negative decimal string with at most 4 decimals, like \"3\" or \"2.75\")"
)]
pub struct ParseEscalationPercentageError(pub String);

impl FromStr for EscalationPercentage {
    type Err = ParseEscalationPercentageError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let err = || ParseEscalationPercentageError(s.to_owned());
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
        let w: i32 = if whole.is_empty() {
            0
        } else {
            whole.parse().map_err(|_| err())?
        };
        let f: i32 = match frac.len() {
            0 => 0,
            1 => frac.parse::<i32>().map_err(|_| err())? * 1_000,
            2 => frac.parse::<i32>().map_err(|_| err())? * 100,
            3 => frac.parse::<i32>().map_err(|_| err())? * 10,
            4 => frac.parse::<i32>().map_err(|_| err())?,
            _ => unreachable!(),
        };
        let ppm = w
            .checked_mul(ESCALATION_PERCENTAGE_SCALE)
            .and_then(|v| v.checked_add(f))
            .ok_or_else(err)?;
        EscalationPercentage::from_ppm(ppm).ok_or_else(err)
    }
}

impl Serialize for EscalationPercentage {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for EscalationPercentage {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        raw.parse::<EscalationPercentage>().map_err(serde::de::Error::custom)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum BillingPlanError {
    #[error("name must be 1-{MAX_PLAN_NAME_CHARS} characters")]
    InvalidName,
    #[error("description must be at most {MAX_PLAN_DESCRIPTION_CHARS} characters")]
    DescriptionTooLong,
    #[error("line_description must be 1-{MAX_SEGMENT_DESCRIPTION_CHARS} characters")]
    InvalidLineDescription,
    #[error("effective_end must be on or after effective_start")]
    EffectiveEndBeforeStart,
    #[error("end_date must be on or after start_date")]
    SegmentEndBeforeStart,
    #[error("net_terms_days must be zero or positive")]
    NegativeNetTermsDays,
    #[error("due_day_of_month is required when due_mode is day_of_month")]
    DueDayRequired,
    #[error("due_day_of_month must be null when due_mode is net_terms")]
    DueDayForbiddenForNetTerms,
    #[error("due_day_of_month must be between 1 and 31")]
    InvalidDueDayOfMonth,
    #[error("schedule_horizon_months must be between {MIN_HORIZON_MONTHS} and {MAX_HORIZON_MONTHS}")]
    InvalidHorizonMonths,
    #[error("amount_cents must be greater than zero")]
    NonPositiveAmount,
    #[error("billing_day must be between {MIN_BILLING_DAY} and {MAX_BILLING_DAY}")]
    InvalidBillingDay,
    #[error("position must be greater than zero")]
    NonPositivePosition,
    #[error("escalation_amount_cents must be zero or positive")]
    NegativeEscalationAmount,
    #[error("escalation_interval_months must be at least 1")]
    InvalidEscalationInterval,
    #[error("escalated amount overflowed")]
    AmountOverflow,
    #[error("due date overflowed calendar range")]
    DateOverflow,
}

/// Resolves the company's current calendar date from `now`.
///
/// VisiBooks does not yet carry a per-company IANA time zone column, so this
/// defaults to UTC until one is added; every billing-plan command and worker
/// goes through this single helper so adopting a company time zone later is a
/// one-place change.
pub fn company_today(now: DateTime<Utc>, _company_time_zone: Option<&str>) -> NaiveDate {
    now.date_naive()
}

pub fn normalize_plan_name(raw: &str) -> Result<String, BillingPlanError> {
    let trimmed = raw.trim();
    let len = trimmed.chars().count();
    if len == 0 || len > MAX_PLAN_NAME_CHARS {
        return Err(BillingPlanError::InvalidName);
    }
    Ok(trimmed.to_owned())
}

pub fn normalize_plan_description(raw: Option<&str>) -> Result<Option<String>, BillingPlanError> {
    let Some(trimmed) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    if trimmed.chars().count() > MAX_PLAN_DESCRIPTION_CHARS {
        return Err(BillingPlanError::DescriptionTooLong);
    }
    Ok(Some(trimmed.to_owned()))
}

pub fn normalize_segment_description(raw: &str) -> Result<String, BillingPlanError> {
    let trimmed = raw.trim();
    let len = trimmed.chars().count();
    if len == 0 || len > MAX_SEGMENT_DESCRIPTION_CHARS {
        return Err(BillingPlanError::InvalidLineDescription);
    }
    Ok(trimmed.to_owned())
}

pub fn validate_effective_dates(start: NaiveDate, end: Option<NaiveDate>) -> Result<(), BillingPlanError> {
    if let Some(e) = end
        && e < start
    {
        return Err(BillingPlanError::EffectiveEndBeforeStart);
    }
    Ok(())
}

pub fn validate_segment_dates(start: NaiveDate, end: Option<NaiveDate>) -> Result<(), BillingPlanError> {
    if let Some(e) = end
        && e < start
    {
        return Err(BillingPlanError::SegmentEndBeforeStart);
    }
    Ok(())
}

pub fn validate_due_terms(
    due_mode: DueMode,
    net_terms_days: i32,
    due_day_of_month: Option<u8>,
) -> Result<(), BillingPlanError> {
    if net_terms_days < 0 {
        return Err(BillingPlanError::NegativeNetTermsDays);
    }
    match due_mode {
        DueMode::NetTerms => {
            if due_day_of_month.is_some() {
                return Err(BillingPlanError::DueDayForbiddenForNetTerms);
            }
        }
        DueMode::DayOfMonth => {
            let Some(day) = due_day_of_month else {
                return Err(BillingPlanError::DueDayRequired);
            };
            if !(1..=31).contains(&day) {
                return Err(BillingPlanError::InvalidDueDayOfMonth);
            }
        }
    }
    Ok(())
}

pub fn validate_horizon_months(horizon: u8) -> Result<u8, BillingPlanError> {
    if !(MIN_HORIZON_MONTHS..=MAX_HORIZON_MONTHS).contains(&horizon) {
        return Err(BillingPlanError::InvalidHorizonMonths);
    }
    Ok(horizon)
}

pub fn validate_segment_fields(
    position: i32,
    amount_cents: Cents,
    billing_day: u8,
    start_date: NaiveDate,
    end_date: Option<NaiveDate>,
    escalation_amount_cents: Cents,
    escalation_interval_months: i32,
) -> Result<(), BillingPlanError> {
    if position <= 0 {
        return Err(BillingPlanError::NonPositivePosition);
    }
    if !amount_cents.is_positive() {
        return Err(BillingPlanError::NonPositiveAmount);
    }
    if !(MIN_BILLING_DAY..=MAX_BILLING_DAY).contains(&billing_day) {
        return Err(BillingPlanError::InvalidBillingDay);
    }
    validate_segment_dates(start_date, end_date)?;
    if escalation_amount_cents.is_negative() {
        return Err(BillingPlanError::NegativeEscalationAmount);
    }
    if escalation_interval_months < 1 {
        return Err(BillingPlanError::InvalidEscalationInterval);
    }
    Ok(())
}

/// Number of days in `(year, month)` (1-based month `1..=12`).
pub fn days_in_month(year: i32, month: u32) -> u32 {
    let (next_year, next_month) = if month == 12 { (year + 1, 1) } else { (year, month + 1) };
    NaiveDate::from_ymd_opt(next_year, next_month, 1)
        .expect("valid first of next month")
        .pred_opt()
        .expect("valid last of month")
        .day()
}

/// Advances `date` by `months` calendar months, clamping the day to the target
/// month's last calendar day (e.g. Jan 31 + 1 month -> Feb 28 or Feb 29).
pub fn add_months_clamped(date: NaiveDate, months: u32) -> NaiveDate {
    let total_months = (date.year() as i64) * 12 + i64::from(date.month() - 1) + i64::from(months);
    let target_year = (total_months.div_euclid(12)) as i32;
    let target_month = (total_months.rem_euclid(12) + 1) as u32;
    let day = date.day().min(days_in_month(target_year, target_month));
    NaiveDate::from_ymd_opt(target_year, target_month, day).expect("clamped target date is valid")
}

/// Computes an invoice's due date from `issue_date` and the plan's due rules.
///
/// - `NetTerms`: `issue_date + net_terms_days`
/// - `DayOfMonth`: `due_day_of_month` in `issue_date`'s month if strictly
///   greater than `issue_date.day()`, otherwise in the following calendar
///   month, clamped to that month's last calendar day.
pub fn compute_due_date(
    issue_date: NaiveDate,
    due_mode: DueMode,
    net_terms_days: i32,
    due_day_of_month: Option<u8>,
) -> Result<NaiveDate, BillingPlanError> {
    validate_due_terms(due_mode, net_terms_days, due_day_of_month)?;
    match due_mode {
        DueMode::NetTerms => issue_date
            .checked_add_days(Days::new(net_terms_days as u64))
            .ok_or(BillingPlanError::DateOverflow),
        DueMode::DayOfMonth => {
            let due_day = u32::from(due_day_of_month.expect("validated Some"));
            let (target_year, target_month) = if due_day > issue_date.day() {
                (issue_date.year(), issue_date.month())
            } else if issue_date.month() == 12 {
                (issue_date.year() + 1, 1)
            } else {
                (issue_date.year(), issue_date.month() + 1)
            };
            let clamped = due_day.min(days_in_month(target_year, target_month));
            NaiveDate::from_ymd_opt(target_year, target_month, clamped).ok_or(BillingPlanError::DateOverflow)
        }
    }
}

/// Computes the schedule generation horizon end date:
/// `effective_end` if set, otherwise `today + schedule_horizon_months` months.
pub fn horizon_end_date(effective_end: Option<NaiveDate>, schedule_horizon_months: u8, today: NaiveDate) -> NaiveDate {
    match effective_end {
        Some(end) => end,
        None => add_months_clamped(today, u32::from(schedule_horizon_months)),
    }
}

/// Plan-level inputs needed by pure schedule generation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SchedulePlanInput {
    pub effective_start: NaiveDate,
    pub effective_end: Option<NaiveDate>,
    pub schedule_horizon_months: u8,
}

/// Segment-level inputs needed by pure schedule generation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduleSegmentInput {
    pub id: Uuid,
    pub line_description: String,
    pub amount_cents: Cents,
    pub frequency: BillingFrequency,
    pub start_date: NaiveDate,
    pub end_date: Option<NaiveDate>,
    pub billing_day: u8,
    pub status: SegmentStatus,
    pub escalation_type: EscalationType,
    pub escalation_amount_cents: Cents,
    pub escalation_percentage: EscalationPercentage,
    pub escalation_interval_months: i32,
}

/// One generated occurrence for `(segment_id, scheduled_date)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GeneratedScheduleItem {
    pub segment_id: Uuid,
    pub scheduled_date: NaiveDate,
    pub amount_cents: Cents,
    pub line_description: String,
}

/// Full output of pure schedule generation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GeneratedSchedule {
    pub horizon_end: NaiveDate,
    pub items: Vec<GeneratedScheduleItem>,
}

/// Generates all billing dates for one segment up through `horizon_end`.
///
/// Inactive segments and segments starting after `horizon_end` return empty.
pub fn billing_dates_for_segment(segment: &ScheduleSegmentInput, horizon_end: NaiveDate) -> Vec<NaiveDate> {
    if !segment.status.is_active() {
        return Vec::new();
    }
    if segment.start_date > horizon_end {
        return Vec::new();
    }
    let seg_end = match segment.end_date {
        Some(end) => end.min(horizon_end),
        None => horizon_end,
    };
    if segment.start_date > seg_end {
        return Vec::new();
    }

    let mut dates = Vec::new();
    match segment.frequency.months() {
        None => {
            // Weekly: every 7 days starting on start_date.
            let mut current = segment.start_date;
            while current <= seg_end {
                dates.push(current);
                let Some(next) = current.checked_add_days(Days::new(7)) else {
                    break;
                };
                current = next;
            }
        }
        Some(freq_months) => {
            let billing_day = u32::from(segment.billing_day.clamp(MIN_BILLING_DAY, MAX_BILLING_DAY));
            let mut current =
                NaiveDate::from_ymd_opt(segment.start_date.year(), segment.start_date.month(), billing_day)
                    .expect("billing_day 1..=28 is always valid");
            if current < segment.start_date {
                current = add_months_clamped(current, freq_months);
            }
            while current <= seg_end {
                dates.push(current);
                current = add_months_clamped(current, freq_months);
            }
        }
    }
    dates
}

/// Computes the escalated billing amount for `segment` on `billing_date`.
///
/// Escalation steps by whole intervals of `escalation_interval_months` elapsed
/// since `segment.start_date`'s calendar month:
/// - `None`: always `segment.amount_cents`.
/// - `FixedAmount`: `amount_cents + periods * escalation_amount_cents`.
/// - `Percentage`: iterative compounding per interval using exact `i128`
///   integer arithmetic, rounding half up at each interval:
///   `next = (cur * (1_000_000 + ppm) + 500_000) / 1_000_000`.
pub fn escalated_amount(segment: &ScheduleSegmentInput, billing_date: NaiveDate) -> Result<Cents, BillingPlanError> {
    if segment.escalation_type == EscalationType::None {
        return Ok(segment.amount_cents);
    }
    if segment.escalation_interval_months < 1 {
        return Err(BillingPlanError::InvalidEscalationInterval);
    }

    let months_elapsed = (billing_date.year() - segment.start_date.year()) * 12
        + (billing_date.month() as i32 - segment.start_date.month() as i32);
    if months_elapsed <= 0 {
        return Ok(segment.amount_cents);
    }

    let periods = months_elapsed / segment.escalation_interval_months;
    if periods <= 0 {
        return Ok(segment.amount_cents);
    }

    match segment.escalation_type {
        EscalationType::None => Ok(segment.amount_cents),
        EscalationType::FixedAmount => {
            let increment = i128::from(periods)
                .checked_mul(i128::from(segment.escalation_amount_cents.0))
                .ok_or(BillingPlanError::AmountOverflow)?;
            let total = i128::from(segment.amount_cents.0)
                .checked_add(increment)
                .ok_or(BillingPlanError::AmountOverflow)?;
            let cents = i64::try_from(total).map_err(|_| BillingPlanError::AmountOverflow)?;
            Ok(Cents(cents))
        }
        EscalationType::Percentage => {
            let ppm = i128::from(segment.escalation_percentage.ppm());
            if ppm == 0 {
                return Ok(segment.amount_cents);
            }
            let factor = ESCALATION_PERCENTAGE_FULL + ppm;
            let half = ESCALATION_PERCENTAGE_FULL / 2;
            let mut current = i128::from(segment.amount_cents.0);
            for _ in 0..periods {
                let scaled = current
                    .checked_mul(factor)
                    .and_then(|v| v.checked_add(half))
                    .ok_or(BillingPlanError::AmountOverflow)?;
                current = scaled / ESCALATION_PERCENTAGE_FULL;
            }
            let cents = i64::try_from(current).map_err(|_| BillingPlanError::AmountOverflow)?;
            Ok(Cents(cents))
        }
    }
}

/// Pure schedule generator for a billing plan and its segments as of `today`.
pub fn generate_schedule(
    plan: &SchedulePlanInput,
    segments: &[ScheduleSegmentInput],
    today: NaiveDate,
) -> Result<GeneratedSchedule, BillingPlanError> {
    let horizon_end = horizon_end_date(plan.effective_end, plan.schedule_horizon_months, today);
    let mut items = Vec::new();
    for segment in segments {
        let dates = billing_dates_for_segment(segment, horizon_end);
        for date in dates {
            let amount_cents = escalated_amount(segment, date)?;
            items.push(GeneratedScheduleItem {
                segment_id: segment.id,
                scheduled_date: date,
                amount_cents,
                line_description: segment.line_description.clone(),
            });
        }
    }
    Ok(GeneratedSchedule { horizon_end, items })
}

/// Minimal snapshot of an already-stored scheduled invoice for pure diffing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExistingScheduledInvoice {
    pub id: Uuid,
    pub segment_id: Uuid,
    pub scheduled_date: NaiveDate,
    pub status: ScheduledInvoiceStatus,
    pub amount_cents: Cents,
    pub line_description: String,
}

/// A pending scheduled invoice whose amount or description diverged from the plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingScheduleUpdate {
    pub id: Uuid,
    pub amount_cents: Cents,
    pub line_description: String,
}

/// Reconciles generated schedule items against existing rows:
/// - Missing `(segment_id, scheduled_date)` -> create as `pending`.
/// - Existing `pending` row whose `amount_cents` or `line_description` differs
///   from the plan -> update in place.
/// - Existing `posted`, `skipped`, `skipped_while_paused`, or `failed` rows ->
///   never touched.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScheduleReconcilePlan {
    pub to_create: Vec<GeneratedScheduleItem>,
    pub to_update: Vec<PendingScheduleUpdate>,
}

pub fn reconcile_schedule(
    generated: &[GeneratedScheduleItem],
    existing: &[ExistingScheduledInvoice],
) -> ScheduleReconcilePlan {
    let by_key: HashMap<(Uuid, NaiveDate), &ExistingScheduledInvoice> = existing
        .iter()
        .map(|row| ((row.segment_id, row.scheduled_date), row))
        .collect();

    let mut plan = ScheduleReconcilePlan::default();
    for item in generated {
        match by_key.get(&(item.segment_id, item.scheduled_date)) {
            None => plan.to_create.push(item.clone()),
            Some(row) if row.status.is_pending() => {
                if row.amount_cents != item.amount_cents || row.line_description != item.line_description {
                    plan.to_update.push(PendingScheduleUpdate {
                        id: row.id,
                        amount_cents: item.amount_cents,
                        line_description: item.line_description.clone(),
                    });
                }
            }
            Some(_) => {
                // Non-pending rows (posted, skipped, skipped_while_paused, failed)
                // are never overwritten.
            }
        }
    }
    plan
}

/// Returns the ids of `pending` rows the plan would no longer generate: the
/// segment was deleted or made inactive, its dates or billing day/frequency
/// changed, its end date moved before the row, or the plan's `effective_end`
/// moved before the row. Such rows have no invoice yet, so the caller removes
/// them instead of letting them post. Rows beyond the current horizon that the
/// plan would still generate later are kept (each row is checked against its
/// own date, not the horizon).
pub fn stale_pending_ids(
    plan: &SchedulePlanInput,
    segments: &[ScheduleSegmentInput],
    existing: &[ExistingScheduledInvoice],
) -> Vec<Uuid> {
    let by_id: HashMap<Uuid, &ScheduleSegmentInput> = segments.iter().map(|s| (s.id, s)).collect();
    existing
        .iter()
        .filter(|row| row.status.is_pending())
        .filter(|row| {
            if plan.effective_end.is_some_and(|end| row.scheduled_date > end) {
                return true;
            }
            let Some(segment) = by_id.get(&row.segment_id) else {
                return true;
            };
            !billing_dates_for_segment(segment, row.scheduled_date).contains(&row.scheduled_date)
        })
        .map(|row| row.id)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn d(y: i32, m: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, day).unwrap()
    }

    fn base_segment() -> ScheduleSegmentInput {
        ScheduleSegmentInput {
            id: Uuid::nil(),
            line_description: "Monthly rent".into(),
            amount_cents: Cents(100_000),
            frequency: BillingFrequency::Monthly,
            start_date: d(2026, 1, 1),
            end_date: Some(d(2026, 6, 30)),
            billing_day: 1,
            status: SegmentStatus::Active,
            escalation_type: EscalationType::None,
            escalation_amount_cents: Cents::ZERO,
            escalation_percentage: EscalationPercentage::ZERO,
            escalation_interval_months: 12,
        }
    }

    #[test]
    fn stale_pending_ids_flags_rows_the_plan_no_longer_generates() {
        let plan = SchedulePlanInput {
            effective_start: d(2026, 1, 1),
            effective_end: None,
            schedule_horizon_months: 3,
        };
        let seg = base_segment();
        let row = |id: u128, date: NaiveDate, status: ScheduledInvoiceStatus| ExistingScheduledInvoice {
            id: Uuid::from_u128(id),
            segment_id: seg.id,
            scheduled_date: date,
            status,
            amount_cents: seg.amount_cents,
            line_description: seg.line_description.clone(),
        };
        let existing = vec![
            row(1, d(2026, 3, 1), ScheduledInvoiceStatus::Pending),
            row(2, d(2026, 3, 15), ScheduledInvoiceStatus::Pending),
            row(3, d(2026, 9, 1), ScheduledInvoiceStatus::Pending),
            row(4, d(2026, 8, 1), ScheduledInvoiceStatus::Posted),
        ];
        // Mar 1 is still a billing date; Mar 15 never was; Sep 1 is after the
        // segment's Jun 30 end; posted rows are never flagged.
        let stale = stale_pending_ids(&plan, std::slice::from_ref(&seg), &existing);
        assert_eq!(stale, vec![Uuid::from_u128(2), Uuid::from_u128(3)]);

        // Segment made inactive: every pending row is stale.
        let mut inactive = seg.clone();
        inactive.status = SegmentStatus::Inactive;
        let stale = stale_pending_ids(&plan, std::slice::from_ref(&inactive), &existing);
        assert_eq!(stale, vec![Uuid::from_u128(1), Uuid::from_u128(2), Uuid::from_u128(3)]);

        // Segment deleted: every pending row is stale.
        let stale = stale_pending_ids(&plan, &[], &existing);
        assert_eq!(stale.len(), 3);

        // Plan effective_end moved before a row.
        let ended = SchedulePlanInput {
            effective_end: Some(d(2026, 2, 28)),
            ..plan.clone()
        };
        let stale = stale_pending_ids(&ended, std::slice::from_ref(&seg), &existing[..1]);
        assert_eq!(stale, vec![Uuid::from_u128(1)]);
    }

    #[test]
    fn due_date_net_terms() {
        assert_eq!(
            compute_due_date(d(2026, 4, 1), DueMode::NetTerms, 30, None).unwrap(),
            d(2026, 5, 1)
        );
        assert_eq!(
            compute_due_date(d(2026, 4, 1), DueMode::NetTerms, 0, None).unwrap(),
            d(2026, 4, 1)
        );
    }

    #[test]
    fn due_date_day_of_month_and_clamping() {
        // Later in same month
        assert_eq!(
            compute_due_date(d(2026, 4, 1), DueMode::DayOfMonth, 30, Some(15)).unwrap(),
            d(2026, 4, 15)
        );
        // Same day -> next month
        assert_eq!(
            compute_due_date(d(2026, 4, 15), DueMode::DayOfMonth, 30, Some(15)).unwrap(),
            d(2026, 5, 15)
        );
        // Earlier day -> next month (Rails spec example)
        assert_eq!(
            compute_due_date(d(2026, 4, 25), DueMode::DayOfMonth, 30, Some(1)).unwrap(),
            d(2026, 5, 1)
        );
        // December -> January rollover
        assert_eq!(
            compute_due_date(d(2026, 12, 20), DueMode::DayOfMonth, 30, Some(5)).unwrap(),
            d(2027, 1, 5)
        );
        // Month-end clamping (non-leap Feb)
        assert_eq!(
            compute_due_date(d(2026, 1, 31), DueMode::DayOfMonth, 30, Some(31)).unwrap(),
            d(2026, 2, 28)
        );
        // Month-end clamping (leap Feb)
        assert_eq!(
            compute_due_date(d(2028, 1, 31), DueMode::DayOfMonth, 30, Some(31)).unwrap(),
            d(2028, 2, 29)
        );
        // Month-end clamping in same month (Apr 31 -> Apr 30)
        assert_eq!(
            compute_due_date(d(2026, 4, 10), DueMode::DayOfMonth, 30, Some(31)).unwrap(),
            d(2026, 4, 30)
        );
    }

    #[test]
    fn due_terms_validation() {
        assert!(validate_due_terms(DueMode::NetTerms, 30, None).is_ok());
        assert!(validate_due_terms(DueMode::NetTerms, 0, None).is_ok());
        assert_eq!(
            validate_due_terms(DueMode::NetTerms, -1, None),
            Err(BillingPlanError::NegativeNetTermsDays)
        );
        assert_eq!(
            validate_due_terms(DueMode::NetTerms, 30, Some(15)),
            Err(BillingPlanError::DueDayForbiddenForNetTerms)
        );
        assert_eq!(
            validate_due_terms(DueMode::DayOfMonth, 30, None),
            Err(BillingPlanError::DueDayRequired)
        );
        assert_eq!(
            validate_due_terms(DueMode::DayOfMonth, 30, Some(0)),
            Err(BillingPlanError::InvalidDueDayOfMonth)
        );
        assert_eq!(
            validate_due_terms(DueMode::DayOfMonth, 30, Some(32)),
            Err(BillingPlanError::InvalidDueDayOfMonth)
        );
        assert!(validate_due_terms(DueMode::DayOfMonth, 30, Some(31)).is_ok());
    }

    #[test]
    fn schedule_monthly_quarterly_annually_weekly() {
        // Monthly (6 months)
        let plan = SchedulePlanInput {
            effective_start: d(2026, 1, 1),
            effective_end: Some(d(2026, 6, 30)),
            schedule_horizon_months: 3,
        };
        let seg = base_segment();
        let out = generate_schedule(&plan, &[seg], d(2026, 1, 1)).unwrap();
        assert_eq!(out.items.len(), 6);
        assert_eq!(out.items[0].scheduled_date, d(2026, 1, 1));
        assert_eq!(out.items[5].scheduled_date, d(2026, 6, 1));

        // Quarterly across 1 year
        let q_plan = SchedulePlanInput {
            effective_start: d(2026, 1, 1),
            effective_end: Some(d(2026, 12, 31)),
            schedule_horizon_months: 3,
        };
        let q_seg = ScheduleSegmentInput {
            frequency: BillingFrequency::Quarterly,
            end_date: None,
            billing_day: 15,
            ..base_segment()
        };
        let q_dates = billing_dates_for_segment(&q_seg, q_plan.effective_end.unwrap());
        assert_eq!(
            q_dates,
            vec![d(2026, 1, 15), d(2026, 4, 15), d(2026, 7, 15), d(2026, 10, 15)]
        );

        // Annually across 3 years
        let a_seg = ScheduleSegmentInput {
            frequency: BillingFrequency::Annually,
            start_date: d(2026, 3, 10),
            end_date: None,
            billing_day: 10,
            ..base_segment()
        };
        let a_dates = billing_dates_for_segment(&a_seg, d(2028, 12, 31));
        assert_eq!(a_dates, vec![d(2026, 3, 10), d(2027, 3, 10), d(2028, 3, 10)]);

        // Weekly from start_date every 7 days
        let w_seg = ScheduleSegmentInput {
            frequency: BillingFrequency::Weekly,
            start_date: d(2026, 1, 5),
            end_date: Some(d(2026, 1, 26)),
            billing_day: 1, // ignored for weekly
            ..base_segment()
        };
        let w_dates = billing_dates_for_segment(&w_seg, d(2026, 12, 31));
        assert_eq!(
            w_dates,
            vec![d(2026, 1, 5), d(2026, 1, 12), d(2026, 1, 19), d(2026, 1, 26)]
        );
    }

    #[test]
    fn billing_day_before_start_date_moves_forward_one_interval() {
        // Monthly: start Jan 15, billing_day 5 -> first billing date Feb 5
        let m_seg = ScheduleSegmentInput {
            frequency: BillingFrequency::Monthly,
            start_date: d(2026, 1, 15),
            end_date: Some(d(2026, 4, 30)),
            billing_day: 5,
            ..base_segment()
        };
        assert_eq!(
            billing_dates_for_segment(&m_seg, d(2026, 4, 30)),
            vec![d(2026, 2, 5), d(2026, 3, 5), d(2026, 4, 5)]
        );

        // Quarterly: start Jan 15, billing_day 1 -> first billing date Apr 1
        let q_seg = ScheduleSegmentInput {
            frequency: BillingFrequency::Quarterly,
            start_date: d(2026, 1, 15),
            end_date: Some(d(2026, 10, 31)),
            billing_day: 1,
            ..base_segment()
        };
        assert_eq!(
            billing_dates_for_segment(&q_seg, d(2026, 10, 31)),
            vec![d(2026, 4, 1), d(2026, 7, 1), d(2026, 10, 1)]
        );

        // Annually: start Mar 20, billing_day 10 -> first billing date next year Mar 10
        let a_seg = ScheduleSegmentInput {
            frequency: BillingFrequency::Annually,
            start_date: d(2026, 3, 20),
            end_date: Some(d(2028, 12, 31)),
            billing_day: 10,
            ..base_segment()
        };
        assert_eq!(
            billing_dates_for_segment(&a_seg, d(2028, 12, 31)),
            vec![d(2027, 3, 10), d(2028, 3, 10)]
        );
    }

    #[test]
    fn inactive_segments_generate_nothing() {
        let plan = SchedulePlanInput {
            effective_start: d(2026, 1, 1),
            effective_end: Some(d(2026, 6, 30)),
            schedule_horizon_months: 3,
        };
        let active = ScheduleSegmentInput {
            id: Uuid::from_u128(1),
            line_description: "Base rent".into(),
            status: SegmentStatus::Active,
            ..base_segment()
        };
        let inactive = ScheduleSegmentInput {
            id: Uuid::from_u128(2),
            line_description: "Option term rent".into(),
            amount_cents: Cents(450_000),
            status: SegmentStatus::Inactive,
            ..base_segment()
        };

        let only_inactive = generate_schedule(&plan, std::slice::from_ref(&inactive), d(2026, 1, 1)).unwrap();
        assert!(only_inactive.items.is_empty());

        let mixed = generate_schedule(&plan, &[active, inactive], d(2026, 1, 1)).unwrap();
        assert_eq!(mixed.items.len(), 6);
        assert!(mixed.items.iter().all(|i| i.line_description == "Base rent"));
    }

    #[test]
    fn rolling_horizon_and_end_date_clamping() {
        let open_plan = SchedulePlanInput {
            effective_start: d(2026, 1, 1),
            effective_end: None,
            schedule_horizon_months: 3,
        };
        let seg = ScheduleSegmentInput {
            end_date: None,
            ..base_segment()
        };
        // today = 2026-01-15 -> horizon = 2026-04-15 -> Jan 1, Feb 1, Mar 1, Apr 1
        let out = generate_schedule(&open_plan, &[seg], d(2026, 1, 15)).unwrap();
        assert_eq!(out.horizon_end, d(2026, 4, 15));
        assert_eq!(
            out.items.iter().map(|i| i.scheduled_date).collect::<Vec<_>>(),
            vec![d(2026, 1, 1), d(2026, 2, 1), d(2026, 3, 1), d(2026, 4, 1)]
        );

        // Segment end_date earlier than horizon clamps generation
        let clamped_seg = ScheduleSegmentInput {
            end_date: Some(d(2026, 2, 15)),
            ..base_segment()
        };
        let out2 = generate_schedule(&open_plan, &[clamped_seg], d(2026, 1, 15)).unwrap();
        assert_eq!(
            out2.items.iter().map(|i| i.scheduled_date).collect::<Vec<_>>(),
            vec![d(2026, 1, 1), d(2026, 2, 1)]
        );

        // Segment starting after horizon generates nothing
        let future_seg = ScheduleSegmentInput {
            start_date: d(2026, 6, 1),
            end_date: None,
            ..base_segment()
        };
        let out3 = generate_schedule(&open_plan, &[future_seg], d(2026, 1, 15)).unwrap();
        assert!(out3.items.is_empty());
    }

    #[test]
    fn escalation_fixed_and_compounding_percentage() {
        // Fixed amount: +$50 every 12 months
        let fixed_seg = ScheduleSegmentInput {
            amount_cents: Cents(100_000),
            start_date: d(2026, 1, 1),
            end_date: Some(d(2028, 3, 1)),
            escalation_type: EscalationType::FixedAmount,
            escalation_amount_cents: Cents(5_000),
            escalation_interval_months: 12,
            ..base_segment()
        };
        assert_eq!(escalated_amount(&fixed_seg, d(2026, 1, 1)).unwrap(), Cents(100_000));
        assert_eq!(escalated_amount(&fixed_seg, d(2026, 12, 1)).unwrap(), Cents(100_000));
        assert_eq!(escalated_amount(&fixed_seg, d(2027, 1, 1)).unwrap(), Cents(105_000));
        assert_eq!(escalated_amount(&fixed_seg, d(2028, 1, 1)).unwrap(), Cents(110_000));

        // Compounding percentage: 3% every 12 months
        let pct_seg = ScheduleSegmentInput {
            amount_cents: Cents(100_000),
            start_date: d(2026, 1, 1),
            end_date: Some(d(2029, 2, 1)),
            escalation_type: EscalationType::Percentage,
            escalation_percentage: "3".parse().unwrap(),
            escalation_interval_months: 12,
            ..base_segment()
        };
        assert_eq!(escalated_amount(&pct_seg, d(2026, 6, 1)).unwrap(), Cents(100_000));
        assert_eq!(escalated_amount(&pct_seg, d(2027, 1, 1)).unwrap(), Cents(103_000));
        assert_eq!(escalated_amount(&pct_seg, d(2028, 1, 1)).unwrap(), Cents(106_090));
        // 106_090 * 1.03 = 109_272.7 -> rounds half up to 109_273
        assert_eq!(escalated_amount(&pct_seg, d(2029, 1, 1)).unwrap(), Cents(109_273));

        // Exact half-cent tie rounds half up: 100 * 1.005 = 100.5 -> 101
        let half_tie = ScheduleSegmentInput {
            amount_cents: Cents(100),
            start_date: d(2026, 1, 1),
            escalation_type: EscalationType::Percentage,
            escalation_percentage: "0.5".parse().unwrap(),
            escalation_interval_months: 6,
            ..base_segment()
        };
        assert_eq!(escalated_amount(&half_tie, d(2026, 7, 1)).unwrap(), Cents(101));
    }

    #[test]
    fn reconcile_updates_only_mismatched_pending_rows() {
        let seg_id = Uuid::from_u128(10);
        let generated = vec![
            GeneratedScheduleItem {
                segment_id: seg_id,
                scheduled_date: d(2026, 1, 1),
                amount_cents: Cents(120_000),
                line_description: "New rent".into(),
            },
            GeneratedScheduleItem {
                segment_id: seg_id,
                scheduled_date: d(2026, 2, 1),
                amount_cents: Cents(120_000),
                line_description: "New rent".into(),
            },
            GeneratedScheduleItem {
                segment_id: seg_id,
                scheduled_date: d(2026, 3, 1),
                amount_cents: Cents(120_000),
                line_description: "New rent".into(),
            },
            GeneratedScheduleItem {
                segment_id: seg_id,
                scheduled_date: d(2026, 4, 1),
                amount_cents: Cents(120_000),
                line_description: "New rent".into(),
            },
            GeneratedScheduleItem {
                segment_id: seg_id,
                scheduled_date: d(2026, 5, 1),
                amount_cents: Cents(120_000),
                line_description: "New rent".into(),
            },
        ];

        let existing = vec![
            ExistingScheduledInvoice {
                id: Uuid::from_u128(101),
                segment_id: seg_id,
                scheduled_date: d(2026, 1, 1),
                status: ScheduledInvoiceStatus::Posted,
                amount_cents: Cents(100_000),
                line_description: "Old rent".into(),
            },
            ExistingScheduledInvoice {
                id: Uuid::from_u128(102),
                segment_id: seg_id,
                scheduled_date: d(2026, 2, 1),
                status: ScheduledInvoiceStatus::Skipped,
                amount_cents: Cents(100_000),
                line_description: "Old rent".into(),
            },
            ExistingScheduledInvoice {
                id: Uuid::from_u128(103),
                segment_id: seg_id,
                scheduled_date: d(2026, 3, 1),
                status: ScheduledInvoiceStatus::SkippedWhilePaused,
                amount_cents: Cents(100_000),
                line_description: "Old rent".into(),
            },
            ExistingScheduledInvoice {
                id: Uuid::from_u128(104),
                segment_id: seg_id,
                scheduled_date: d(2026, 4, 1),
                status: ScheduledInvoiceStatus::Pending,
                amount_cents: Cents(100_000),
                line_description: "Old rent".into(),
            },
        ];

        let diff = reconcile_schedule(&generated, &existing);
        assert_eq!(diff.to_create.len(), 1);
        assert_eq!(diff.to_create[0].scheduled_date, d(2026, 5, 1));
        assert_eq!(diff.to_update.len(), 1);
        assert_eq!(diff.to_update[0].id, Uuid::from_u128(104));
        assert_eq!(diff.to_update[0].amount_cents, Cents(120_000));
        assert_eq!(diff.to_update[0].line_description, "New rent");
    }

    #[test]
    fn escalation_percentage_parsing_and_formatting() {
        assert_eq!("0".parse::<EscalationPercentage>().unwrap().ppm(), 0);
        assert_eq!("3".parse::<EscalationPercentage>().unwrap().ppm(), 30_000);
        assert_eq!("3.5".parse::<EscalationPercentage>().unwrap().ppm(), 35_000);
        assert_eq!("2.75".parse::<EscalationPercentage>().unwrap().ppm(), 27_500);
        assert_eq!("0.0001".parse::<EscalationPercentage>().unwrap().ppm(), 1);
        assert_eq!("9999.9999".parse::<EscalationPercentage>().unwrap().ppm(), 99_999_999);
        assert_eq!(EscalationPercentage::from_ppm(35_000).unwrap().to_string(), "3.5");
        assert_eq!(EscalationPercentage::from_ppm(30_000).unwrap().to_string(), "3");
        assert_eq!(EscalationPercentage::from_ppm(1).unwrap().to_string(), "0.0001");
        assert!("".parse::<EscalationPercentage>().is_err());
        assert!("-1".parse::<EscalationPercentage>().is_err());
        assert!("1.23456".parse::<EscalationPercentage>().is_err());
        assert!("10000".parse::<EscalationPercentage>().is_err());
    }

    proptest! {
        #[test]
        fn escalation_percentage_display_round_trips(ppm in 0i32..=MAX_ESCALATION_PERCENTAGE_PPM) {
            let pct = EscalationPercentage::from_ppm(ppm).unwrap();
            let s = pct.to_string();
            let parsed: EscalationPercentage = s.parse().unwrap();
            prop_assert_eq!(parsed, pct);
        }

        #[test]
        fn due_date_is_always_on_or_after_issue_date(
            year in 2020i32..=2035i32,
            month in 1u32..=12u32,
            day_offset in 0u32..28u32,
            due_day in 1u8..=31u8,
            net_days in 0i32..=365i32,
        ) {
            let issue = NaiveDate::from_ymd_opt(year, month, 1 + day_offset).unwrap();
            let net = compute_due_date(issue, DueMode::NetTerms, net_days, None).unwrap();
            prop_assert!(net >= issue);
            let dom = compute_due_date(issue, DueMode::DayOfMonth, 0, Some(due_day)).unwrap();
            prop_assert!(dom > issue);
        }

        #[test]
        fn generated_dates_are_strictly_increasing_and_in_bounds(
            freq_idx in 0u8..4u8,
            billing_day in 1u8..=28u8,
            horizon_months in 1u8..=24u8,
        ) {
            let freq = match freq_idx {
                0 => BillingFrequency::Monthly,
                1 => BillingFrequency::Quarterly,
                2 => BillingFrequency::Annually,
                _ => BillingFrequency::Weekly,
            };
            let start = d(2026, 1, 15);
            let horizon_end = add_months_clamped(start, u32::from(horizon_months));
            let seg = ScheduleSegmentInput {
                frequency: freq,
                start_date: start,
                end_date: None,
                billing_day,
                ..base_segment()
            };
            let dates = billing_dates_for_segment(&seg, horizon_end);
            for w in dates.windows(2) {
                prop_assert!(w[0] < w[1]);
            }
            for dt in dates {
                prop_assert!(dt >= start && dt <= horizon_end);
            }
        }

        #[test]
        fn percentage_escalation_is_monotone_non_decreasing(
            base in 1i64..=10_000_000i64,
            ppm in 0i32..=500_000i32,
            interval in 1i32..=24i32,
            m1 in 0u32..=60u32,
            m2 in 0u32..=60u32,
        ) {
            let (early, late) = if m1 <= m2 { (m1, m2) } else { (m2, m1) };
            let start = d(2026, 1, 1);
            let seg = ScheduleSegmentInput {
                amount_cents: Cents(base),
                start_date: start,
                escalation_type: EscalationType::Percentage,
                escalation_percentage: EscalationPercentage::from_ppm(ppm).unwrap(),
                escalation_interval_months: interval,
                ..base_segment()
            };
            let a1 = escalated_amount(&seg, add_months_clamped(start, early)).unwrap();
            let a2 = escalated_amount(&seg, add_months_clamped(start, late)).unwrap();
            prop_assert!(a1 >= Cents(base));
            prop_assert!(a2 >= a1);
        }
    }
}
