//! Pure bank reconciliation rules: status/lifecycle enums, starting balance,
//! credit-normal sign normalization, difference arithmetic, coverage windows,
//! completion blockers, and state transitions. No I/O, no clock, no database.

use std::fmt;
use std::str::FromStr;

use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::Cents;
use crate::account::{AccountSubType, AccountType, NormalBalance};
use crate::ledger::Side;

/// Stable completion blocker codes.
pub const BLOCKER_NOT_DRAFT: &str = "not_draft";
pub const BLOCKER_NOT_BALANCED: &str = "not_balanced";
pub const BLOCKER_PENDING_TRANSACTIONS: &str = "pending_transactions";
pub const BLOCKER_INCOMPLETE_COVERAGE: &str = "incomplete_coverage";

/// Lifecycle status of a reconciliation record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReconciliationStatus {
    Draft,
    Completed,
    Voided,
    Invalidated,
}

impl ReconciliationStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            ReconciliationStatus::Draft => "draft",
            ReconciliationStatus::Completed => "completed",
            ReconciliationStatus::Voided => "voided",
            ReconciliationStatus::Invalidated => "invalidated",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "draft" => ReconciliationStatus::Draft,
            "completed" => ReconciliationStatus::Completed,
            "voided" => ReconciliationStatus::Voided,
            "invalidated" => ReconciliationStatus::Invalidated,
            _ => return None,
        })
    }

    /// Whether this status represents a finalized reconciliation that anchors
    /// starting balances, coverage windows, and claimed lines for later ones.
    pub const fn is_prior_anchor(self) -> bool {
        matches!(
            self,
            ReconciliationStatus::Completed | ReconciliationStatus::Invalidated
        )
    }
}

impl fmt::Display for ReconciliationStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ReconciliationStatus {
    type Err = ParseReconciliationEnumError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| ParseReconciliationEnumError {
            kind: "reconciliation_status",
            value: s.to_owned(),
        })
    }
}

/// How the statement balance and period for a reconciliation were sourced.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReconciliationSourceKind {
    #[default]
    Manual,
    PdfStatement,
    FeedBalanceSnapshot,
}

impl ReconciliationSourceKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            ReconciliationSourceKind::Manual => "manual",
            ReconciliationSourceKind::PdfStatement => "pdf_statement",
            ReconciliationSourceKind::FeedBalanceSnapshot => "feed_balance_snapshot",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "manual" => ReconciliationSourceKind::Manual,
            "pdf_statement" => ReconciliationSourceKind::PdfStatement,
            "feed_balance_snapshot" => ReconciliationSourceKind::FeedBalanceSnapshot,
            _ => return None,
        })
    }
}

impl fmt::Display for ReconciliationSourceKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ReconciliationSourceKind {
    type Err = ParseReconciliationEnumError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| ParseReconciliationEnumError {
            kind: "reconciliation_source_kind",
            value: s.to_owned(),
        })
    }
}

/// Lifecycle status of a single cleared journal line item on a reconciliation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReconciliationItemLifecycle {
    Active,
    Reversed,
    Voided,
}

impl ReconciliationItemLifecycle {
    pub const fn as_str(self) -> &'static str {
        match self {
            ReconciliationItemLifecycle::Active => "active",
            ReconciliationItemLifecycle::Reversed => "reversed",
            ReconciliationItemLifecycle::Voided => "voided",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "active" => ReconciliationItemLifecycle::Active,
            "reversed" => ReconciliationItemLifecycle::Reversed,
            "voided" => ReconciliationItemLifecycle::Voided,
            _ => return None,
        })
    }
}

impl fmt::Display for ReconciliationItemLifecycle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ReconciliationItemLifecycle {
    type Err = ParseReconciliationEnumError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| ParseReconciliationEnumError {
            kind: "reconciliation_item_lifecycle",
            value: s.to_owned(),
        })
    }
}

/// Primary reason a completed reconciliation was invalidated.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StaleReason {
    LinesChanged,
    EntryReversed,
    PeriodReopened,
}

impl StaleReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            StaleReason::LinesChanged => "lines_changed",
            StaleReason::EntryReversed => "entry_reversed",
            StaleReason::PeriodReopened => "period_reopened",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "lines_changed" => StaleReason::LinesChanged,
            "entry_reversed" => StaleReason::EntryReversed,
            "period_reopened" => StaleReason::PeriodReopened,
            _ => return None,
        })
    }
}

impl fmt::Display for StaleReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for StaleReason {
    type Err = ParseReconciliationEnumError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| ParseReconciliationEnumError {
            kind: "stale_reason",
            value: s.to_owned(),
        })
    }
}

/// One recorded invalidation event on a reconciliation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InvalidationReason {
    pub code: StaleReason,
    pub detail: String,
    pub recorded_at: DateTime<Utc>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub journal_entry_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub period_id: Option<Uuid>,
}

/// Appends `reason` to `existing` unless an identical `(code, journal_entry_id, period_id)`
/// entry is already recorded. Returns `true` if `existing` was modified.
pub fn append_invalidation_reason(existing: &mut Vec<InvalidationReason>, reason: InvalidationReason) -> bool {
    let dup = existing.iter().any(|r| {
        r.code == reason.code && r.journal_entry_id == reason.journal_entry_id && r.period_id == reason.period_id
    });
    if dup {
        return false;
    }
    existing.push(reason);
    true
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid {kind} `{value}`")]
pub struct ParseReconciliationEnumError {
    pub kind: &'static str,
    pub value: String,
}

/// Rule refusals for reconciliation operations.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ReconciliationError {
    #[error("end_date ({end_date}) must be on or after start_date ({start_date})")]
    InvalidDateRange { start_date: NaiveDate, end_date: NaiveDate },
    #[error("only draft reconciliations can be modified")]
    NotDraft,
    #[error("only completed or invalidated reconciliations can be voided")]
    NotCompletedOrInvalidated,
    #[error("cannot void: a later completed or invalidated reconciliation exists for this account")]
    LaterReconciliationExists,
    #[error("only voided or invalidated reconciliations can be restarted")]
    CannotRestart,
    #[error("account is not a reconcilable bank, cash, credit card, or feed-backed account")]
    AccountNotReconcilable,
}

impl ReconciliationError {
    pub const fn code(&self) -> &'static str {
        match self {
            ReconciliationError::InvalidDateRange { .. } => "invalid_date_range",
            ReconciliationError::NotDraft => "reconciliation_not_draft",
            ReconciliationError::NotCompletedOrInvalidated => "reconciliation_not_voidable",
            ReconciliationError::LaterReconciliationExists => "later_reconciliation_exists",
            ReconciliationError::CannotRestart => "reconciliation_not_restartable",
            ReconciliationError::AccountNotReconcilable => "account_not_reconcilable",
        }
    }
}

/// Whether an account can be reconciled (matches Rails `reconcilable_account?`).
///
/// Active asset or liability accounts whose sub_type is `bank`, `cash`, or
/// `credit_card`, or any active asset/liability account mapped to a bank feed.
pub fn is_reconcilable_account(
    active: bool,
    account_type: AccountType,
    sub_type: Option<AccountSubType>,
    has_feed_account: bool,
) -> bool {
    active
        && matches!(account_type, AccountType::Asset | AccountType::Liability)
        && (matches!(
            sub_type,
            Some(AccountSubType::Bank | AccountSubType::Cash | AccountSubType::CreditCard)
        ) || has_feed_account)
}

/// Validates that `end_date >= start_date`.
pub fn validate_dates(start_date: NaiveDate, end_date: NaiveDate) -> Result<(), ReconciliationError> {
    if end_date < start_date {
        return Err(ReconciliationError::InvalidDateRange { start_date, end_date });
    }
    Ok(())
}

/// Converts a positive-convention statement balance into ledger debit-minus-credit
/// sign convention.
///
/// For credit-normal accounts (such as credit cards), a positive statement
/// balance represents a credit balance owed and flips sign so comparison with
/// debit-minus-credit ledger totals works identically to asset accounts.
pub fn normalize_statement_balance(statement_balance: Cents, normal_balance: NormalBalance) -> Cents {
    match normal_balance {
        NormalBalance::Debit => statement_balance,
        NormalBalance::Credit => -statement_balance,
    }
}

/// Starting balance (in debit-minus-credit ledger convention) for a reconciliation.
///
/// - When a prior completed or invalidated reconciliation exists for the account
///   with `end_date < this.end_date`, the starting balance is that prior
///   reconciliation's normalized statement ending balance.
/// - For the first reconciliation of an account (no prior reconciliation), the
///   reconciliation covers from the account's very first activity (including
///   opening balances), so the balance before first activity is `Cents::ZERO`.
pub fn starting_balance(prior_ending_balance: Option<Cents>, normal_balance: NormalBalance) -> Cents {
    match prior_ending_balance {
        Some(prior) => normalize_statement_balance(prior, normal_balance),
        None => Cents::ZERO,
    }
}

/// Signed contribution (`debit - credit`) of one journal line to `cleared_delta`.
pub fn line_delta(side: Side, amount: Cents) -> Cents {
    match side {
        Side::Debit => amount,
        Side::Credit => -amount,
    }
}

/// Arithmetic totals for a reconciliation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReconciliationMath {
    pub starting_balance_cents: Cents,
    pub cleared_delta_cents: Cents,
    pub computed_ending_balance_cents: Cents,
    pub normalized_ending_balance_cents: Cents,
    pub ending_balance_cents: Cents,
    pub difference_cents: Cents,
    pub balanced: bool,
    pub credit_normal: bool,
}

/// Computes starting balance, computed ending balance, normalized statement
/// ending balance, and difference for a reconciliation.
pub fn compute_math(
    normal_balance: NormalBalance,
    prior_ending_balance: Option<Cents>,
    statement_ending_balance: Cents,
    cleared_delta: Cents,
) -> ReconciliationMath {
    let start = starting_balance(prior_ending_balance, normal_balance);
    let computed = start + cleared_delta;
    let normalized = normalize_statement_balance(statement_ending_balance, normal_balance);
    let difference = normalized - computed;
    ReconciliationMath {
        starting_balance_cents: start,
        cleared_delta_cents: cleared_delta,
        computed_ending_balance_cents: computed,
        normalized_ending_balance_cents: normalized,
        ending_balance_cents: statement_ending_balance,
        difference_cents: difference,
        balanced: difference == Cents::ZERO,
        credit_normal: normal_balance == NormalBalance::Credit,
    }
}

/// Inclusive lower date bound of a reconciliation's coverage window.
///
/// - `None` when no prior reconciliation exists (covers from the account's
///   very first activity through `end_date`).
/// - `Some(prior_end_date + 1 day)` when a prior reconciliation exists.
pub fn coverage_start_date(prior_end_date: Option<NaiveDate>) -> Option<NaiveDate> {
    prior_end_date.and_then(|d| d.succ_opt())
}

/// Whether `entry_date` falls within the reconciliation's coverage window.
pub fn entry_date_in_coverage(
    entry_date: NaiveDate,
    recon_end_date: NaiveDate,
    prior_end_date: Option<NaiveDate>,
) -> bool {
    entry_date <= recon_end_date && prior_end_date.is_none_or(|p| entry_date > p)
}

/// Whether a completed reconciliation covers a reopened period (either directly
/// belonging to that period or spanning its dates in its coverage window).
pub fn period_covered_by_reconciliation(
    recon_period_id: Uuid,
    recon_end_date: NaiveDate,
    prior_end_date: Option<NaiveDate>,
    reopened_period_id: Uuid,
    reopened_start_date: NaiveDate,
    reopened_end_date: NaiveDate,
) -> bool {
    if recon_period_id == reopened_period_id {
        return true;
    }
    recon_end_date >= reopened_start_date && prior_end_date.is_none_or(|p| p < reopened_end_date)
}

/// Integer-rounded coverage percentage (`0..=u32::MAX`), avoiding floats.
///
/// Returns `100` when `total_lines_in_range == 0`.
pub fn coverage_pct(cleared_line_count: usize, total_lines_in_range: usize) -> u32 {
    if total_lines_in_range == 0 {
        return 100;
    }
    let cleared = cleared_line_count as u128;
    let total = total_lines_in_range as u128;
    let rounded = (cleared * 100 + total / 2) / total;
    u32::try_from(rounded).unwrap_or(u32::MAX)
}

/// Inputs required to evaluate whether a reconciliation can be completed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompletionCheckInput {
    pub status: ReconciliationStatus,
    pub difference: Cents,
    pub pending_transaction_count: usize,
    pub total_lines_in_range: usize,
    pub cleared_line_count: usize,
    pub prior_reconciliation_exists: bool,
}

/// One reason a reconciliation cannot yet be completed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompletionBlocker {
    pub code: &'static str,
    pub message: String,
}

/// Evaluates all completion gates in canonical Rails order.
pub fn evaluate_completion_blockers(input: &CompletionCheckInput) -> Vec<CompletionBlocker> {
    let mut blockers = Vec::new();

    if input.status != ReconciliationStatus::Draft {
        blockers.push(CompletionBlocker {
            code: BLOCKER_NOT_DRAFT,
            message: "Reconciliation is not a draft".to_owned(),
        });
    }

    if input.difference != Cents::ZERO {
        blockers.push(CompletionBlocker {
            code: BLOCKER_NOT_BALANCED,
            message: "Reconciliation is not balanced".to_owned(),
        });
    }

    if input.pending_transaction_count > 0 {
        let s = if input.pending_transaction_count == 1 { "" } else { "s" };
        blockers.push(CompletionBlocker {
            code: BLOCKER_PENDING_TRANSACTIONS,
            message: format!(
                "Cannot complete: {} pending transaction{s} in reconciled date range",
                input.pending_transaction_count
            ),
        });
    }

    if !input.prior_reconciliation_exists && input.cleared_line_count < input.total_lines_in_range {
        let uncleared = input.total_lines_in_range - input.cleared_line_count;
        let s = if uncleared == 1 { "" } else { "s" };
        blockers.push(CompletionBlocker {
            code: BLOCKER_INCOMPLETE_COVERAGE,
            message: format!(
                "Cannot complete: {uncleared} uncleared line{s} with no prior reconciliation for this account"
            ),
        });
    }

    blockers
}

/// Checks whether a reconciliation can be updated, toggled, or deleted/abandoned.
pub fn can_modify_draft(status: ReconciliationStatus) -> Result<(), ReconciliationError> {
    if status == ReconciliationStatus::Draft {
        Ok(())
    } else {
        Err(ReconciliationError::NotDraft)
    }
}

/// Checks whether a reconciliation can be voided.
pub fn can_void(status: ReconciliationStatus, later_completed_exists: bool) -> Result<(), ReconciliationError> {
    if !matches!(
        status,
        ReconciliationStatus::Completed | ReconciliationStatus::Invalidated
    ) {
        return Err(ReconciliationError::NotCompletedOrInvalidated);
    }
    if later_completed_exists {
        return Err(ReconciliationError::LaterReconciliationExists);
    }
    Ok(())
}

/// Checks whether a reconciliation can be restarted as a draft.
pub fn can_restart(status: ReconciliationStatus) -> Result<(), ReconciliationError> {
    if matches!(status, ReconciliationStatus::Voided | ReconciliationStatus::Invalidated) {
        Ok(())
    } else {
        Err(ReconciliationError::CannotRestart)
    }
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;
    use proptest::prelude::*;

    use super::*;

    fn d(y: i32, m: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, day).unwrap()
    }

    #[test]
    fn enum_round_trips() {
        for s in [
            ReconciliationStatus::Draft,
            ReconciliationStatus::Completed,
            ReconciliationStatus::Voided,
            ReconciliationStatus::Invalidated,
        ] {
            assert_eq!(ReconciliationStatus::parse(s.as_str()), Some(s));
            assert_eq!(s.to_string().parse::<ReconciliationStatus>().unwrap(), s);
        }
        for k in [
            ReconciliationSourceKind::Manual,
            ReconciliationSourceKind::PdfStatement,
            ReconciliationSourceKind::FeedBalanceSnapshot,
        ] {
            assert_eq!(ReconciliationSourceKind::parse(k.as_str()), Some(k));
            assert_eq!(k.to_string().parse::<ReconciliationSourceKind>().unwrap(), k);
        }
        for l in [
            ReconciliationItemLifecycle::Active,
            ReconciliationItemLifecycle::Reversed,
            ReconciliationItemLifecycle::Voided,
        ] {
            assert_eq!(ReconciliationItemLifecycle::parse(l.as_str()), Some(l));
            assert_eq!(l.to_string().parse::<ReconciliationItemLifecycle>().unwrap(), l);
        }
        for r in [
            StaleReason::LinesChanged,
            StaleReason::EntryReversed,
            StaleReason::PeriodReopened,
        ] {
            assert_eq!(StaleReason::parse(r.as_str()), Some(r));
            assert_eq!(r.to_string().parse::<StaleReason>().unwrap(), r);
        }
    }

    #[test]
    fn reconcilable_account_rules() {
        assert!(is_reconcilable_account(
            true,
            AccountType::Asset,
            Some(AccountSubType::Bank),
            false
        ));
        assert!(is_reconcilable_account(
            true,
            AccountType::Asset,
            Some(AccountSubType::Cash),
            false
        ));
        assert!(is_reconcilable_account(
            true,
            AccountType::Liability,
            Some(AccountSubType::CreditCard),
            false
        ));
        assert!(is_reconcilable_account(
            true,
            AccountType::Asset,
            Some(AccountSubType::Clearing),
            true
        ));
        assert!(!is_reconcilable_account(
            true,
            AccountType::Asset,
            Some(AccountSubType::Clearing),
            false
        ));
        assert!(!is_reconcilable_account(
            false,
            AccountType::Asset,
            Some(AccountSubType::Bank),
            true
        ));
        assert!(!is_reconcilable_account(
            true,
            AccountType::Expense,
            Some(AccountSubType::Software),
            true
        ));
    }

    #[test]
    fn debit_and_credit_normal_math() {
        // Bank checking: prior $10.00, cleared +$50.00, statement $60.00 -> balanced
        let m = compute_math(NormalBalance::Debit, Some(Cents(1_000)), Cents(6_000), Cents(5_000));
        assert_eq!(m.starting_balance_cents, Cents(1_000));
        assert_eq!(m.computed_ending_balance_cents, Cents(6_000));
        assert_eq!(m.normalized_ending_balance_cents, Cents(6_000));
        assert_eq!(m.difference_cents, Cents::ZERO);
        assert!(m.balanced);
        assert!(!m.credit_normal);

        // Credit card first recon: charge $125.00 (credit -> delta -12_500), statement $125.00 -> balanced
        let cc1 = compute_math(NormalBalance::Credit, None, Cents(12_500), Cents(-12_500));
        assert_eq!(cc1.starting_balance_cents, Cents::ZERO);
        assert_eq!(cc1.computed_ending_balance_cents, Cents(-12_500));
        assert_eq!(cc1.normalized_ending_balance_cents, Cents(-12_500));
        assert_eq!(cc1.difference_cents, Cents::ZERO);
        assert!(cc1.balanced);
        assert!(cc1.credit_normal);

        // Credit card second recon: prior $125.00, paid $125.00 (+12_500) and charged $50.00 (-5_000) -> delta +7_500
        // Statement ending balance = $50.00 -> balanced
        let cc2 = compute_math(NormalBalance::Credit, Some(Cents(12_500)), Cents(5_000), Cents(7_500));
        assert_eq!(cc2.starting_balance_cents, Cents(-12_500));
        assert_eq!(cc2.computed_ending_balance_cents, Cents(-5_000));
        assert_eq!(cc2.normalized_ending_balance_cents, Cents(-5_000));
        assert_eq!(cc2.difference_cents, Cents::ZERO);
        assert!(cc2.balanced);
    }

    #[test]
    fn coverage_and_completion_blockers() {
        assert_eq!(coverage_start_date(None), None);
        assert_eq!(coverage_start_date(Some(d(2026, 1, 31))), Some(d(2026, 2, 1)));
        assert_eq!(coverage_pct(0, 0), 100);
        assert_eq!(coverage_pct(7, 7), 100);
        assert_eq!(coverage_pct(1, 2), 50);
        assert_eq!(coverage_pct(2, 3), 67);

        let blockers = evaluate_completion_blockers(&CompletionCheckInput {
            status: ReconciliationStatus::Draft,
            difference: Cents(-5_000),
            pending_transaction_count: 1,
            total_lines_in_range: 2,
            cleared_line_count: 1,
            prior_reconciliation_exists: false,
        });
        assert_eq!(blockers.len(), 3);
        assert_eq!(blockers[0].code, BLOCKER_NOT_BALANCED);
        assert_eq!(blockers[1].code, BLOCKER_PENDING_TRANSACTIONS);
        assert_eq!(blockers[2].code, BLOCKER_INCOMPLETE_COVERAGE);

        // With a prior reconciliation, partial coverage does NOT block completion (outstanding checks).
        let blockers_with_prior = evaluate_completion_blockers(&CompletionCheckInput {
            status: ReconciliationStatus::Draft,
            difference: Cents::ZERO,
            pending_transaction_count: 0,
            total_lines_in_range: 5,
            cleared_line_count: 3,
            prior_reconciliation_exists: true,
        });
        assert!(blockers_with_prior.is_empty());
    }

    #[test]
    fn period_coverage_checks() {
        let jan = Uuid::now_v7();
        let feb = Uuid::now_v7();

        // Separate Jan and Feb reconciliations: reopening Jan only hits Jan.
        assert!(period_covered_by_reconciliation(
            jan,
            d(2026, 1, 31),
            None,
            jan,
            d(2026, 1, 1),
            d(2026, 1, 31)
        ));
        assert!(!period_covered_by_reconciliation(
            feb,
            d(2026, 2, 28),
            Some(d(2026, 1, 31)),
            jan,
            d(2026, 1, 1),
            d(2026, 1, 31)
        ));

        // Catch-up Feb reconciliation with no prior recon covers Jan too.
        assert!(period_covered_by_reconciliation(
            feb,
            d(2026, 2, 28),
            None,
            jan,
            d(2026, 1, 1),
            d(2026, 1, 31)
        ));

        // Reopening Feb never hits Jan's reconciliation.
        assert!(!period_covered_by_reconciliation(
            jan,
            d(2026, 1, 31),
            None,
            feb,
            d(2026, 2, 1),
            d(2026, 2, 28)
        ));
    }

    #[test]
    fn append_invalidation_reason_deduplicates() {
        let ts = Utc.with_ymd_and_hms(2026, 5, 1, 12, 0, 0).unwrap();
        let je = Uuid::now_v7();
        let mut reasons = Vec::new();
        assert!(append_invalidation_reason(
            &mut reasons,
            InvalidationReason {
                code: StaleReason::EntryReversed,
                detail: "entry reversed".into(),
                recorded_at: ts,
                journal_entry_id: Some(je),
                period_id: None,
            }
        ));
        assert!(!append_invalidation_reason(
            &mut reasons,
            InvalidationReason {
                code: StaleReason::EntryReversed,
                detail: "duplicate".into(),
                recorded_at: ts,
                journal_entry_id: Some(je),
                period_id: None,
            }
        ));
        assert_eq!(reasons.len(), 1);
    }

    #[test]
    fn state_transitions() {
        assert!(can_modify_draft(ReconciliationStatus::Draft).is_ok());
        assert_eq!(
            can_modify_draft(ReconciliationStatus::Completed).unwrap_err().code(),
            "reconciliation_not_draft"
        );
        assert!(can_void(ReconciliationStatus::Completed, false).is_ok());
        assert!(can_void(ReconciliationStatus::Invalidated, false).is_ok());
        assert_eq!(
            can_void(ReconciliationStatus::Completed, true).unwrap_err().code(),
            "later_reconciliation_exists"
        );
        assert_eq!(
            can_void(ReconciliationStatus::Draft, false).unwrap_err().code(),
            "reconciliation_not_voidable"
        );
        assert!(can_restart(ReconciliationStatus::Voided).is_ok());
        assert!(can_restart(ReconciliationStatus::Invalidated).is_ok());
        assert_eq!(
            can_restart(ReconciliationStatus::Draft).unwrap_err().code(),
            "reconciliation_not_restartable"
        );
    }

    proptest! {
        #[test]
        fn balanced_iff_starting_plus_delta_equals_normalized_ending(
            is_credit in any::<bool>(),
            prior in prop::option::of(-10_000_000_000i64..=10_000_000_000i64),
            ending in -10_000_000_000i64..=10_000_000_000i64,
            delta in -10_000_000_000i64..=10_000_000_000i64,
        ) {
            let nb = if is_credit { NormalBalance::Credit } else { NormalBalance::Debit };
            let m = compute_math(nb, prior.map(Cents), Cents(ending), Cents(delta));
            prop_assert_eq!(m.balanced, m.difference_cents == Cents::ZERO);
            prop_assert_eq!(
                m.computed_ending_balance_cents + m.difference_cents,
                m.normalized_ending_balance_cents
            );
            if is_credit {
                prop_assert_eq!(m.normalized_ending_balance_cents, Cents(-ending));
            } else {
                prop_assert_eq!(m.normalized_ending_balance_cents, Cents(ending));
            }
        }

        #[test]
        fn multi_period_chain_balances_when_each_period_clears_exact_change(
            is_credit in any::<bool>(),
            deltas in prop::collection::vec(-1_000_000i64..=1_000_000i64, 1..12),
        ) {
            let nb = if is_credit { NormalBalance::Credit } else { NormalBalance::Debit };
            let mut prior_statement: Option<Cents> = None;
            let mut running_ledger = Cents::ZERO;

            for d_val in deltas {
                let delta = Cents(d_val);
                running_ledger += delta;
                let stmt_bal = match nb {
                    NormalBalance::Debit => running_ledger,
                    NormalBalance::Credit => -running_ledger,
                };
                let m = compute_math(nb, prior_statement, stmt_bal, delta);
                prop_assert!(m.balanced);
                prop_assert_eq!(m.difference_cents, Cents::ZERO);
                prior_statement = Some(stmt_bal);
            }
        }

        #[test]
        fn first_reconciliation_requires_all_lines_cleared(
            total in 0usize..500,
            cleared in 0usize..500,
        ) {
            let clamped_cleared = cleared.min(total);
            let blockers = evaluate_completion_blockers(&CompletionCheckInput {
                status: ReconciliationStatus::Draft,
                difference: Cents::ZERO,
                pending_transaction_count: 0,
                total_lines_in_range: total,
                cleared_line_count: clamped_cleared,
                prior_reconciliation_exists: false,
            });
            prop_assert_eq!(blockers.is_empty(), clamped_cleared == total);
        }
    }
}
