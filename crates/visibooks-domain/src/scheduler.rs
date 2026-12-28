//! Pure types and constants for the unified background scheduler (issue #273:
//! recurring due-entry auto-posting and nightly autopilot).
//!
//! No I/O, no clock, no database.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

/// Default lease lifetime (10 minutes) preventing two server instances from
/// running the same company job concurrently while recovering cleanly if a
/// holder crashes mid-run.
pub const DEFAULT_LEASE_TTL_SECS: i64 = 600;

/// Maximum error message length stored in `scheduler_job_leases.last_error`.
pub const MAX_SCHEDULER_ERROR_LEN: usize = 1000;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid {kind} '{value}'")]
pub struct ParseSchedulerEnumError {
    pub kind: &'static str,
    pub value: String,
}

/// Which scheduled pass a lease row belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SchedulerJobKind {
    RecurringPostDue,
    NightlyAutopilot,
}

impl SchedulerJobKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            SchedulerJobKind::RecurringPostDue => "recurring_post_due",
            SchedulerJobKind::NightlyAutopilot => "nightly_autopilot",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "recurring_post_due" => Some(SchedulerJobKind::RecurringPostDue),
            "nightly_autopilot" => Some(SchedulerJobKind::NightlyAutopilot),
            _ => None,
        }
    }
}

impl fmt::Display for SchedulerJobKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for SchedulerJobKind {
    type Err = ParseSchedulerEnumError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| ParseSchedulerEnumError {
            kind: "scheduler_job_kind",
            value: s.to_owned(),
        })
    }
}

/// Outcome recorded on `scheduler_job_leases.last_status`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SchedulerRunStatus {
    Succeeded,
    Skipped,
    Failed,
}

impl SchedulerRunStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            SchedulerRunStatus::Succeeded => "succeeded",
            SchedulerRunStatus::Skipped => "skipped",
            SchedulerRunStatus::Failed => "failed",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "succeeded" => Some(SchedulerRunStatus::Succeeded),
            "skipped" => Some(SchedulerRunStatus::Skipped),
            "failed" => Some(SchedulerRunStatus::Failed),
            _ => None,
        }
    }
}

impl fmt::Display for SchedulerRunStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for SchedulerRunStatus {
    type Err = ParseSchedulerEnumError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| ParseSchedulerEnumError {
            kind: "scheduler_run_status",
            value: s.to_owned(),
        })
    }
}

/// Truncates an error string safely on a UTF-8 character boundary so it always
/// fits within `MAX_SCHEDULER_ERROR_LEN` characters (matching Postgres
/// `length(last_error) <= 1000`).
pub fn truncate_scheduler_error(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.chars().count() <= MAX_SCHEDULER_ERROR_LEN {
        return trimmed.to_owned();
    }
    trimmed.chars().take(MAX_SCHEDULER_ERROR_LEN).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn enum_round_trips() {
        for kind in [SchedulerJobKind::RecurringPostDue, SchedulerJobKind::NightlyAutopilot] {
            assert_eq!(SchedulerJobKind::from_str(kind.as_str()).unwrap(), kind);
            assert_eq!(kind.to_string(), kind.as_str());
        }
        assert!(SchedulerJobKind::parse("unknown").is_none());

        for status in [
            SchedulerRunStatus::Succeeded,
            SchedulerRunStatus::Skipped,
            SchedulerRunStatus::Failed,
        ] {
            assert_eq!(SchedulerRunStatus::from_str(status.as_str()).unwrap(), status);
            assert_eq!(status.to_string(), status.as_str());
        }
        assert!(SchedulerRunStatus::parse("unknown").is_none());
    }

    #[test]
    fn truncate_scheduler_error_bounds_multibyte_strings() {
        let short = "  period_not_open  ";
        assert_eq!(truncate_scheduler_error(short), "period_not_open");

        let long_multibyte = "é".repeat(1_500);
        let truncated = truncate_scheduler_error(&long_multibyte);
        assert_eq!(truncated.chars().count(), MAX_SCHEDULER_ERROR_LEN);
    }

    proptest! {
        #[test]
        fn truncated_error_never_exceeds_char_limit(raw in ".*") {
            let out = truncate_scheduler_error(&raw);
            prop_assert!(out.chars().count() <= MAX_SCHEDULER_ERROR_LEN);
        }
    }
}
