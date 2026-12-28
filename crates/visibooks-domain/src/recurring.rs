//! Recurring journal entries, schedule generation, and content-addressed rule
//! versioning.
//!
//! Pure domain rules with no I/O, no clock, and no database.

use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

use chrono::{Datelike, Months, NaiveDate};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::Cents;
use crate::ledger::{self, EntryTotals, JournalEntry, JournalLine, LedgerError, ManualEntryType, Side};

pub const MIN_POSTING_DAY: u8 = 1;
pub const MAX_POSTING_DAY: u8 = 28;
pub const DEFAULT_POSTING_DAY: u8 = 1;

pub const MIN_HORIZON_MONTHS: u16 = 1;
pub const MAX_HORIZON_MONTHS: u16 = 60;
pub const DEFAULT_HORIZON_MONTHS: u16 = 12;

pub const MAX_NAME_LEN: usize = 200;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid {kind} '{value}'")]
pub struct ParseRecurringEnumError {
    pub kind: &'static str,
    pub value: String,
}

/// Recurrence cadence for a recurring journal entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Frequency {
    Monthly,
    Quarterly,
    Annually,
}

impl Frequency {
    pub fn as_str(self) -> &'static str {
        match self {
            Frequency::Monthly => "monthly",
            Frequency::Quarterly => "quarterly",
            Frequency::Annually => "annually",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "monthly" => Frequency::Monthly,
            "quarterly" => Frequency::Quarterly,
            "annually" => Frequency::Annually,
            _ => return None,
        })
    }

    /// Number of calendar months between consecutive scheduled postings.
    pub fn months(self) -> u32 {
        match self {
            Frequency::Monthly => 1,
            Frequency::Quarterly => 3,
            Frequency::Annually => 12,
        }
    }
}

impl fmt::Display for Frequency {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Frequency {
    type Err = ParseRecurringEnumError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| ParseRecurringEnumError {
            kind: "frequency",
            value: s.to_owned(),
        })
    }
}

/// Lifecycle status of a recurring journal entry definition.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecurringStatus {
    #[default]
    Active,
    Paused,
    Terminated,
}

impl RecurringStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            RecurringStatus::Active => "active",
            RecurringStatus::Paused => "paused",
            RecurringStatus::Terminated => "terminated",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "active" => RecurringStatus::Active,
            "paused" => RecurringStatus::Paused,
            "terminated" => RecurringStatus::Terminated,
            _ => return None,
        })
    }
}

impl fmt::Display for RecurringStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for RecurringStatus {
    type Err = ParseRecurringEnumError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| ParseRecurringEnumError {
            kind: "recurring_status",
            value: s.to_owned(),
        })
    }
}

/// Origin of a recurring journal entry (`fixed_asset` is accepted for future
/// fixed-asset depreciation schedules in phase 5).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecurringSource {
    #[default]
    Manual,
    FixedAsset,
}

impl RecurringSource {
    pub fn as_str(self) -> &'static str {
        match self {
            RecurringSource::Manual => "manual",
            RecurringSource::FixedAsset => "fixed_asset",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "manual" => RecurringSource::Manual,
            "fixed_asset" => RecurringSource::FixedAsset,
            _ => return None,
        })
    }
}

impl fmt::Display for RecurringSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for RecurringSource {
    type Err = ParseRecurringEnumError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| ParseRecurringEnumError {
            kind: "recurring_source",
            value: s.to_owned(),
        })
    }
}

/// Status of an individual scheduled occurrence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScheduledStatus {
    #[default]
    Pending,
    Posted,
    Skipped,
}

impl ScheduledStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            ScheduledStatus::Pending => "pending",
            ScheduledStatus::Posted => "posted",
            ScheduledStatus::Skipped => "skipped",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "pending" => ScheduledStatus::Pending,
            "posted" => ScheduledStatus::Posted,
            "skipped" => ScheduledStatus::Skipped,
            _ => return None,
        })
    }
}

impl fmt::Display for ScheduledStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ScheduledStatus {
    type Err = ParseRecurringEnumError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| ParseRecurringEnumError {
            kind: "scheduled_status",
            value: s.to_owned(),
        })
    }
}

/// One template line of a recurring journal entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecurringLine {
    pub account_id: Uuid,
    pub side: Side,
    pub amount: Cents,
    pub memo: Option<String>,
    pub contact_id: Option<Uuid>,
    pub position: i32,
}

/// Complete recurring journal entry definition (used for validation and
/// canonical version snapshotting).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecurringDefinition {
    pub name: String,
    pub memo: Option<String>,
    pub frequency: Frequency,
    pub posting_day: u8,
    pub start_date: NaiveDate,
    pub end_date: Option<NaiveDate>,
    pub entry_type: ManualEntryType,
    pub schedule_horizon_months: u16,
    pub source: RecurringSource,
    pub auto_post: bool,
    pub lines: Vec<RecurringLine>,
}

/// Pure date-generation inputs for [`generate_schedule_dates`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScheduleSpec {
    pub frequency: Frequency,
    pub posting_day: u8,
    pub start_date: NaiveDate,
    pub end_date: Option<NaiveDate>,
    pub schedule_horizon_months: u16,
}

impl RecurringDefinition {
    pub fn schedule_spec(&self) -> ScheduleSpec {
        ScheduleSpec {
            frequency: self.frequency,
            posting_day: self.posting_day,
            start_date: self.start_date,
            end_date: self.end_date,
            schedule_horizon_months: self.schedule_horizon_months,
        }
    }
}

/// Canonical JSON snapshot and its SHA-256 hex digest for an immutable rule
/// version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuleVersionSnapshot {
    pub snapshot: Value,
    pub definition_sha256: String,
}

/// Domain rule violations for recurring journal entries and scheduled entries.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RecurringError {
    #[error("recurring entry name cannot be blank")]
    BlankName,

    #[error("recurring entry name must be at most {MAX_NAME_LEN} characters")]
    NameTooLong,

    #[error("posting_day must be between {MIN_POSTING_DAY} and {MAX_POSTING_DAY} (got {day})")]
    InvalidPostingDay { day: i32 },

    #[error("schedule_horizon_months must be between {MIN_HORIZON_MONTHS} and {MAX_HORIZON_MONTHS} (got {months})")]
    InvalidHorizonMonths { months: i32 },

    #[error("end_date ({end_date}) must be after start_date ({start_date})")]
    EndDateNotAfterStart { start_date: NaiveDate, end_date: NaiveDate },

    #[error("date calculation overflowed calendar range")]
    DateOverflow,

    #[error(transparent)]
    Ledger(#[from] LedgerError),

    #[error("terminated recurring entries cannot be modified")]
    AlreadyTerminated,

    #[error("recurring entry must be active (current status: {})", .status.as_str())]
    NotActive { status: RecurringStatus },

    #[error("only paused recurring entries can be resumed (current status: {})", .status.as_str())]
    NotPaused { status: RecurringStatus },

    #[error("scheduled entry must be pending (current status: {})", .status.as_str())]
    ScheduledNotPending { status: ScheduledStatus },
}

impl RecurringError {
    /// Stable machine-readable refusal code.
    pub fn code(&self) -> &'static str {
        match self {
            RecurringError::BlankName => "blank_name",
            RecurringError::NameTooLong => "name_too_long",
            RecurringError::InvalidPostingDay { .. } => "invalid_posting_day",
            RecurringError::InvalidHorizonMonths { .. } => "invalid_schedule_horizon",
            RecurringError::EndDateNotAfterStart { .. } => "end_date_before_start",
            RecurringError::DateOverflow => "date_overflow",
            RecurringError::Ledger(e) => e.code(),
            RecurringError::AlreadyTerminated => "recurring_entry_terminated",
            RecurringError::NotActive { .. } => "recurring_entry_not_active",
            RecurringError::NotPaused { .. } => "recurring_entry_not_paused",
            RecurringError::ScheduledNotPending { .. } => "scheduled_entry_not_pending",
        }
    }
}

/// Validates schedule bounds (`posting_day`, `schedule_horizon_months`,
/// `end_date > start_date`).
pub fn validate_schedule_spec(spec: ScheduleSpec) -> Result<(), RecurringError> {
    if !(MIN_POSTING_DAY..=MAX_POSTING_DAY).contains(&spec.posting_day) {
        return Err(RecurringError::InvalidPostingDay {
            day: i32::from(spec.posting_day),
        });
    }
    if !(MIN_HORIZON_MONTHS..=MAX_HORIZON_MONTHS).contains(&spec.schedule_horizon_months) {
        return Err(RecurringError::InvalidHorizonMonths {
            months: i32::from(spec.schedule_horizon_months),
        });
    }
    if let Some(end_date) = spec.end_date
        && end_date <= spec.start_date
    {
        return Err(RecurringError::EndDateNotAfterStart {
            start_date: spec.start_date,
            end_date,
        });
    }
    Ok(())
}

/// Validates a complete recurring entry definition (name, schedule bounds, and
/// double-entry line balance invariants).
pub fn validate_definition(def: &RecurringDefinition) -> Result<EntryTotals, RecurringError> {
    let trimmed = def.name.trim();
    if trimmed.is_empty() {
        return Err(RecurringError::BlankName);
    }
    if trimmed.chars().count() > MAX_NAME_LEN {
        return Err(RecurringError::NameTooLong);
    }

    validate_schedule_spec(def.schedule_spec())?;

    let journal_lines: Vec<JournalLine> = def
        .lines
        .iter()
        .map(|l| JournalLine {
            account_id: l.account_id,
            side: l.side,
            amount: l.amount,
            memo: l.memo.clone(),
        })
        .collect();
    let entry = JournalEntry::new(def.start_date, def.memo.clone(), journal_lines);
    Ok(ledger::validate_entry(&entry)?)
}

pub fn validate_can_edit(status: RecurringStatus) -> Result<(), RecurringError> {
    if status == RecurringStatus::Terminated {
        return Err(RecurringError::AlreadyTerminated);
    }
    Ok(())
}

pub fn validate_can_generate_schedule(status: RecurringStatus) -> Result<(), RecurringError> {
    if status == RecurringStatus::Terminated {
        return Err(RecurringError::AlreadyTerminated);
    }
    Ok(())
}

pub fn validate_can_pause(status: RecurringStatus) -> Result<(), RecurringError> {
    if status != RecurringStatus::Active {
        return Err(RecurringError::NotActive { status });
    }
    Ok(())
}

pub fn validate_can_resume(status: RecurringStatus) -> Result<(), RecurringError> {
    if status != RecurringStatus::Paused {
        return Err(RecurringError::NotPaused { status });
    }
    Ok(())
}

pub fn validate_can_terminate(status: RecurringStatus) -> Result<(), RecurringError> {
    if status == RecurringStatus::Terminated {
        return Err(RecurringError::AlreadyTerminated);
    }
    Ok(())
}

pub fn validate_can_post_scheduled(
    recurring_status: RecurringStatus,
    scheduled_status: ScheduledStatus,
) -> Result<(), RecurringError> {
    if scheduled_status != ScheduledStatus::Pending {
        return Err(RecurringError::ScheduledNotPending {
            status: scheduled_status,
        });
    }
    if recurring_status != RecurringStatus::Active {
        return Err(RecurringError::NotActive {
            status: recurring_status,
        });
    }
    Ok(())
}

pub fn validate_can_skip(scheduled_status: ScheduledStatus) -> Result<(), RecurringError> {
    if scheduled_status != ScheduledStatus::Pending {
        return Err(RecurringError::ScheduledNotPending {
            status: scheduled_status,
        });
    }
    Ok(())
}

/// Generates all scheduled posting dates for `spec` as of `today`.
///
/// Rules:
/// - Starts at `start_date`'s year and month on `posting_day` (`1..=28`).
/// - If that candidate date is strictly before `start_date`, advances by one
///   period (`frequency.months()` calendar months).
/// - Steps forward by `frequency.months()` calendar months while strictly
///   before `today + schedule_horizon_months` AND on or before `end_date` (when
///   set). An `end_date` falling exactly on a posting date is included.
pub fn generate_schedule_dates(spec: ScheduleSpec, today: NaiveDate) -> Result<Vec<NaiveDate>, RecurringError> {
    validate_schedule_spec(spec)?;

    let horizon_date = today
        .checked_add_months(Months::new(u32::from(spec.schedule_horizon_months)))
        .ok_or(RecurringError::DateOverflow)?;

    let step = Months::new(spec.frequency.months());
    let mut current = NaiveDate::from_ymd_opt(
        spec.start_date.year(),
        spec.start_date.month(),
        u32::from(spec.posting_day),
    )
    .ok_or(RecurringError::DateOverflow)?;

    if current < spec.start_date {
        current = current.checked_add_months(step).ok_or(RecurringError::DateOverflow)?;
    }

    let mut dates = Vec::new();
    while current < horizon_date && spec.end_date.is_none_or(|ed| current <= ed) {
        dates.push(current);
        current = current.checked_add_months(step).ok_or(RecurringError::DateOverflow)?;
    }

    Ok(dates)
}

/// Returns the journal entry memo to use when posting a scheduled entry:
/// the recurring entry's own memo when non-empty, otherwise `"Recurring: <name>"`.
pub fn posting_memo(name: &str, memo: Option<&str>) -> String {
    match memo.map(str::trim).filter(|s| !s.is_empty()) {
        Some(m) => m.to_owned(),
        None => format!("Recurring: {}", name.trim()),
    }
}

/// Derives the entry-level `contact_id` for a posted recurring journal entry
/// from its template lines: returns `Some(id)` when every line carrying a
/// `contact_id` references the same single contact, and `None` when no line
/// has a contact or multiple distinct contacts are present (individual lines
/// always keep their own `contact_id` on `journal_lines`).
pub fn derive_entry_contact_id(lines: &[RecurringLine]) -> Option<Uuid> {
    let mut found: Option<Uuid> = None;
    for line in lines {
        if let Some(cid) = line.contact_id {
            match found {
                None => found = Some(cid),
                Some(prev) if prev == cid => {}
                Some(_) => return None,
            }
        }
    }
    found
}

/// Recursively sorts every JSON object's keys lexicographically for
/// deterministic content-addressed hashing.
pub fn canonicalize_json(value: Value) -> Value {
    match value {
        Value::Object(map) => {
            let sorted: BTreeMap<String, Value> = map.into_iter().map(|(k, v)| (k, canonicalize_json(v))).collect();
            let mut out = Map::with_capacity(sorted.len());
            for (k, v) in sorted {
                out.insert(k, v);
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.into_iter().map(canonicalize_json).collect()),
        other => other,
    }
}

/// Builds the canonical definition snapshot (including lines ordered by
/// `position`, then deterministic tie-breakers) and its SHA-256 hex digest.
pub fn build_rule_snapshot(def: &RecurringDefinition, status: RecurringStatus) -> RuleVersionSnapshot {
    let mut ordered_lines: Vec<&RecurringLine> = def.lines.iter().collect();
    ordered_lines.sort_by(|a, b| {
        a.position
            .cmp(&b.position)
            .then_with(|| a.account_id.cmp(&b.account_id))
            .then_with(|| a.side.cmp(&b.side))
            .then_with(|| a.amount.cmp(&b.amount))
            .then_with(|| a.contact_id.cmp(&b.contact_id))
            .then_with(|| a.memo.cmp(&b.memo))
    });

    let lines_json: Vec<Value> = ordered_lines
        .into_iter()
        .map(|line| {
            json!({
                "account_id": line.account_id,
                "amount": line.amount.0,
                "contact_id": line.contact_id,
                "memo": line.memo,
                "position": line.position,
                "side": line.side.as_str(),
            })
        })
        .collect();

    let raw = json!({
        "auto_post": def.auto_post,
        "end_date": def.end_date.map(|d| d.format("%Y-%m-%d").to_string()),
        "entry_type": ledger::EntryType::from(def.entry_type).as_str(),
        "frequency": def.frequency.as_str(),
        "lines": lines_json,
        "memo": def.memo,
        "name": def.name.trim(),
        "posting_day": def.posting_day,
        "schedule_horizon_months": def.schedule_horizon_months,
        "source": def.source.as_str(),
        "start_date": def.start_date.format("%Y-%m-%d").to_string(),
        "status": status.as_str(),
    });

    let snapshot = canonicalize_json(raw);
    let canonical_bytes = serde_json::to_vec(&snapshot).expect("canonical snapshot serializes to JSON");
    let definition_sha256 = hex::encode(Sha256::digest(&canonical_bytes));

    RuleVersionSnapshot {
        snapshot,
        definition_sha256,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn d(y: i32, m: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, day).unwrap()
    }

    fn sample_def() -> RecurringDefinition {
        let a1 = Uuid::from_u128(1);
        let a2 = Uuid::from_u128(2);
        RecurringDefinition {
            name: "Monthly Depreciation".into(),
            memo: Some("Depreciation for office equipment".into()),
            frequency: Frequency::Monthly,
            posting_day: 1,
            start_date: d(2026, 1, 1),
            end_date: None,
            entry_type: ManualEntryType::Standard,
            schedule_horizon_months: 12,
            source: RecurringSource::Manual,
            auto_post: false,
            lines: vec![
                RecurringLine {
                    account_id: a1,
                    side: Side::Debit,
                    amount: Cents(50_000),
                    memo: None,
                    contact_id: None,
                    position: 1,
                },
                RecurringLine {
                    account_id: a2,
                    side: Side::Credit,
                    amount: Cents(50_000),
                    memo: None,
                    contact_id: None,
                    position: 2,
                },
            ],
        }
    }

    // --- Ported from spec/services/books/recurring_entries/generate_schedule_spec.rb ---

    #[test]
    fn monthly_12_month_horizon_generates_12_entries() {
        let dates = generate_schedule_dates(
            ScheduleSpec {
                frequency: Frequency::Monthly,
                posting_day: 1,
                start_date: d(2026, 1, 1),
                end_date: None,
                schedule_horizon_months: 12,
            },
            d(2026, 1, 1),
        )
        .unwrap();

        assert_eq!(dates.len(), 12);
        assert_eq!(dates.first(), Some(&d(2026, 1, 1)));
        assert_eq!(dates.last(), Some(&d(2026, 12, 1)));
    }

    #[test]
    fn quarterly_12_month_horizon_generates_4_entries() {
        let dates = generate_schedule_dates(
            ScheduleSpec {
                frequency: Frequency::Quarterly,
                posting_day: 1,
                start_date: d(2026, 1, 1),
                end_date: None,
                schedule_horizon_months: 12,
            },
            d(2026, 1, 1),
        )
        .unwrap();

        assert_eq!(dates, vec![d(2026, 1, 1), d(2026, 4, 1), d(2026, 7, 1), d(2026, 10, 1)]);
    }

    #[test]
    fn annual_12_month_horizon_generates_1_entry() {
        let dates = generate_schedule_dates(
            ScheduleSpec {
                frequency: Frequency::Annually,
                posting_day: 1,
                start_date: d(2026, 1, 1),
                end_date: None,
                schedule_horizon_months: 12,
            },
            d(2026, 1, 1),
        )
        .unwrap();

        assert_eq!(dates, vec![d(2026, 1, 1)]);
    }

    #[test]
    fn respects_end_date_and_stops_generating() {
        let dates = generate_schedule_dates(
            ScheduleSpec {
                frequency: Frequency::Monthly,
                posting_day: 1,
                start_date: d(2026, 1, 1),
                end_date: Some(d(2026, 6, 30)),
                schedule_horizon_months: 12,
            },
            d(2026, 1, 1),
        )
        .unwrap();

        assert_eq!(dates.len(), 6);
        assert_eq!(dates.last(), Some(&d(2026, 6, 1)));
    }

    #[test]
    fn end_date_falling_exactly_on_posting_date_is_included() {
        // Fixes Rails "Don't carry over" bug where strict `<` excluded end_date.
        let dates = generate_schedule_dates(
            ScheduleSpec {
                frequency: Frequency::Monthly,
                posting_day: 1,
                start_date: d(2026, 1, 1),
                end_date: Some(d(2026, 6, 1)),
                schedule_horizon_months: 12,
            },
            d(2026, 1, 1),
        )
        .unwrap();

        assert_eq!(
            dates,
            vec![
                d(2026, 1, 1),
                d(2026, 2, 1),
                d(2026, 3, 1),
                d(2026, 4, 1),
                d(2026, 5, 1),
                d(2026, 6, 1),
            ]
        );
    }

    #[test]
    fn uses_posting_day_for_scheduled_dates() {
        let dates = generate_schedule_dates(
            ScheduleSpec {
                frequency: Frequency::Monthly,
                posting_day: 15,
                start_date: d(2026, 1, 1),
                end_date: None,
                schedule_horizon_months: 3,
            },
            d(2026, 1, 1),
        )
        .unwrap();

        assert_eq!(dates, vec![d(2026, 1, 15), d(2026, 2, 15), d(2026, 3, 15)]);
    }

    #[test]
    fn advances_one_period_when_posting_day_precedes_start_date() {
        let monthly = generate_schedule_dates(
            ScheduleSpec {
                frequency: Frequency::Monthly,
                posting_day: 10,
                start_date: d(2026, 1, 20),
                end_date: None,
                schedule_horizon_months: 3,
            },
            d(2026, 1, 1),
        )
        .unwrap();
        assert_eq!(monthly, vec![d(2026, 2, 10), d(2026, 3, 10)]);

        let quarterly = generate_schedule_dates(
            ScheduleSpec {
                frequency: Frequency::Quarterly,
                posting_day: 10,
                start_date: d(2026, 1, 20),
                end_date: None,
                schedule_horizon_months: 12,
            },
            d(2026, 1, 1),
        )
        .unwrap();
        assert_eq!(quarterly, vec![d(2026, 4, 10), d(2026, 7, 10), d(2026, 10, 10)]);
    }

    #[test]
    fn validates_definition_bounds_and_balance() {
        let base = sample_def();
        assert_eq!(
            validate_definition(&base).unwrap(),
            EntryTotals {
                debits: Cents(50_000),
                credits: Cents(50_000),
            }
        );

        let mut blank = base.clone();
        blank.name = "   ".into();
        assert_eq!(validate_definition(&blank).unwrap_err().code(), "blank_name");

        let mut bad_day = base.clone();
        bad_day.posting_day = 29;
        assert_eq!(validate_definition(&bad_day).unwrap_err().code(), "invalid_posting_day");

        let mut bad_horizon = base.clone();
        bad_horizon.schedule_horizon_months = 61;
        assert_eq!(
            validate_definition(&bad_horizon).unwrap_err().code(),
            "invalid_schedule_horizon"
        );

        let mut bad_end = base.clone();
        bad_end.end_date = Some(bad_end.start_date);
        assert_eq!(
            validate_definition(&bad_end).unwrap_err().code(),
            "end_date_before_start"
        );

        let mut unbalanced = base.clone();
        unbalanced.lines[0].amount = Cents(40_000);
        assert_eq!(validate_definition(&unbalanced).unwrap_err().code(), "unbalanced");

        let mut single_line = base;
        single_line.lines.truncate(1);
        assert_eq!(validate_definition(&single_line).unwrap_err().code(), "single_line");
    }

    #[test]
    fn posting_memo_and_entry_contact_derivation() {
        assert_eq!(posting_memo("Rent", Some("  Jan rent  ")), "Jan rent");
        assert_eq!(posting_memo("Rent", Some("   ")), "Recurring: Rent");
        assert_eq!(posting_memo("Rent", None), "Recurring: Rent");

        let c1 = Uuid::from_u128(10);
        let c2 = Uuid::from_u128(20);
        let mut lines = sample_def().lines;
        assert_eq!(derive_entry_contact_id(&lines), None);

        lines[0].contact_id = Some(c1);
        assert_eq!(derive_entry_contact_id(&lines), Some(c1));

        lines[1].contact_id = Some(c1);
        assert_eq!(derive_entry_contact_id(&lines), Some(c1));

        lines[1].contact_id = Some(c2);
        assert_eq!(derive_entry_contact_id(&lines), None);
    }

    #[test]
    fn rule_snapshot_is_deterministic_and_sensitive_to_changes() {
        let mut def = sample_def();
        let snap1 = build_rule_snapshot(&def, RecurringStatus::Active);
        assert_eq!(snap1.definition_sha256.len(), 64);
        assert!(
            snap1
                .definition_sha256
                .chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
        );

        // Same definition produces the exact same SHA-256 regardless of input Vec order.
        let mut reordered = def.clone();
        reordered.lines.reverse();
        let snap_reordered = build_rule_snapshot(&reordered, RecurringStatus::Active);
        assert_eq!(snap1.definition_sha256, snap_reordered.definition_sha256);

        // Changing status, auto_post, or line contact_id changes the digest.
        let snap_paused = build_rule_snapshot(&def, RecurringStatus::Paused);
        assert_ne!(snap1.definition_sha256, snap_paused.definition_sha256);

        let mut auto_post_on = def.clone();
        auto_post_on.auto_post = true;
        let snap_auto_post = build_rule_snapshot(&auto_post_on, RecurringStatus::Active);
        assert_ne!(snap1.definition_sha256, snap_auto_post.definition_sha256);

        def.lines[0].contact_id = Some(Uuid::from_u128(99));
        let snap_contact = build_rule_snapshot(&def, RecurringStatus::Active);
        assert_ne!(snap1.definition_sha256, snap_contact.definition_sha256);
    }

    #[test]
    fn enum_round_trips() {
        for f in [Frequency::Monthly, Frequency::Quarterly, Frequency::Annually] {
            assert_eq!(Frequency::from_str(f.as_str()).unwrap(), f);
        }
        for s in [
            RecurringStatus::Active,
            RecurringStatus::Paused,
            RecurringStatus::Terminated,
        ] {
            assert_eq!(RecurringStatus::from_str(s.as_str()).unwrap(), s);
        }
        for src in [RecurringSource::Manual, RecurringSource::FixedAsset] {
            assert_eq!(RecurringSource::from_str(src.as_str()).unwrap(), src);
        }
        for st in [
            ScheduledStatus::Pending,
            ScheduledStatus::Posted,
            ScheduledStatus::Skipped,
        ] {
            assert_eq!(ScheduledStatus::from_str(st.as_str()).unwrap(), st);
        }
    }

    fn arb_frequency() -> impl Strategy<Value = Frequency> {
        prop_oneof![
            Just(Frequency::Monthly),
            Just(Frequency::Quarterly),
            Just(Frequency::Annually),
        ]
    }

    fn arb_date() -> impl Strategy<Value = NaiveDate> {
        (2020i32..=2035i32, 1u32..=12u32, 1u32..=28u32)
            .prop_map(|(y, m, day)| NaiveDate::from_ymd_opt(y, m, day).unwrap())
    }

    proptest! {
        #[test]
        fn schedule_dates_obey_all_invariants(
            freq in arb_frequency(),
            posting_day in 1u8..=28u8,
            start_date in arb_date(),
            end_offset_days in prop::option::of(1i64..=1500i64),
            horizon in 1u16..=60u16,
            today in arb_date(),
        ) {
            let end_date = end_offset_days.map(|days| start_date + chrono::Duration::days(days));
            let spec = ScheduleSpec {
                frequency: freq,
                posting_day,
                start_date,
                end_date,
                schedule_horizon_months: horizon,
            };
            let dates = generate_schedule_dates(spec, today).unwrap();
            let horizon_date = today.checked_add_months(Months::new(u32::from(horizon))).unwrap();

            for &dt in &dates {
                prop_assert!(dt >= start_date, "date {dt} < start_date {start_date}");
                prop_assert_eq!(dt.day(), u32::from(posting_day));
                prop_assert!(dt < horizon_date, "date {dt} >= horizon_date {horizon_date}");
                if let Some(ed) = end_date {
                    prop_assert!(dt <= ed, "date {dt} > end_date {ed}");
                }
            }

            // Strictly increasing and separated by exact frequency months.
            for win in dates.windows(2) {
                let expected_next = win[0].checked_add_months(Months::new(freq.months())).unwrap();
                prop_assert_eq!(win[1], expected_next);
            }

            // Deterministic on repeated calls.
            prop_assert_eq!(&dates, &generate_schedule_dates(spec, today).unwrap());

            // Monotonic in horizon: extending horizon never drops previously generated dates.
            if horizon < MAX_HORIZON_MONTHS {
                let longer = generate_schedule_dates(
                    ScheduleSpec {
                        schedule_horizon_months: horizon + 1,
                        ..spec
                    },
                    today,
                )
                .unwrap();
                prop_assert!(longer.starts_with(&dates));
            }
        }

        #[test]
        fn end_date_equal_to_any_generated_date_always_includes_it(
            freq in arb_frequency(),
            posting_day in 1u8..=28u8,
            start_date in arb_date(),
            horizon in 1u16..=36u16,
            today in arb_date(),
        ) {
            let open_spec = ScheduleSpec {
                frequency: freq,
                posting_day,
                start_date,
                end_date: None,
                schedule_horizon_months: horizon,
            };
            let all_dates = generate_schedule_dates(open_spec, today).unwrap();
            if let Some(&last) = all_dates.last()
                && last > start_date
            {
                let bounded = generate_schedule_dates(
                    ScheduleSpec {
                        end_date: Some(last),
                        ..open_spec
                    },
                    today,
                )
                .unwrap();
                prop_assert_eq!(bounded.last(), Some(&last));
                prop_assert_eq!(bounded, all_dates);
            }
        }

        #[test]
        fn snapshot_sha_is_always_valid_hex_and_deterministic(
            amount in 1i64..=10_000_000i64,
            posting_day in 1u8..=28u8,
            horizon in 1u16..=60u16,
            freq in arb_frequency(),
        ) {
            let mut def = sample_def();
            def.frequency = freq;
            def.posting_day = posting_day;
            def.schedule_horizon_months = horizon;
            def.lines[0].amount = Cents(amount);
            def.lines[1].amount = Cents(amount);

            let s1 = build_rule_snapshot(&def, RecurringStatus::Active);
            let s2 = build_rule_snapshot(&def, RecurringStatus::Active);
            prop_assert_eq!(&s1.definition_sha256, &s2.definition_sha256);
            prop_assert_eq!(s1.definition_sha256.len(), 64);
            prop_assert!(s1.definition_sha256.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f')));
        }
    }
}
