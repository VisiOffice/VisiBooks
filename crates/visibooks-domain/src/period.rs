//! Pure accounting period rules: status transitions, date ranges, overlap
//! checks and calendar-month auto-creation. No I/O and no clock.

use chrono::{Datelike, Days, NaiveDate};
use serde::{Deserialize, Serialize};

/// Whether a period accepts edits/postings.
///
/// The unused `locked` status from the Rails app is intentionally omitted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PeriodStatus {
    Open,
    Closed,
}

impl PeriodStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            PeriodStatus::Open => "open",
            PeriodStatus::Closed => "closed",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "open" => PeriodStatus::Open,
            "closed" => PeriodStatus::Closed,
            _ => return None,
        })
    }

    /// Only open periods accept journal edits and postings.
    pub fn accepts_edits(self) -> bool {
        self == PeriodStatus::Open
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PeriodRuleError {
    #[error("name must be 1-200 characters")]
    InvalidName,
    #[error("end_date must be on or after start_date")]
    EndBeforeStart,
    #[error("cannot change dates of a closed period")]
    CannotChangeDatesWhenClosed,
    #[error("closed periods cannot be deleted; reopen the period first")]
    CannotDeleteWhenClosed,
    #[error("period is already closed")]
    AlreadyClosed,
    #[error("only closed periods can be reopened")]
    NotClosed,
    #[error("period covering {date} is closed")]
    PeriodLocked { date: NaiveDate },
}

impl PeriodRuleError {
    pub const fn code(&self) -> &'static str {
        match self {
            PeriodRuleError::InvalidName => "invalid_period_name",
            PeriodRuleError::EndBeforeStart => "end_before_start",
            PeriodRuleError::CannotChangeDatesWhenClosed => "period_closed",
            PeriodRuleError::CannotDeleteWhenClosed => "period_closed",
            PeriodRuleError::AlreadyClosed => "period_already_closed",
            PeriodRuleError::NotClosed => "period_not_closed",
            PeriodRuleError::PeriodLocked { .. } => "period_locked",
        }
    }
}

/// Validates and trims a period name (1-200 characters).
pub fn validate_name(raw: &str) -> Result<&str, PeriodRuleError> {
    let name = raw.trim();
    let len = name.chars().count();
    if len == 0 || len > 200 {
        return Err(PeriodRuleError::InvalidName);
    }
    Ok(name)
}

/// Validates that `end_date >= start_date`.
pub fn validate_dates(start_date: NaiveDate, end_date: NaiveDate) -> Result<(), PeriodRuleError> {
    if end_date < start_date {
        return Err(PeriodRuleError::EndBeforeStart);
    }
    Ok(())
}

/// Whether two inclusive date ranges `[a_start, a_end]` and `[b_start, b_end]` share at least one day.
pub fn ranges_overlap(a_start: NaiveDate, a_end: NaiveDate, b_start: NaiveDate, b_end: NaiveDate) -> bool {
    a_start <= b_end && b_start <= a_end
}

/// Whether an inclusive date range `[start_date, end_date]` contains `date`.
pub fn range_contains(start_date: NaiveDate, end_date: NaiveDate, date: NaiveDate) -> bool {
    start_date <= date && date <= end_date
}

/// Whether dates on a period with `status` may be modified.
pub fn can_update_dates(status: PeriodStatus) -> Result<(), PeriodRuleError> {
    if status.accepts_edits() {
        Ok(())
    } else {
        Err(PeriodRuleError::CannotChangeDatesWhenClosed)
    }
}

/// Whether a period with `status` may be deleted.
pub fn can_delete(status: PeriodStatus) -> Result<(), PeriodRuleError> {
    if status.accepts_edits() {
        Ok(())
    } else {
        Err(PeriodRuleError::CannotDeleteWhenClosed)
    }
}

/// Whether a period with `status` may be closed.
pub fn can_close(status: PeriodStatus) -> Result<(), PeriodRuleError> {
    match status {
        PeriodStatus::Open => Ok(()),
        PeriodStatus::Closed => Err(PeriodRuleError::AlreadyClosed),
    }
}

/// Whether a period with `status` may be reopened (or have reopen impact checked).
pub fn can_reopen(status: PeriodStatus) -> Result<(), PeriodRuleError> {
    match status {
        PeriodStatus::Closed => Ok(()),
        PeriodStatus::Open => Err(PeriodRuleError::NotClosed),
    }
}

/// Default calendar-month period derived from a date (e.g. `"January 2026"`,
/// `2026-01-01`..=`2026-01-31`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CalendarMonth {
    pub name: String,
    pub start_date: NaiveDate,
    pub end_date: NaiveDate,
}

/// Computes the calendar-month period covering `date`.
pub fn calendar_month_for(date: NaiveDate) -> CalendarMonth {
    let year = date.year();
    let month = date.month();
    let start_date = NaiveDate::from_ymd_opt(year, month, 1).expect("day 1 is valid for every month");
    let (next_year, next_month) = if month == 12 { (year + 1, 1) } else { (year, month + 1) };
    let next_start = NaiveDate::from_ymd_opt(next_year, next_month, 1).expect("next month day 1 is valid");
    let end_date = next_start.checked_sub_days(Days::new(1)).expect("end of month exists");
    let name = format!("{} {year}", month_name(month));
    CalendarMonth {
        name,
        start_date,
        end_date,
    }
}

/// Decision produced by [`resolve_period_for_date`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PeriodResolution {
    /// An open period already covers the date; use it as-is.
    UseExisting,
    /// No period covers the date; create this calendar-month open period.
    CreateCalendarMonth(CalendarMonth),
}

/// Pure domain rule for "find or create the period for a date":
/// - an open period covering `date` -> [`PeriodResolution::UseExisting`]
/// - a closed period covering `date` -> `Err(PeriodRuleError::PeriodLocked)`
/// - no period covering `date` -> [`PeriodResolution::CreateCalendarMonth`]
pub fn resolve_period_for_date(
    date: NaiveDate,
    covering_status: Option<PeriodStatus>,
) -> Result<PeriodResolution, PeriodRuleError> {
    match covering_status {
        Some(PeriodStatus::Open) => Ok(PeriodResolution::UseExisting),
        Some(PeriodStatus::Closed) => Err(PeriodRuleError::PeriodLocked { date }),
        None => Ok(PeriodResolution::CreateCalendarMonth(calendar_month_for(date))),
    }
}

fn month_name(month: u32) -> &'static str {
    match month {
        1 => "January",
        2 => "February",
        3 => "March",
        4 => "April",
        5 => "May",
        6 => "June",
        7 => "July",
        8 => "August",
        9 => "September",
        10 => "October",
        11 => "November",
        12 => "December",
        _ => unreachable!("chrono month is always 1..=12"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn d(y: i32, m: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, day).unwrap()
    }

    #[test]
    fn status_round_trip_and_rules() {
        for s in [PeriodStatus::Open, PeriodStatus::Closed] {
            assert_eq!(PeriodStatus::parse(s.as_str()), Some(s));
            let json = serde_json::to_string(&s).unwrap();
            assert_eq!(serde_json::from_str::<PeriodStatus>(&json).unwrap(), s);
        }
        assert_eq!(PeriodStatus::parse("locked"), None);
        assert!(PeriodStatus::Open.accepts_edits());
        assert!(!PeriodStatus::Closed.accepts_edits());

        assert!(can_close(PeriodStatus::Open).is_ok());
        assert_eq!(can_close(PeriodStatus::Closed), Err(PeriodRuleError::AlreadyClosed));

        assert!(can_reopen(PeriodStatus::Closed).is_ok());
        assert_eq!(can_reopen(PeriodStatus::Open), Err(PeriodRuleError::NotClosed));

        assert!(can_update_dates(PeriodStatus::Open).is_ok());
        assert_eq!(
            can_update_dates(PeriodStatus::Closed),
            Err(PeriodRuleError::CannotChangeDatesWhenClosed)
        );

        assert!(can_delete(PeriodStatus::Open).is_ok());
        assert_eq!(
            can_delete(PeriodStatus::Closed),
            Err(PeriodRuleError::CannotDeleteWhenClosed)
        );
    }

    #[test]
    fn name_and_date_validation() {
        assert_eq!(validate_name("  January 2026  "), Ok("January 2026"));
        assert_eq!(validate_name("   "), Err(PeriodRuleError::InvalidName));
        assert_eq!(validate_name(&"a".repeat(201)), Err(PeriodRuleError::InvalidName));
        assert!(validate_name(&"a".repeat(200)).is_ok());

        assert!(validate_dates(d(2026, 1, 1), d(2026, 1, 1)).is_ok());
        assert!(validate_dates(d(2026, 1, 1), d(2026, 1, 31)).is_ok());
        assert_eq!(
            validate_dates(d(2026, 2, 1), d(2026, 1, 31)),
            Err(PeriodRuleError::EndBeforeStart)
        );
    }

    #[test]
    fn calendar_month_examples_including_leap_years() {
        let jan = calendar_month_for(d(2026, 1, 15));
        assert_eq!(jan.name, "January 2026");
        assert_eq!(jan.start_date, d(2026, 1, 1));
        assert_eq!(jan.end_date, d(2026, 1, 31));

        let feb_non_leap = calendar_month_for(d(2026, 2, 10));
        assert_eq!(feb_non_leap.name, "February 2026");
        assert_eq!(feb_non_leap.start_date, d(2026, 2, 1));
        assert_eq!(feb_non_leap.end_date, d(2026, 2, 28));

        let feb_leap = calendar_month_for(d(2024, 2, 29));
        assert_eq!(feb_leap.name, "February 2024");
        assert_eq!(feb_leap.start_date, d(2024, 2, 1));
        assert_eq!(feb_leap.end_date, d(2024, 2, 29));

        let feb_century_non_leap = calendar_month_for(d(2100, 2, 1));
        assert_eq!(feb_century_non_leap.end_date, d(2100, 2, 28));

        let feb_400_leap = calendar_month_for(d(2000, 2, 1));
        assert_eq!(feb_400_leap.end_date, d(2000, 2, 29));

        let dec = calendar_month_for(d(2026, 12, 31));
        assert_eq!(dec.name, "December 2026");
        assert_eq!(dec.start_date, d(2026, 12, 1));
        assert_eq!(dec.end_date, d(2026, 12, 31));
    }

    #[test]
    fn resolve_period_for_date_covers_open_closed_and_missing() {
        let date = d(2026, 3, 15);
        assert_eq!(
            resolve_period_for_date(date, Some(PeriodStatus::Open)),
            Ok(PeriodResolution::UseExisting)
        );
        let locked = resolve_period_for_date(date, Some(PeriodStatus::Closed)).unwrap_err();
        assert_eq!(locked, PeriodRuleError::PeriodLocked { date });
        assert_eq!(locked.code(), "period_locked");

        assert_eq!(
            resolve_period_for_date(date, None),
            Ok(PeriodResolution::CreateCalendarMonth(CalendarMonth {
                name: "March 2026".to_owned(),
                start_date: d(2026, 3, 1),
                end_date: d(2026, 3, 31),
            }))
        );
    }

    fn arb_date() -> impl Strategy<Value = NaiveDate> {
        (1970i32..=2200, 1u32..=12, 1u32..=28).prop_flat_map(|(y, m, day)| {
            let max_day = calendar_month_for(d(y, m, day)).end_date.day();
            (Just(y), Just(m), 1u32..=max_day).prop_map(|(y, m, day)| d(y, m, day))
        })
    }

    proptest! {
        #[test]
        fn calendar_month_covers_date_and_spans_full_month(date in arb_date()) {
            let cal = calendar_month_for(date);
            prop_assert!(cal.start_date <= cal.end_date);
            prop_assert!(range_contains(cal.start_date, cal.end_date, date));
            prop_assert_eq!(cal.start_date.day(), 1);
            prop_assert_eq!(cal.start_date.month(), date.month());
            prop_assert_eq!(cal.end_date.month(), date.month());
            prop_assert_eq!(cal.start_date.year(), date.year());
            prop_assert_eq!(cal.end_date.year(), date.year());
            let day_after = cal.end_date.checked_add_days(Days::new(1)).unwrap();
            prop_assert_eq!(day_after.day(), 1);
            let suffix = format!(" {}", date.year());
            prop_assert!(cal.name.ends_with(&suffix));
        }

        #[test]
        fn overlap_is_symmetric_and_adjacent_ranges_never_overlap(
            a_start in arb_date(),
            a_len in 0u64..=400,
            b_start in arb_date(),
            b_len in 0u64..=400,
        ) {
            let a_end = a_start.checked_add_days(Days::new(a_len)).unwrap();
            let b_end = b_start.checked_add_days(Days::new(b_len)).unwrap();

            prop_assert_eq!(
                ranges_overlap(a_start, a_end, b_start, b_end),
                ranges_overlap(b_start, b_end, a_start, a_end)
            );
            prop_assert!(ranges_overlap(a_start, a_end, a_start, a_end));

            // Immediately adjacent range [a_end + 1, ...] never overlaps [a_start, a_end].
            let next_start = a_end.checked_add_days(Days::new(1)).unwrap();
            let next_end = next_start.checked_add_days(Days::new(b_len)).unwrap();
            prop_assert!(!ranges_overlap(a_start, a_end, next_start, next_end));

            // Touching on boundary day [a_end, ...] always overlaps [a_start, a_end].
            let touch_end = a_end.checked_add_days(Days::new(b_len)).unwrap();
            prop_assert!(ranges_overlap(a_start, a_end, a_end, touch_end));
        }
    }
}
