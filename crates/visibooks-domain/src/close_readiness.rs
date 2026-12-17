//! Pure close-readiness rules: finding severity, readiness scoring, invariant
//! mapping, quick fixes, and report assembly. No I/O and no clock.

use std::borrow::Cow;

use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::invariants::{InvariantReport, Severity as InvariantSeverity};
use crate::period::PeriodStatus;

/// Report schema version for `report.close_readiness`.
pub const CLOSE_READINESS_SCHEMA_VERSION: u32 = 1;

/// Stable refusal/finding codes used by close readiness and `period.close`.
pub const CODE_LEDGER_INVARIANT_FAILED: &str = "ledger_invariant_failed";
pub const CODE_LEDGER_INVARIANT_WARNING: &str = "ledger_invariant_warning";
pub const CODE_INVARIANT_ERRORED: &str = "invariant_errored";
pub const CODE_INVALIDATED_RECONCILIATIONS: &str = "invalidated_reconciliations";
pub const CODE_UNRECONCILED_ACCOUNTS: &str = "unreconciled_accounts";
pub const CODE_PENDING_TRANSACTIONS: &str = "pending_transactions";
pub const CODE_DRAFT_ENTRIES: &str = "draft_entries";
pub const CODE_OVERDUE_SCHEDULED_ENTRIES: &str = "overdue_scheduled_entries";

/// Severity of a close-readiness finding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FindingSeverity {
    /// Prevents `period.close` from succeeding.
    Blocking,
    /// Reduces readiness score and advises follow-up, but does not block close.
    Warning,
}

impl FindingSeverity {
    pub fn as_str(self) -> &'static str {
        match self {
            FindingSeverity::Blocking => "blocking",
            FindingSeverity::Warning => "warning",
        }
    }
}

/// One blocker or warning emitted by a close check.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloseFinding {
    /// Stable machine-readable code (e.g. `"ledger_invariant_failed"`,
    /// `"draft_entries"`, `"overdue_scheduled_entries"`).
    /// Used as the refusal code when `period.close` refuses on a blocker.
    pub code: Cow<'static, str>,
    /// Specific category identifying the check (e.g.
    /// `"invariant_trial_balance_ties"`, `"invariant_errored"`,
    /// `"draft_entries"`, `"overdue_scheduled_entries"`).
    pub category: String,
    pub severity: FindingSeverity,
    pub title: String,
    pub count: usize,
    pub evidence: Value,
    pub fix_hint: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolve_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fix_action: Option<String>,
}

impl CloseFinding {
    /// Returns a static error code suitable for `CommandError::refused`.
    pub fn static_code(&self) -> &'static str {
        match &self.code {
            Cow::Borrowed(s) => s,
            Cow::Owned(s) => match s.as_str() {
                CODE_LEDGER_INVARIANT_FAILED => CODE_LEDGER_INVARIANT_FAILED,
                CODE_LEDGER_INVARIANT_WARNING => CODE_LEDGER_INVARIANT_WARNING,
                CODE_INVARIANT_ERRORED => CODE_INVARIANT_ERRORED,
                CODE_INVALIDATED_RECONCILIATIONS => CODE_INVALIDATED_RECONCILIATIONS,
                CODE_UNRECONCILED_ACCOUNTS => CODE_UNRECONCILED_ACCOUNTS,
                CODE_PENDING_TRANSACTIONS => CODE_PENDING_TRANSACTIONS,
                CODE_DRAFT_ENTRIES => CODE_DRAFT_ENTRIES,
                CODE_OVERDUE_SCHEDULED_ENTRIES => CODE_OVERDUE_SCHEDULED_ENTRIES,
                _ => "close_blocked",
            },
        }
    }
}

/// Period summary included in [`CloseReadinessReport`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloseReadinessPeriod {
    pub id: Uuid,
    pub name: String,
    pub start_date: NaiveDate,
    pub end_date: NaiveDate,
    pub status: PeriodStatus,
}

/// Aggregate counts for [`CloseReadinessReport`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloseReadinessSummary {
    pub blocker_count: usize,
    pub warning_count: usize,
    pub total_count: usize,
    pub invariant_failures: usize,
    pub invariant_warnings: usize,
    pub invariant_errored: usize,
    pub invariants_passed: Vec<String>,
}

/// Suggested action to resolve a close-readiness finding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuickFix {
    pub label: String,
    pub description: String,
    pub action: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolve_path: Option<String>,
    pub count: usize,
    pub safe: bool,
}

/// Metadata attached to [`CloseReadinessReport`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloseReadinessMeta {
    pub generated_at: DateTime<Utc>,
    pub schema_version: u32,
    pub params: Value,
}

/// Complete output of `report.close_readiness` and the decision basis for `period.close`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloseReadinessReport {
    pub period: CloseReadinessPeriod,
    /// `true` when the target period is already closed.
    pub already_closed: bool,
    /// Whether `period.close` is permitted right now: requires an open period,
    /// `books_ok == true`, and zero blockers.
    pub ready: bool,
    /// Invariant health only (`critical_count == 0 && errored.is_empty()`),
    /// reported separately from period chores so callers can distinguish
    /// "books are wrong / unverified" from "work is left".
    pub books_ok: bool,
    pub readiness_score: u8,
    pub blockers: Vec<CloseFinding>,
    pub warnings: Vec<CloseFinding>,
    pub summary: CloseReadinessSummary,
    pub quick_fixes: Vec<QuickFix>,
    pub meta: CloseReadinessMeta,
}

/// Computes the 0..=100 close-readiness score from invariant health and
/// finding counts.
///
/// Rules:
/// - `0` when `!books_ok` (any critical invariant failure or errored invariant
///   check): books that cannot be trusted cannot be "mostly ready".
/// - `100` when `books_ok` and there are no blockers or warnings.
/// - `0` when `blocker_count >= 4`.
/// - Otherwise `max(0, 100 - 25 * blocker_count - 5 * warning_count)`.
pub fn compute_readiness_score(books_ok: bool, blocker_count: usize, warning_count: usize) -> u8 {
    if !books_ok || blocker_count >= 4 {
        return 0;
    }
    if blocker_count == 0 && warning_count == 0 {
        return 100;
    }
    let penalty = blocker_count
        .saturating_mul(25)
        .saturating_add(warning_count.saturating_mul(5));
    100usize.saturating_sub(penalty) as u8
}

/// Maps an [`InvariantReport`] into close-readiness findings:
/// - `Critical` failures -> blocking findings (`code = "ledger_invariant_failed"`).
/// - `Warning` failures -> warning findings (`code = "ledger_invariant_warning"`).
/// - Errored checks -> warning findings (`code = "invariant_errored"`,
///   `category = "invariant_errored"`).
///
/// Invariant findings intentionally carry no `resolve_path` so no dead
/// navigation quick fix is offered; `fix_hint` carries the instruction.
pub fn findings_from_invariants(report: &InvariantReport) -> Vec<CloseFinding> {
    let mut out = Vec::with_capacity(report.failures.len() + report.errored.len());

    for f in &report.failures {
        let (code, severity) = match f.severity {
            InvariantSeverity::Critical => (CODE_LEDGER_INVARIANT_FAILED, FindingSeverity::Blocking),
            InvariantSeverity::Warning => (CODE_LEDGER_INVARIANT_WARNING, FindingSeverity::Warning),
        };
        out.push(CloseFinding {
            code: Cow::Borrowed(code),
            category: format!("invariant_{}", f.check),
            severity,
            title: f.summary.clone(),
            count: 1,
            evidence: f.evidence.clone(),
            fix_hint: f.fix_hint.clone(),
            resolve_path: None,
            fix_action: None,
        });
    }

    // A check that could not run is not a check that passed.
    for e in &report.errored {
        out.push(CloseFinding {
            code: Cow::Borrowed(CODE_INVARIANT_ERRORED),
            category: CODE_INVARIANT_ERRORED.to_owned(),
            severity: FindingSeverity::Warning,
            title: format!("The {} check could not run", e.check.replace('_', " ")),
            count: 1,
            evidence: json!({
                "check": e.check,
                "error": e.error,
            }),
            fix_hint: "This invariant is unverified. Treat the books as unchecked on that point until it runs clean."
                .to_owned(),
            resolve_path: None,
            fix_action: None,
        });
    }

    out
}

/// Builds suggested quick fixes from blockers and warnings.
///
/// Command-backed fixes (such as `recurring.post_due`) are emitted first,
/// followed by navigation fixes for blockers that declare a `resolve_path`.
/// Invariant failures intentionally omit `resolve_path` and never produce a
/// navigation quick fix.
pub fn build_quick_fixes(blockers: &[CloseFinding], warnings: &[CloseFinding]) -> Vec<QuickFix> {
    let mut fixes = Vec::new();

    for item in blockers.iter().chain(warnings.iter()) {
        if let Some(action) = item.fix_action.as_deref()
            && action == "recurring.post_due"
        {
            let noun = if item.count == 1 { "entry" } else { "entries" };
            fixes.push(QuickFix {
                label: "Post all due scheduled entries".to_owned(),
                description: format!("Post {} overdue recurring journal {noun} now.", item.count),
                action: "command".to_owned(),
                command: Some("recurring.post_due".to_owned()),
                resolve_path: None,
                count: item.count,
                safe: true,
            });
        }
    }

    for b in blockers {
        let Some(resolve_path) = b.resolve_path.as_deref().filter(|p| !p.is_empty()) else {
            continue;
        };
        if fixes.iter().any(|f| f.action == b.category) {
            continue;
        }
        fixes.push(QuickFix {
            label: format!("Resolve {}", b.title.to_lowercase()),
            description: b.fix_hint.clone(),
            action: "navigate".to_owned(),
            command: None,
            resolve_path: Some(resolve_path.to_owned()),
            count: b.count,
            safe: true,
        });
    }

    fixes
}

impl CloseReadinessReport {
    /// Assembles a complete [`CloseReadinessReport`] from a target period,
    /// optional invariant check summary, and ordered findings.
    pub fn build(
        period: CloseReadinessPeriod,
        invariants: Option<&InvariantReport>,
        findings: impl IntoIterator<Item = CloseFinding>,
        generated_at: DateTime<Utc>,
    ) -> Self {
        let mut blockers = Vec::new();
        let mut warnings = Vec::new();

        for finding in findings {
            match finding.severity {
                FindingSeverity::Blocking => blockers.push(finding),
                FindingSeverity::Warning => warnings.push(finding),
            }
        }

        let (invariant_failures, invariant_warnings, invariant_errored, invariants_passed, books_ok) = match invariants
        {
            Some(inv) => {
                // "A check that could not run is not a check that passed":
                // books are only confirmed ok when no critical invariant failed
                // AND no invariant check errored.
                let books_ok = inv.ok && inv.errored.is_empty();
                (
                    inv.critical_count,
                    inv.warning_count,
                    inv.errored.len(),
                    inv.passed.clone(),
                    books_ok,
                )
            }
            None => (0, 0, 0, Vec::new(), true),
        };

        let already_closed = period.status == PeriodStatus::Closed;
        let ready = !already_closed && books_ok && blockers.is_empty();
        let readiness_score = compute_readiness_score(books_ok, blockers.len(), warnings.len());
        let quick_fixes = build_quick_fixes(&blockers, &warnings);

        let summary = CloseReadinessSummary {
            blocker_count: blockers.len(),
            warning_count: warnings.len(),
            total_count: blockers.len() + warnings.len(),
            invariant_failures,
            invariant_warnings,
            invariant_errored,
            invariants_passed,
        };

        let meta = CloseReadinessMeta {
            generated_at,
            schema_version: CLOSE_READINESS_SCHEMA_VERSION,
            params: json!({ "period_id": period.id }),
        };

        Self {
            period,
            already_closed,
            ready,
            books_ok,
            readiness_score,
            blockers,
            warnings,
            summary,
            quick_fixes,
            meta,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::invariants::{
        CHECK_BALANCES_VISIBLE_IN_REPORTS, CHECK_BASIS_MATCHES_THE_BOOKS, CHECK_TRIAL_BALANCE_TIES, CheckFailure,
        CheckOutcome, ReportEntity,
    };
    use chrono::TimeZone;
    use proptest::prelude::*;

    fn ts() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 3, 31, 12, 0, 0).unwrap()
    }

    fn d(y: i32, m: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, day).unwrap()
    }

    fn period(status: PeriodStatus) -> CloseReadinessPeriod {
        CloseReadinessPeriod {
            id: Uuid::from_u128(10),
            name: "March 2026".to_owned(),
            start_date: d(2026, 3, 1),
            end_date: d(2026, 3, 31),
            status,
        }
    }

    fn inv_report(outcomes: Vec<(&str, CheckOutcome)>) -> InvariantReport {
        InvariantReport::build(
            ReportEntity {
                id: Uuid::from_u128(1),
                name: "Test Co".to_owned(),
            },
            ts(),
            outcomes.into_iter().map(|(k, v)| (k.to_owned(), v)),
        )
    }

    fn draft_blocker(count: usize) -> CloseFinding {
        CloseFinding {
            code: Cow::Borrowed(CODE_DRAFT_ENTRIES),
            category: CODE_DRAFT_ENTRIES.to_owned(),
            severity: FindingSeverity::Blocking,
            title: format!("{count} draft journal entries in period"),
            count,
            evidence: json!({ "count": count }),
            fix_hint: "Post or delete draft entries before closing.".to_owned(),
            resolve_path: Some("/journal?status=draft".to_owned()),
            fix_action: None,
        }
    }

    fn overdue_warning(count: usize) -> CloseFinding {
        CloseFinding {
            code: Cow::Borrowed(CODE_OVERDUE_SCHEDULED_ENTRIES),
            category: CODE_OVERDUE_SCHEDULED_ENTRIES.to_owned(),
            severity: FindingSeverity::Warning,
            title: format!("{count} overdue scheduled entries"),
            count,
            evidence: json!({ "count": count }),
            fix_hint: "Post or skip overdue scheduled entries.".to_owned(),
            resolve_path: Some("/recurring-entries".to_owned()),
            fix_action: Some("recurring.post_due".to_owned()),
        }
    }

    #[test]
    fn score_rules_cover_all_boundaries() {
        // Books not ok -> always 0, even with zero blockers and warnings.
        assert_eq!(compute_readiness_score(false, 0, 0), 0);
        assert_eq!(compute_readiness_score(false, 1, 0), 0);
        assert_eq!(compute_readiness_score(false, 0, 2), 0);

        // Clean -> 100.
        assert_eq!(compute_readiness_score(true, 0, 0), 100);

        // Warnings deduct 5 each, floored at 0.
        assert_eq!(compute_readiness_score(true, 0, 1), 95);
        assert_eq!(compute_readiness_score(true, 0, 3), 85);
        assert_eq!(compute_readiness_score(true, 0, 20), 0);
        assert_eq!(compute_readiness_score(true, 0, 25), 0);

        // Blockers deduct 25 each; 4+ blockers -> 0.
        assert_eq!(compute_readiness_score(true, 1, 0), 75);
        assert_eq!(compute_readiness_score(true, 2, 0), 50);
        assert_eq!(compute_readiness_score(true, 3, 0), 25);
        assert_eq!(compute_readiness_score(true, 4, 0), 0);
        assert_eq!(compute_readiness_score(true, 10, 0), 0);

        // Combined blockers and warnings.
        assert_eq!(compute_readiness_score(true, 1, 2), 65);
        assert_eq!(compute_readiness_score(true, 3, 5), 0);
        assert_eq!(compute_readiness_score(true, 3, 6), 0);

        // Overflow safety.
        assert_eq!(compute_readiness_score(true, usize::MAX, usize::MAX), 0);
    }

    #[test]
    fn clean_open_period_is_ready_with_score_100() {
        let inv = inv_report(vec![
            (CHECK_TRIAL_BALANCE_TIES, CheckOutcome::Passed),
            (CHECK_BALANCES_VISIBLE_IN_REPORTS, CheckOutcome::Passed),
        ]);
        let findings = findings_from_invariants(&inv);
        let r = CloseReadinessReport::build(period(PeriodStatus::Open), Some(&inv), findings, ts());

        assert!(r.ready);
        assert!(r.books_ok);
        assert!(!r.already_closed);
        assert_eq!(r.readiness_score, 100);
        assert!(r.blockers.is_empty());
        assert!(r.warnings.is_empty());
        assert!(r.quick_fixes.is_empty());
        assert_eq!(r.summary.blocker_count, 0);
        assert_eq!(r.summary.warning_count, 0);
        assert_eq!(r.summary.total_count, 0);
        assert_eq!(r.summary.invariant_failures, 0);
        assert_eq!(r.summary.invariant_warnings, 0);
        assert_eq!(r.summary.invariant_errored, 0);
        assert_eq!(
            r.summary.invariants_passed,
            vec![CHECK_TRIAL_BALANCE_TIES, CHECK_BALANCES_VISIBLE_IN_REPORTS]
        );
    }

    #[test]
    fn critical_invariant_failure_blocks_and_zeros_score_with_no_nav_fix() {
        let inv = inv_report(vec![
            (CHECK_TRIAL_BALANCE_TIES, CheckOutcome::Passed),
            (
                CHECK_BALANCES_VISIBLE_IN_REPORTS,
                CheckOutcome::failed(CheckFailure {
                    check: CHECK_BALANCES_VISIBLE_IN_REPORTS.to_owned(),
                    severity: InvariantSeverity::Critical,
                    summary: "1 inactive account(s) carry a balance".to_owned(),
                    evidence: json!({ "total_minor": -5000 }),
                    fix_hint: "Reactivate the account.".to_owned(),
                }),
            ),
        ]);
        let findings = findings_from_invariants(&inv);
        let r = CloseReadinessReport::build(period(PeriodStatus::Open), Some(&inv), findings, ts());

        assert!(!r.ready);
        assert!(!r.books_ok);
        assert_eq!(r.readiness_score, 0);
        assert_eq!(r.summary.invariant_failures, 1);
        assert_eq!(r.blockers.len(), 1);
        assert_eq!(r.blockers[0].code, CODE_LEDGER_INVARIANT_FAILED);
        assert_eq!(r.blockers[0].category, "invariant_balances_visible_in_reports");
        assert_eq!(r.blockers[0].severity, FindingSeverity::Blocking);
        assert_eq!(r.blockers[0].count, 1);
        assert_eq!(r.blockers[0].evidence, json!({ "total_minor": -5000 }));
        assert_eq!(r.blockers[0].resolve_path, None);
        // No navigation fix for invariant failures.
        assert!(r.quick_fixes.is_empty());
    }

    #[test]
    fn errored_invariant_surfaces_as_warning_and_blocks_readiness() {
        let inv = inv_report(vec![(
            CHECK_TRIAL_BALANCE_TIES,
            CheckOutcome::Errored("boom".to_owned()),
        )]);
        let findings = findings_from_invariants(&inv);
        let r = CloseReadinessReport::build(period(PeriodStatus::Open), Some(&inv), findings, ts());

        assert!(!r.books_ok);
        assert!(!r.ready);
        assert_eq!(r.readiness_score, 0);
        assert_eq!(r.summary.invariant_errored, 1);
        assert!(r.blockers.is_empty());
        assert_eq!(r.warnings.len(), 1);
        assert_eq!(r.warnings[0].code, CODE_INVARIANT_ERRORED);
        assert_eq!(r.warnings[0].category, "invariant_errored");
        assert_eq!(r.warnings[0].severity, FindingSeverity::Warning);
        assert!(r.warnings[0].title.contains("trial balance ties"));
        assert!(r.warnings[0].fix_hint.contains("unverified"));
        assert_eq!(r.warnings[0].evidence["error"], "boom");
    }

    #[test]
    fn chore_blocker_keeps_books_ok_true_and_score_positive() {
        let inv = inv_report(vec![(CHECK_TRIAL_BALANCE_TIES, CheckOutcome::Passed)]);
        let mut findings = findings_from_invariants(&inv);
        findings.push(draft_blocker(2));
        findings.push(overdue_warning(1));
        let r = CloseReadinessReport::build(period(PeriodStatus::Open), Some(&inv), findings, ts());

        assert!(!r.ready);
        assert!(r.books_ok);
        assert_eq!(r.readiness_score, 70); // 100 - 25 - 5
        assert_eq!(r.blockers.len(), 1);
        assert_eq!(r.warnings.len(), 1);
        assert_eq!(r.summary.total_count, 2);

        // Command quick fix for overdue scheduled entries + navigate quick fix for drafts.
        assert_eq!(r.quick_fixes.len(), 2);
        assert_eq!(r.quick_fixes[0].action, "command");
        assert_eq!(r.quick_fixes[0].command.as_deref(), Some("recurring.post_due"));
        assert_eq!(r.quick_fixes[1].action, "navigate");
        assert_eq!(r.quick_fixes[1].resolve_path.as_deref(), Some("/journal?status=draft"));
    }

    #[test]
    fn warning_only_invariant_keeps_books_ok_and_ready_true() {
        let inv = inv_report(vec![(
            CHECK_BASIS_MATCHES_THE_BOOKS,
            CheckOutcome::failed(CheckFailure {
                check: CHECK_BASIS_MATCHES_THE_BOOKS.to_owned(),
                severity: InvariantSeverity::Warning,
                summary: "Reported on cash basis while carrying $40.00 of AR/AP".to_owned(),
                evidence: json!({ "basis": "cash" }),
                fix_hint: "Confirm filing basis.".to_owned(),
            }),
        )]);
        let findings = findings_from_invariants(&inv);
        let r = CloseReadinessReport::build(period(PeriodStatus::Open), Some(&inv), findings, ts());

        assert!(r.books_ok);
        assert!(r.ready);
        assert_eq!(r.readiness_score, 95);
        assert_eq!(r.summary.invariant_warnings, 1);
        assert_eq!(r.warnings[0].code, CODE_LEDGER_INVARIANT_WARNING);
        assert_eq!(r.warnings[0].category, "invariant_basis_matches_the_books");
    }

    #[test]
    fn closed_period_reports_already_closed_and_not_ready() {
        let inv = inv_report(vec![(CHECK_TRIAL_BALANCE_TIES, CheckOutcome::Passed)]);
        let findings = findings_from_invariants(&inv);
        let r = CloseReadinessReport::build(period(PeriodStatus::Closed), Some(&inv), findings, ts());

        assert!(r.already_closed);
        assert!(!r.ready);
        assert!(r.books_ok);
        assert_eq!(r.period.status, PeriodStatus::Closed);
        assert_eq!(r.readiness_score, 100);
    }

    proptest! {
        #[test]
        fn score_invariants_hold(
            books_ok in any::<bool>(),
            blockers in 0usize..10,
            warnings in 0usize..30,
        ) {
            let score = compute_readiness_score(books_ok, blockers, warnings);
            prop_assert!(score <= 100);
            if !books_ok || blockers >= 4 {
                prop_assert_eq!(score, 0);
            } else if blockers == 0 && warnings == 0 {
                prop_assert_eq!(score, 100);
            } else {
                let expected = 100i64 - (blockers as i64) * 25 - (warnings as i64) * 5;
                prop_assert_eq!(i64::from(score), expected.max(0));
            }
            // Monotonicity: adding a blocker or warning never increases score.
            prop_assert!(compute_readiness_score(books_ok, blockers + 1, warnings) <= score);
            prop_assert!(compute_readiness_score(books_ok, blockers, warnings + 1) <= score);
        }
    }
}
