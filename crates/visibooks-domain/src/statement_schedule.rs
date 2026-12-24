//! Pure scheduled customer statement rules and date math (issue #81).
//!
//! No I/O, no clock, no database. Covers:
//! - Schedule status (`active`, `paused`), frequency (`weekly`, `monthly`),
//!   and monthly day (`1..=28` or `"last"` for the last day of the month)
//! - Pure weekly and monthly next-run calculation (including leap years,
//!   month ends, year rollovers, `"last"`, and future `start_on` dates)
//! - Statement lookback window (`run_on - (lookback_days - 1)`..`run_on`)
//! - Deterministic per-day run key (`schedule:<id>:<run_on>`) so same-day
//!   reruns never send a customer the same statement twice
//! - Field validation, defaults from `start_on`, template defaults, and CC
//!   email normalization

use std::collections::HashSet;
use std::fmt;
use std::str::FromStr;

use chrono::{Datelike, Duration, NaiveDate};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};
use thiserror::Error;
use uuid::Uuid;

use crate::account::ParseEnumError;
use crate::contact_statement::DEFAULT_STATEMENT_MESSAGE_TEMPLATE;
use crate::mail::{self, MailValidationError};

pub const MAX_NAME_CHARS: usize = 200;
pub const MIN_LOOKBACK_DAYS: i32 = 1;
pub const MAX_LOOKBACK_DAYS: i32 = 365;
pub const DEFAULT_LOOKBACK_DAYS: i32 = 30;
pub const MAX_SUBJECT_TEMPLATE_CHARS: usize = 500;
pub const MAX_BODY_TEMPLATE_CHARS: usize = 20_000;

/// Default subject template for scheduled customer statements.
pub const DEFAULT_SCHEDULE_SUBJECT_TEMPLATE: &str = "Statement from {{ company_name }} for {{ customer_name }}";

/// Default body template for scheduled customer statements (reuses the single
/// `{{ x }}` statement template from [`crate::contact_statement`]).
pub const DEFAULT_SCHEDULE_BODY_TEMPLATE: &str = DEFAULT_STATEMENT_MESSAGE_TEMPLATE;

/// Lifecycle state of a customer statement schedule.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScheduleStatus {
    Active,
    Paused,
}

impl ScheduleStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            ScheduleStatus::Active => "active",
            ScheduleStatus::Paused => "paused",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "active" => ScheduleStatus::Active,
            "paused" => ScheduleStatus::Paused,
            _ => return None,
        })
    }

    /// Maps the legacy Rails `books_statement_schedules.status` integer enum.
    pub const fn from_rails_enum(raw: i32) -> Option<Self> {
        match raw {
            0 => Some(ScheduleStatus::Active),
            1 => Some(ScheduleStatus::Paused),
            _ => None,
        }
    }
}

impl fmt::Display for ScheduleStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ScheduleStatus {
    type Err = ParseEnumError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| ParseEnumError {
            kind: "schedule_status",
            value: s.to_owned(),
        })
    }
}

/// Recurrence cadence of a customer statement schedule.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScheduleFrequency {
    Weekly,
    Monthly,
}

impl ScheduleFrequency {
    pub const fn as_str(self) -> &'static str {
        match self {
            ScheduleFrequency::Weekly => "weekly",
            ScheduleFrequency::Monthly => "monthly",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "weekly" => ScheduleFrequency::Weekly,
            "monthly" => ScheduleFrequency::Monthly,
            _ => return None,
        })
    }

    /// Maps the legacy Rails `books_statement_schedules.frequency` integer enum.
    pub const fn from_rails_enum(raw: i32) -> Option<Self> {
        match raw {
            0 => Some(ScheduleFrequency::Weekly),
            1 => Some(ScheduleFrequency::Monthly),
            _ => None,
        }
    }
}

impl fmt::Display for ScheduleFrequency {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ScheduleFrequency {
    type Err = ParseEnumError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| ParseEnumError {
            kind: "schedule_frequency",
            value: s.to_owned(),
        })
    }
}

/// Monthly run day: a fixed day `1..=28` or `"last"` (the last calendar day of
/// each month: 28/29 in February, 30 in April/June/September/November, 31 in
/// 31-day months).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DayOfMonth {
    Day(u8),
    Last,
}

impl DayOfMonth {
    pub fn from_u8(day: u8) -> Option<Self> {
        (1..=28).contains(&day).then_some(DayOfMonth::Day(day))
    }

    /// Defaults a monthly schedule's run day from `start_on`: days `1..=28`
    /// stay exact; days `29..=31` map to [`DayOfMonth::Last`] instead of
    /// silently capping at 28.
    pub fn default_from_date(date: NaiveDate) -> Self {
        let day = date.day();
        if day > 28 {
            DayOfMonth::Last
        } else {
            DayOfMonth::Day(day as u8)
        }
    }

    /// Reconstructs [`DayOfMonth`] from Postgres columns
    /// `(day_of_month, day_of_month_last)`.
    pub fn from_db(day_of_month: Option<i16>, day_of_month_last: bool) -> Option<Self> {
        match (day_of_month, day_of_month_last) {
            (None, true) => Some(DayOfMonth::Last),
            (Some(d), false) if (1..=28).contains(&d) => Some(DayOfMonth::Day(d as u8)),
            _ => None,
        }
    }

    /// Encodes [`DayOfMonth`] into Postgres columns
    /// `(day_of_month, day_of_month_last)`.
    pub const fn to_db(self) -> (Option<i16>, bool) {
        match self {
            DayOfMonth::Day(d) => (Some(d as i16), false),
            DayOfMonth::Last => (None, true),
        }
    }
}

impl fmt::Display for DayOfMonth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DayOfMonth::Day(d) => write!(f, "{d}"),
            DayOfMonth::Last => f.write_str("last"),
        }
    }
}

impl Serialize for DayOfMonth {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match *self {
            DayOfMonth::Day(d) => serializer.serialize_u8(d),
            DayOfMonth::Last => serializer.serialize_str("last"),
        }
    }
}

impl<'de> Deserialize<'de> for DayOfMonth {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;

        impl de::Visitor<'_> for Visitor {
            type Value = DayOfMonth;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("an integer between 1 and 28 or the string \"last\"")
            }

            fn visit_i64<E: de::Error>(self, v: i64) -> Result<Self::Value, E> {
                if (1..=28).contains(&v) {
                    Ok(DayOfMonth::Day(v as u8))
                } else {
                    Err(E::custom(format!(
                        "day_of_month must be between 1 and 28 or \"last\" (got {v})"
                    )))
                }
            }

            fn visit_u64<E: de::Error>(self, v: u64) -> Result<Self::Value, E> {
                if (1..=28).contains(&v) {
                    Ok(DayOfMonth::Day(v as u8))
                } else {
                    Err(E::custom(format!(
                        "day_of_month must be between 1 and 28 or \"last\" (got {v})"
                    )))
                }
            }

            fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                if v.trim().eq_ignore_ascii_case("last") {
                    Ok(DayOfMonth::Last)
                } else {
                    Err(E::custom(format!(
                        "day_of_month must be an integer 1..=28 or \"last\" (got {v:?})"
                    )))
                }
            }
        }

        deserializer.deserialize_any(Visitor)
    }
}

/// Outcome recorded for one execution of a statement schedule in
/// `statement_schedule_runs`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScheduleRunStatus {
    Completed,
    SkippedDailyCap,
    Failed,
}

impl ScheduleRunStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            ScheduleRunStatus::Completed => "completed",
            ScheduleRunStatus::SkippedDailyCap => "skipped_daily_cap",
            ScheduleRunStatus::Failed => "failed",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "completed" => ScheduleRunStatus::Completed,
            "skipped_daily_cap" => ScheduleRunStatus::SkippedDailyCap,
            "failed" => ScheduleRunStatus::Failed,
            _ => return None,
        })
    }
}

impl fmt::Display for ScheduleRunStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ScheduleRunStatus {
    type Err = ParseEnumError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| ParseEnumError {
            kind: "schedule_run_status",
            value: s.to_owned(),
        })
    }
}

/// Validation errors for schedule definitions and date calculations.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ScheduleValidationError {
    #[error("name must be 1-{MAX_NAME_CHARS} non-blank characters")]
    InvalidName,
    #[error("lookback_days must be between {MIN_LOOKBACK_DAYS} and {MAX_LOOKBACK_DAYS}")]
    InvalidLookbackDays,
    #[error("day_of_week must be between 0 (Sunday) and 6 (Saturday)")]
    InvalidDayOfWeek,
    #[error("day_of_month must be between 1 and 28 or \"last\"")]
    InvalidDayOfMonth,
    #[error("day_of_month is not allowed for weekly schedules")]
    DayOfMonthNotAllowedForWeekly,
    #[error("day_of_week is not allowed for monthly schedules")]
    DayOfWeekNotAllowedForMonthly,
    #[error("subject_template must be at most {MAX_SUBJECT_TEMPLATE_CHARS} characters")]
    SubjectTemplateTooLong,
    #[error("body_template must be at most {MAX_BODY_TEMPLATE_CHARS} characters")]
    BodyTemplateTooLong,
    #[error("invalid cc_emails: {0}")]
    InvalidCcEmails(#[from] MailValidationError),
    #[error("schedule date calculation overflowed valid date bounds")]
    DateOverflow,
}

/// Returns the 0..=6 weekday (0 = Sunday, 6 = Saturday) for `date`, matching
/// Ruby's `Date#wday`.
pub fn default_day_of_week(date: NaiveDate) -> u8 {
    date.weekday().num_days_from_sunday() as u8
}

/// Returns the last calendar date of `(year, month)`.
pub fn last_day_of_month(year: i32, month: u32) -> Option<NaiveDate> {
    let (next_year, next_month) = next_year_month(year, month)?;
    let first_of_next = NaiveDate::from_ymd_opt(next_year, next_month, 1)?;
    first_of_next.pred_opt()
}

fn next_year_month(year: i32, month: u32) -> Option<(i32, u32)> {
    if !(1..=12).contains(&month) {
        return None;
    }
    if month == 12 {
        Some((year.checked_add(1)?, 1))
    } else {
        Some((year, month + 1))
    }
}

fn monthly_candidate(year: i32, month: u32, dom: DayOfMonth) -> Option<NaiveDate> {
    match dom {
        DayOfMonth::Day(d) => NaiveDate::from_ymd_opt(year, month, u32::from(d)),
        DayOfMonth::Last => last_day_of_month(year, month),
    }
}

/// Pure next-run calculation for a weekly or monthly schedule on or after
/// `max(from, start_on)`.
///
/// - Weekly: `day_of_week` in `0..=6` (0 = Sunday .. 6 = Saturday).
/// - Monthly: `day_of_month` in `1..=28` or [`DayOfMonth::Last`] (last calendar
///   day of the month, handling 28/29/30/31-day months and leap years).
pub fn compute_next_run_on(
    frequency: ScheduleFrequency,
    day_of_week: Option<u8>,
    day_of_month: Option<DayOfMonth>,
    start_on: NaiveDate,
    from: NaiveDate,
) -> Result<NaiveDate, ScheduleValidationError> {
    let anchor = from.max(start_on);
    match frequency {
        ScheduleFrequency::Weekly => {
            if day_of_month.is_some() {
                return Err(ScheduleValidationError::DayOfMonthNotAllowedForWeekly);
            }
            let dow = day_of_week.ok_or(ScheduleValidationError::InvalidDayOfWeek)?;
            if dow > 6 {
                return Err(ScheduleValidationError::InvalidDayOfWeek);
            }
            let anchor_wday = i64::from(anchor.weekday().num_days_from_sunday());
            let days_until = (i64::from(dow) - anchor_wday).rem_euclid(7);
            anchor
                .checked_add_signed(Duration::days(days_until))
                .ok_or(ScheduleValidationError::DateOverflow)
        }
        ScheduleFrequency::Monthly => {
            if day_of_week.is_some() {
                return Err(ScheduleValidationError::DayOfWeekNotAllowedForMonthly);
            }
            let dom = day_of_month.ok_or(ScheduleValidationError::InvalidDayOfMonth)?;
            if let DayOfMonth::Day(d) = dom
                && !(1..=28).contains(&d)
            {
                return Err(ScheduleValidationError::InvalidDayOfMonth);
            }
            let candidate =
                monthly_candidate(anchor.year(), anchor.month(), dom).ok_or(ScheduleValidationError::DateOverflow)?;
            if candidate >= anchor {
                Ok(candidate)
            } else {
                let (ny, nm) =
                    next_year_month(anchor.year(), anchor.month()).ok_or(ScheduleValidationError::DateOverflow)?;
                monthly_candidate(ny, nm, dom).ok_or(ScheduleValidationError::DateOverflow)
            }
        }
    }
}

/// Computes the next run date after a schedule has completed a run on `ran_on`
/// (starting from `ran_on + 1 day`).
pub fn advance_next_run_on(
    frequency: ScheduleFrequency,
    day_of_week: Option<u8>,
    day_of_month: Option<DayOfMonth>,
    start_on: NaiveDate,
    ran_on: NaiveDate,
) -> Result<NaiveDate, ScheduleValidationError> {
    let next_day = ran_on.succ_opt().ok_or(ScheduleValidationError::DateOverflow)?;
    compute_next_run_on(frequency, day_of_week, day_of_month, start_on, next_day)
}

/// Computes the inclusive statement window `[run_on - (lookback_days - 1), run_on]`.
pub fn statement_window(
    run_on: NaiveDate,
    lookback_days: i32,
) -> Result<(NaiveDate, NaiveDate), ScheduleValidationError> {
    if !(MIN_LOOKBACK_DAYS..=MAX_LOOKBACK_DAYS).contains(&lookback_days) {
        return Err(ScheduleValidationError::InvalidLookbackDays);
    }
    let from = run_on
        .checked_sub_signed(Duration::days(i64::from(lookback_days - 1)))
        .ok_or(ScheduleValidationError::DateOverflow)?;
    Ok((from, run_on))
}

/// Deterministic run key per `(schedule_id, run_on)` so a same-day rerun
/// detects already-sent statements and never sends duplicates to the same
/// contact on the same day.
pub fn schedule_run_key(schedule_id: Uuid, run_on: NaiveDate) -> String {
    format!("schedule:{schedule_id}:{run_on}")
}

/// Validated, normalized schedule fields ready for persistence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedScheduleFields {
    pub name: String,
    pub frequency: ScheduleFrequency,
    pub day_of_week: Option<u8>,
    pub day_of_month: Option<DayOfMonth>,
    pub start_on: NaiveDate,
    pub lookback_days: i32,
    pub subject_template: String,
    pub body_template: String,
    pub cc_emails: Vec<String>,
    pub excluded_contact_ids: Vec<Uuid>,
}

/// Unvalidated schedule fields passed to [`validate_schedule_fields`].
pub struct RawScheduleFields<'a> {
    pub name: &'a str,
    pub frequency: ScheduleFrequency,
    pub day_of_week: Option<i16>,
    pub day_of_month: Option<DayOfMonth>,
    pub start_on: NaiveDate,
    pub lookback_days: i32,
    pub subject_template: Option<&'a str>,
    pub body_template: Option<&'a str>,
    pub cc_emails: &'a [String],
    pub excluded_contact_ids: &'a [Uuid],
}

/// Validates and normalizes all schedule fields, applying day defaults from
/// `start_on` and default `{{ x }}` templates when blank/omitted.
pub fn validate_schedule_fields(
    raw: RawScheduleFields<'_>,
) -> Result<ValidatedScheduleFields, ScheduleValidationError> {
    let name = raw.name.trim();
    if name.is_empty() || name.chars().count() > MAX_NAME_CHARS {
        return Err(ScheduleValidationError::InvalidName);
    }

    if !(MIN_LOOKBACK_DAYS..=MAX_LOOKBACK_DAYS).contains(&raw.lookback_days) {
        return Err(ScheduleValidationError::InvalidLookbackDays);
    }

    let (day_of_week, day_of_month) = match raw.frequency {
        ScheduleFrequency::Weekly => {
            if raw.day_of_month.is_some() {
                return Err(ScheduleValidationError::DayOfMonthNotAllowedForWeekly);
            }
            let dow = match raw.day_of_week {
                Some(d) if (0..=6).contains(&d) => d as u8,
                Some(_) => return Err(ScheduleValidationError::InvalidDayOfWeek),
                None => default_day_of_week(raw.start_on),
            };
            (Some(dow), None)
        }
        ScheduleFrequency::Monthly => {
            if raw.day_of_week.is_some() {
                return Err(ScheduleValidationError::DayOfWeekNotAllowedForMonthly);
            }
            let dom = match raw.day_of_month {
                Some(DayOfMonth::Day(d)) if (1..=28).contains(&d) => DayOfMonth::Day(d),
                Some(DayOfMonth::Day(_)) => return Err(ScheduleValidationError::InvalidDayOfMonth),
                Some(DayOfMonth::Last) => DayOfMonth::Last,
                None => DayOfMonth::default_from_date(raw.start_on),
            };
            (None, Some(dom))
        }
    };

    let subject_template = match raw.subject_template.map(str::trim).filter(|s| !s.is_empty()) {
        Some(s) => {
            if s.chars().count() > MAX_SUBJECT_TEMPLATE_CHARS {
                return Err(ScheduleValidationError::SubjectTemplateTooLong);
            }
            s.to_owned()
        }
        None => DEFAULT_SCHEDULE_SUBJECT_TEMPLATE.to_owned(),
    };

    let body_template = match raw.body_template.map(str::trim).filter(|s| !s.is_empty()) {
        Some(s) => {
            if s.chars().count() > MAX_BODY_TEMPLATE_CHARS {
                return Err(ScheduleValidationError::BodyTemplateTooLong);
            }
            s.to_owned()
        }
        None => DEFAULT_SCHEDULE_BODY_TEMPLATE.to_owned(),
    };

    let cc_emails = mail::normalize_recipients(raw.cc_emails)?;

    let mut seen_contacts = HashSet::with_capacity(raw.excluded_contact_ids.len());
    let excluded_contact_ids: Vec<Uuid> = raw
        .excluded_contact_ids
        .iter()
        .copied()
        .filter(|id| seen_contacts.insert(*id))
        .collect();

    Ok(ValidatedScheduleFields {
        name: name.to_owned(),
        frequency: raw.frequency,
        day_of_week,
        day_of_month,
        start_on: raw.start_on,
        lookback_days: raw.lookback_days,
        subject_template,
        body_template,
        cc_emails,
        excluded_contact_ids,
    })
}

/// Delivery tracking summary aggregated from SES webhook events for a schedule
/// run (`statement_email_delivered`, `statement_email_opened`,
/// `statement_email_link_clicked`, `statement_email_bounced`,
/// `statement_email_complaint`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduleDeliverySummary {
    pub delivered: i64,
    pub opened: i64,
    pub clicked: i64,
    pub bounced: i64,
    pub complaints: i64,
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    fn d(y: i32, m: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, day).unwrap()
    }

    #[test]
    fn weekly_next_run_same_day_later_day_wrap_and_future_start() {
        // 2026-03-25 is Wednesday (wday = 3).
        assert_eq!(default_day_of_week(d(2026, 3, 25)), 3);

        // Same weekday -> today.
        assert_eq!(
            compute_next_run_on(ScheduleFrequency::Weekly, Some(3), None, d(2026, 3, 1), d(2026, 3, 25)).unwrap(),
            d(2026, 3, 25)
        );

        // Friday (5) from Wednesday (3) -> +2 days.
        assert_eq!(
            compute_next_run_on(ScheduleFrequency::Weekly, Some(5), None, d(2026, 3, 1), d(2026, 3, 25)).unwrap(),
            d(2026, 3, 27)
        );

        // Sunday (0) from Wednesday (3) -> +4 days.
        assert_eq!(
            compute_next_run_on(ScheduleFrequency::Weekly, Some(0), None, d(2026, 3, 1), d(2026, 3, 25)).unwrap(),
            d(2026, 3, 29)
        );

        // Future start_on (2026-04-01 Wednesday), Friday (5) -> 2026-04-03.
        assert_eq!(
            compute_next_run_on(ScheduleFrequency::Weekly, Some(5), None, d(2026, 4, 1), d(2026, 3, 10)).unwrap(),
            d(2026, 4, 3)
        );

        // Advance after running on Wednesday 2026-03-25 -> next Wednesday 2026-04-01.
        assert_eq!(
            advance_next_run_on(ScheduleFrequency::Weekly, Some(3), None, d(2026, 3, 1), d(2026, 3, 25)).unwrap(),
            d(2026, 4, 1)
        );
    }

    #[test]
    fn monthly_fixed_day_handles_month_rollover_year_end_and_future_start() {
        // On day -> same day.
        assert_eq!(
            compute_next_run_on(
                ScheduleFrequency::Monthly,
                None,
                Some(DayOfMonth::Day(15)),
                d(2026, 1, 1),
                d(2026, 3, 15)
            )
            .unwrap(),
            d(2026, 3, 15)
        );

        // Past day -> next month.
        assert_eq!(
            compute_next_run_on(
                ScheduleFrequency::Monthly,
                None,
                Some(DayOfMonth::Day(15)),
                d(2026, 1, 1),
                d(2026, 3, 16)
            )
            .unwrap(),
            d(2026, 4, 15)
        );

        // December past day -> January next year.
        assert_eq!(
            compute_next_run_on(
                ScheduleFrequency::Monthly,
                None,
                Some(DayOfMonth::Day(10)),
                d(2026, 1, 1),
                d(2026, 12, 11)
            )
            .unwrap(),
            d(2027, 1, 10)
        );

        // Future start_on after day_of_month in start_on's month -> following month.
        assert_eq!(
            compute_next_run_on(
                ScheduleFrequency::Monthly,
                None,
                Some(DayOfMonth::Day(10)),
                d(2026, 5, 20),
                d(2026, 3, 1)
            )
            .unwrap(),
            d(2026, 6, 10)
        );

        // Advance from 2026-03-26 -> 2026-04-26.
        assert_eq!(
            advance_next_run_on(
                ScheduleFrequency::Monthly,
                None,
                Some(DayOfMonth::Day(26)),
                d(2026, 3, 1),
                d(2026, 3, 26)
            )
            .unwrap(),
            d(2026, 4, 26)
        );
    }

    #[test]
    fn monthly_last_handles_month_ends_leap_years_and_year_rollover() {
        // Non-leap February 2026 -> Feb 28.
        assert_eq!(
            compute_next_run_on(
                ScheduleFrequency::Monthly,
                None,
                Some(DayOfMonth::Last),
                d(2026, 1, 1),
                d(2026, 2, 10)
            )
            .unwrap(),
            d(2026, 2, 28)
        );

        // Leap February 2024 -> Feb 29.
        assert_eq!(
            compute_next_run_on(
                ScheduleFrequency::Monthly,
                None,
                Some(DayOfMonth::Last),
                d(2024, 1, 1),
                d(2024, 2, 28)
            )
            .unwrap(),
            d(2024, 2, 29)
        );

        // Century non-leap 1900 vs 400-year leap 2000.
        assert_eq!(last_day_of_month(1900, 2), Some(d(1900, 2, 28)));
        assert_eq!(last_day_of_month(2000, 2), Some(d(2000, 2, 29)));

        // Advance Jan 31 (leap year) -> Feb 29 -> Mar 31 -> Apr 30.
        let r1 = advance_next_run_on(
            ScheduleFrequency::Monthly,
            None,
            Some(DayOfMonth::Last),
            d(2024, 1, 1),
            d(2024, 1, 31),
        )
        .unwrap();
        assert_eq!(r1, d(2024, 2, 29));
        let r2 = advance_next_run_on(
            ScheduleFrequency::Monthly,
            None,
            Some(DayOfMonth::Last),
            d(2024, 1, 1),
            r1,
        )
        .unwrap();
        assert_eq!(r2, d(2024, 3, 31));
        let r3 = advance_next_run_on(
            ScheduleFrequency::Monthly,
            None,
            Some(DayOfMonth::Last),
            d(2024, 1, 1),
            r2,
        )
        .unwrap();
        assert_eq!(r3, d(2024, 4, 30));

        // Year rollover: Dec 31 -> Jan 31 next year -> Feb 28 (non-leap).
        let jan = advance_next_run_on(
            ScheduleFrequency::Monthly,
            None,
            Some(DayOfMonth::Last),
            d(2026, 1, 1),
            d(2026, 12, 31),
        )
        .unwrap();
        assert_eq!(jan, d(2027, 1, 31));
        let feb = advance_next_run_on(
            ScheduleFrequency::Monthly,
            None,
            Some(DayOfMonth::Last),
            d(2026, 1, 1),
            jan,
        )
        .unwrap();
        assert_eq!(feb, d(2027, 2, 28));

        // Future start_on in a 30-day month.
        assert_eq!(
            compute_next_run_on(
                ScheduleFrequency::Monthly,
                None,
                Some(DayOfMonth::Last),
                d(2026, 4, 15),
                d(2026, 3, 1)
            )
            .unwrap(),
            d(2026, 4, 30)
        );
    }

    #[test]
    fn day_of_month_serde_roundtrip_and_rejects_out_of_range() {
        assert_eq!(serde_json::to_string(&DayOfMonth::Day(1)).unwrap(), "1");
        assert_eq!(serde_json::to_string(&DayOfMonth::Day(28)).unwrap(), "28");
        assert_eq!(serde_json::to_string(&DayOfMonth::Last).unwrap(), "\"last\"");

        assert_eq!(serde_json::from_str::<DayOfMonth>("15").unwrap(), DayOfMonth::Day(15));
        assert_eq!(
            serde_json::from_str::<DayOfMonth>("\"last\"").unwrap(),
            DayOfMonth::Last
        );
        assert_eq!(
            serde_json::from_str::<DayOfMonth>("\"LAST\"").unwrap(),
            DayOfMonth::Last
        );

        assert!(serde_json::from_str::<DayOfMonth>("0").is_err());
        assert!(serde_json::from_str::<DayOfMonth>("29").is_err());
        assert!(serde_json::from_str::<DayOfMonth>("31").is_err());
        assert!(serde_json::from_str::<DayOfMonth>("-1").is_err());
        assert!(serde_json::from_str::<DayOfMonth>("\"first\"").is_err());
    }

    #[test]
    fn validation_defaults_days_from_start_on_and_templates() {
        // Monthly with start_on on 31st defaults to Last instead of silently capping at 28.
        let v = validate_schedule_fields(RawScheduleFields {
            name: "  Month End  ",
            frequency: ScheduleFrequency::Monthly,
            day_of_week: None,
            day_of_month: None,
            start_on: d(2026, 3, 31),
            lookback_days: 30,
            subject_template: None,
            body_template: Some("   "),
            cc_emails: &["Owner@Example.Test".into(), "owner@example.test".into()],
            excluded_contact_ids: &[Uuid::from_u128(1), Uuid::from_u128(1), Uuid::from_u128(2)],
        })
        .unwrap();
        assert_eq!(v.name, "Month End");
        assert_eq!(v.day_of_month, Some(DayOfMonth::Last));
        assert_eq!(v.day_of_week, None);
        assert_eq!(v.subject_template, DEFAULT_SCHEDULE_SUBJECT_TEMPLATE);
        assert_eq!(v.body_template, DEFAULT_SCHEDULE_BODY_TEMPLATE);
        assert_eq!(v.cc_emails, vec!["Owner@Example.Test"]);
        assert_eq!(v.excluded_contact_ids, vec![Uuid::from_u128(1), Uuid::from_u128(2)]);

        // Monthly with start_on on 14th defaults to Day(14).
        let v2 = validate_schedule_fields(RawScheduleFields {
            name: "Mid-Month",
            frequency: ScheduleFrequency::Monthly,
            day_of_week: None,
            day_of_month: None,
            start_on: d(2026, 3, 14),
            lookback_days: 15,
            subject_template: Some("Custom"),
            body_template: Some("Body"),
            cc_emails: &[],
            excluded_contact_ids: &[],
        })
        .unwrap();
        assert_eq!(v2.day_of_month, Some(DayOfMonth::Day(14)));

        // Weekly defaults to start_on weekday (2026-03-26 is Thursday = 4).
        let v3 = validate_schedule_fields(RawScheduleFields {
            name: "Weekly",
            frequency: ScheduleFrequency::Weekly,
            day_of_week: None,
            day_of_month: None,
            start_on: d(2026, 3, 26),
            lookback_days: 7,
            subject_template: None,
            body_template: None,
            cc_emails: &[],
            excluded_contact_ids: &[],
        })
        .unwrap();
        assert_eq!(v3.day_of_week, Some(4));
        assert_eq!(v3.day_of_month, None);
    }

    #[test]
    fn validation_refuses_mismatched_day_and_invalid_bounds() {
        assert_eq!(
            validate_schedule_fields(RawScheduleFields {
                name: "Bad",
                frequency: ScheduleFrequency::Weekly,
                day_of_week: Some(1),
                day_of_month: Some(DayOfMonth::Day(15)),
                start_on: d(2026, 3, 1),
                lookback_days: 30,
                subject_template: None,
                body_template: None,
                cc_emails: &[],
                excluded_contact_ids: &[],
            }),
            Err(ScheduleValidationError::DayOfMonthNotAllowedForWeekly)
        );
        assert_eq!(
            validate_schedule_fields(RawScheduleFields {
                name: "Bad",
                frequency: ScheduleFrequency::Monthly,
                day_of_week: Some(2),
                day_of_month: Some(DayOfMonth::Day(15)),
                start_on: d(2026, 3, 1),
                lookback_days: 30,
                subject_template: None,
                body_template: None,
                cc_emails: &[],
                excluded_contact_ids: &[],
            }),
            Err(ScheduleValidationError::DayOfWeekNotAllowedForMonthly)
        );
        assert_eq!(
            validate_schedule_fields(RawScheduleFields {
                name: "Bad",
                frequency: ScheduleFrequency::Weekly,
                day_of_week: Some(7),
                day_of_month: None,
                start_on: d(2026, 3, 1),
                lookback_days: 30,
                subject_template: None,
                body_template: None,
                cc_emails: &[],
                excluded_contact_ids: &[],
            }),
            Err(ScheduleValidationError::InvalidDayOfWeek)
        );
        assert_eq!(
            statement_window(d(2026, 3, 26), 30).unwrap(),
            (d(2026, 2, 25), d(2026, 3, 26))
        );
        assert_eq!(
            statement_window(d(2026, 3, 26), 1).unwrap(),
            (d(2026, 3, 26), d(2026, 3, 26))
        );
        assert_eq!(
            statement_window(d(2026, 3, 26), 0),
            Err(ScheduleValidationError::InvalidLookbackDays)
        );
        assert_eq!(
            statement_window(d(2026, 3, 26), 366),
            Err(ScheduleValidationError::InvalidLookbackDays)
        );
    }

    fn arb_date() -> impl Strategy<Value = NaiveDate> {
        (2000i32..=2040i32, 1u32..=12u32, 1u32..=28u32)
            .prop_map(|(y, m, day)| NaiveDate::from_ymd_opt(y, m, day).unwrap())
    }

    proptest! {
        #[test]
        fn weekly_next_run_invariants(
            dow in 0u8..=6u8,
            start_on in arb_date(),
            from in arb_date(),
        ) {
            let next = compute_next_run_on(ScheduleFrequency::Weekly, Some(dow), None, start_on, from).unwrap();
            let anchor = from.max(start_on);
            prop_assert!(next >= anchor);
            prop_assert!((next - anchor).num_days() < 7);
            prop_assert_eq!(next.weekday().num_days_from_sunday() as u8, dow);

            let after = advance_next_run_on(ScheduleFrequency::Weekly, Some(dow), None, start_on, next).unwrap();
            prop_assert_eq!((after - next).num_days(), 7);
        }

        #[test]
        fn monthly_next_run_invariants(
            dom_choice in 0u8..=28u8,
            start_on in arb_date(),
            from in arb_date(),
        ) {
            let dom = if dom_choice == 0 { DayOfMonth::Last } else { DayOfMonth::Day(dom_choice) };
            let next = compute_next_run_on(ScheduleFrequency::Monthly, None, Some(dom), start_on, from).unwrap();
            let anchor = from.max(start_on);
            prop_assert!(next >= anchor);
            match dom {
                DayOfMonth::Day(d) => prop_assert_eq!(next.day() as u8, d),
                DayOfMonth::Last => prop_assert_eq!(next, last_day_of_month(next.year(), next.month()).unwrap()),
            }

            let after = advance_next_run_on(ScheduleFrequency::Monthly, None, Some(dom), start_on, next).unwrap();
            prop_assert!(after > next);
            match dom {
                DayOfMonth::Day(d) => prop_assert_eq!(after.day() as u8, d),
                DayOfMonth::Last => prop_assert_eq!(after, last_day_of_month(after.year(), after.month()).unwrap()),
            }
        }
    }
}
