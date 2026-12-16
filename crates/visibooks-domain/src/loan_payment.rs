//! Loan payments: payment split calculation, 2% interest-only tolerance,
//! escrow history resolution, schedule recast, exact-tie auto-match windows,
//! and payment journal line generation.
//!
//! Pure domain rules: no I/O, no clock, no database. All money arithmetic uses
//! exact integer [`Cents`] / `u128` rationals with half-away-from-zero rounding.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::str::FromStr;

use chrono::{Days, NaiveDate};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::Cents;
use crate::ledger::{JournalLine, Side};
use crate::loan::{
    self, DEFAULT_UNPAID_HORIZON_DAYS, DayCountConvention, LastPaymentSummary, LoanDirection, LoanError, LoanSummary,
    MAX_NOTES_CHARS, NextUnpaidPeriod, SchedulePeriod, UnpaidPeriodView, orient_lines, sub_months,
};

/// Auto-match early window: at most 45 days before a period's due date.
pub const AUTO_MATCH_EARLY_WINDOW_DAYS: i64 = 45;

/// Auto-match late window: at most 365 days after a period's due date.
pub const AUTO_MATCH_LATE_WINDOW_DAYS: i64 = 365;

/// Numerator of the 2% interest-only tolerance (`2 / 100`).
pub const INTEREST_ONLY_TOLERANCE_NUM: i128 = 2;

/// Denominator of the 2% interest-only tolerance (`2 / 100`).
pub const INTEREST_ONLY_TOLERANCE_DEN: i128 = 100;

/// Maximum character length of a loan payment's `end_reason`.
pub const MAX_END_REASON_CHARS: usize = 500;

const RATE_SCALE: u128 = 100_000;
const THIRTY_360_DENOM: u128 = RATE_SCALE * 12;
const ACTUAL_365_DENOM: u128 = RATE_SCALE * 365;
const ACTUAL_360_DENOM: u128 = RATE_SCALE * 360;

/// Lifecycle state of a loan payment record (never hard-deleted; voiding
/// transitions `active -> voided`, preserving full lineage).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LoanPaymentLifecycleStatus {
    #[default]
    Active,
    Reversed,
    Voided,
}

impl LoanPaymentLifecycleStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            LoanPaymentLifecycleStatus::Active => "active",
            LoanPaymentLifecycleStatus::Reversed => "reversed",
            LoanPaymentLifecycleStatus::Voided => "voided",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "active" => Some(LoanPaymentLifecycleStatus::Active),
            "reversed" => Some(LoanPaymentLifecycleStatus::Reversed),
            "voided" => Some(LoanPaymentLifecycleStatus::Voided),
            _ => None,
        }
    }

    pub const fn from_rails_enum(v: i32) -> Option<Self> {
        match v {
            0 => Some(LoanPaymentLifecycleStatus::Active),
            1 => Some(LoanPaymentLifecycleStatus::Reversed),
            2 => Some(LoanPaymentLifecycleStatus::Voided),
            _ => None,
        }
    }

    pub const fn is_active(self) -> bool {
        matches!(self, LoanPaymentLifecycleStatus::Active)
    }
}

impl fmt::Display for LoanPaymentLifecycleStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for LoanPaymentLifecycleStatus {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| format!("unknown loan payment lifecycle_status: {s:?}"))
    }
}

/// One historical escrow-change entry on a loan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EscrowChangePoint {
    pub id: Uuid,
    pub effective_date: NaiveDate,
    pub monthly_escrow_minor: Cents,
}

/// Validates inputs for creating an escrow change.
pub fn validate_escrow_change(
    direction: LoanDirection,
    has_escrow_account: bool,
    monthly_escrow_minor: Cents,
    notes: Option<&str>,
) -> Result<(), LoanError> {
    if direction == LoanDirection::Lent {
        return Err(LoanError::new(
            "escrow_not_supported_for_lent_loan",
            "escrow isn't supported on a loan you lent",
        ));
    }
    if !has_escrow_account {
        return Err(LoanError::new(
            "escrow_account_required",
            "loan must have an escrow_account_id to record escrow changes",
        ));
    }
    if !monthly_escrow_minor.is_positive() {
        return Err(LoanError::new(
            "invalid_monthly_escrow",
            "monthly_escrow_minor must be positive",
        ));
    }
    if let Some(n) = notes
        && n.chars().count() > MAX_NOTES_CHARS
    {
        return Err(LoanError::new(
            "invalid_notes",
            format!("notes must be at most {MAX_NOTES_CHARS} characters"),
        ));
    }
    Ok(())
}

/// Resolves the monthly escrow amount effective on `date` and the `escrow_changes.id`
/// it came from (if any).
///
/// The effective change is the latest entry in `changes` with `effective_date <= date`
/// (later slice position breaks ties when multiple changes share the same
/// `effective_date`, so callers passing rows sorted by
/// `(effective_date ASC, created_at ASC, id ASC)` get deterministic latest-wins
/// behavior). Falls back to `base_monthly_escrow` (or zero if absent/non-positive).
pub fn resolve_escrow_source_for_date(
    base_monthly_escrow: Option<Cents>,
    changes: &[EscrowChangePoint],
    date: NaiveDate,
) -> (Cents, Option<Uuid>) {
    let mut best: Option<&EscrowChangePoint> = None;
    for change in changes {
        if change.effective_date <= date && best.is_none_or(|b| change.effective_date >= b.effective_date) {
            best = Some(change);
        }
    }
    if let Some(change) = best {
        return (change.monthly_escrow_minor, Some(change.id));
    }
    (
        base_monthly_escrow.filter(|e| e.is_positive()).unwrap_or(Cents::ZERO),
        None,
    )
}

/// Resolves the monthly escrow amount effective on `date`.
pub fn resolve_escrow_for_date(
    base_monthly_escrow: Option<Cents>,
    changes: &[EscrowChangePoint],
    date: NaiveDate,
) -> Cents {
    resolve_escrow_source_for_date(base_monthly_escrow, changes, date).0
}

/// Expected total cash for one schedule period using the loan's escrow history
/// as of `period.due_date`. Period 0 (prepaid stub interest) never includes escrow.
pub fn expected_period_total_with_escrow(
    period: &SchedulePeriod,
    base_monthly_escrow: Option<Cents>,
    changes: &[EscrowChangePoint],
) -> Cents {
    if period.period_number == 0 {
        return period.payment_minor;
    }
    let has_escrow = base_monthly_escrow.is_some_and(Cents::is_positive) || !changes.is_empty();
    let escrow = if has_escrow {
        resolve_escrow_for_date(base_monthly_escrow, changes, period.due_date)
    } else {
        Cents::ZERO
    };
    period.payment_minor + escrow
}

/// Minimal view of a recorded payment used to check whether an escrow change is
/// relied upon and to drive recast / summary calculations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecordedPaymentRef {
    pub period_number: Option<i32>,
    pub payment_date: NaiveDate,
    pub interest_minor: Cents,
    pub principal_minor: Cents,
    pub extra_principal_minor: Cents,
    pub escrow_minor: Cents,
    pub total_minor: Cents,
    pub escrow_change_id: Option<Uuid>,
}

impl RecordedPaymentRef {
    pub fn is_principal_only(&self) -> bool {
        self.period_number.is_none()
    }
}

/// Returns `true` if any recorded payment relied on `change_id`: either because
/// the payment explicitly stamped `escrow_change_id == Some(change_id)` or
/// because its schedule period's `due_date` resolves to `change_id` while the
/// payment booked positive escrow (covering payments imported from Rails where
/// `escrow_change_id` was not stored).
pub fn is_escrow_change_relied_on(
    change_id: Uuid,
    base_monthly_escrow: Option<Cents>,
    changes: &[EscrowChangePoint],
    schedule_periods: &[SchedulePeriod],
    payments: &[RecordedPaymentRef],
) -> bool {
    let due_by_period: HashMap<i32, NaiveDate> = schedule_periods
        .iter()
        .map(|sp| (sp.period_number, sp.due_date))
        .collect();

    for p in payments {
        if p.escrow_change_id == Some(change_id) {
            return true;
        }
        if p.escrow_minor.is_positive()
            && let Some(pn) = p.period_number
            && pn > 0
            && let Some(&due_date) = due_by_period.get(&pn)
        {
            let (_, source_id) = resolve_escrow_source_for_date(base_monthly_escrow, changes, due_date);
            if source_id == Some(change_id) {
                return true;
            }
        }
    }
    false
}

/// Returns `true` when `bank_amount_cents` moves money in the right direction
/// for a payment on a loan with `direction`:
/// - `Borrowed`: negative (money out)
/// - `Lent`: positive (money in)
pub const fn is_valid_payment_direction(direction: LoanDirection, bank_amount_cents: Cents) -> bool {
    match direction {
        LoanDirection::Borrowed => bank_amount_cents.0 < 0,
        LoanDirection::Lent => bank_amount_cents.0 > 0,
    }
}

/// Human-readable direction label matching Rails error messages.
pub const fn payment_direction_label(direction: LoanDirection) -> &'static str {
    match direction {
        LoanDirection::Borrowed => "money out of",
        LoanDirection::Lent => "money into",
    }
}

/// Inputs to [`compute_payment_split`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PaymentSplitInput<'a> {
    /// Absolute cash amount from the bank row (must be positive).
    pub amount_minor: Cents,
    /// Target schedule period (`None` for a principal-only paydown).
    pub period: Option<&'a SchedulePeriod>,
    /// Number of interest-only months on the loan (periods `1..=interest_only_months`).
    pub interest_only_months: i32,
    /// Resolved escrow amount for this period's due date (always 0 for period 0
    /// and principal-only paydowns).
    pub escrow_minor: Cents,
}

/// Split of a bank transaction's cash amount into interest, scheduled principal,
/// extra principal, and escrow.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct PaymentSplit {
    pub total_minor: Cents,
    pub interest_minor: Cents,
    pub principal_minor: Cents,
    pub extra_principal_minor: Cents,
    pub escrow_minor: Cents,
    /// `true` only when this is a scheduled payment that ties out to the cent
    /// against the schedule period (`extra_principal == 0`,
    /// `principal == period.principal_minor`, `interest == period.interest_minor`).
    pub exact: bool,
}

/// Computes the payment split from a bank amount without side effects.
///
/// Rules:
/// - Principal-only paydown (`period == None`): all cash goes to `extra_principal_minor`,
///   `exact == false`.
/// - Scheduled period: interest comes from the schedule period, escrow from the
///   escrow history as of the period's due date, and whatever remains is principal.
/// - In an interest-only period (`period.principal_minor == 0` and
///   `1 <= period.period_number <= interest_only_months`), a payment whose
///   difference from scheduled interest + escrow is within 2% of scheduled
///   interest (`|remaining| * 100 <= interest * 2`) is booked entirely as interest
///   (and is marked `exact = false`).
/// - If `remaining < 0`, returns `Err(LoanError { code: "short_payment", .. })`.
/// - Anything above scheduled principal goes to `extra_principal_minor`; an
///   underpayment puts all remaining cash into `principal_minor` with
///   `extra_principal_minor = 0`.
pub fn compute_payment_split(input: PaymentSplitInput<'_>) -> Result<PaymentSplit, LoanError> {
    let total = input.amount_minor;
    if !total.is_positive() {
        return Err(LoanError::new(
            "invalid_payment_amount",
            "payment amount must be positive",
        ));
    }

    let Some(sp) = input.period else {
        return Ok(PaymentSplit {
            total_minor: total,
            interest_minor: Cents::ZERO,
            principal_minor: Cents::ZERO,
            extra_principal_minor: total,
            escrow_minor: Cents::ZERO,
            exact: false,
        });
    };

    let mut interest = sp.interest_minor;
    let escrow = if sp.period_number == 0 {
        Cents::ZERO
    } else {
        input.escrow_minor
    };
    let mut remaining = total - interest - escrow;

    let is_interest_only =
        sp.principal_minor.is_zero() && sp.period_number >= 1 && sp.period_number <= input.interest_only_months;

    if !remaining.is_zero() && is_interest_only && interest.0 >= 0 {
        let abs_rem = (remaining.0 as i128).abs();
        let interest_i128 = interest.0 as i128;
        if abs_rem * INTEREST_ONLY_TOLERANCE_DEN <= interest_i128 * INTEREST_ONLY_TOLERANCE_NUM {
            interest += remaining;
            remaining = Cents::ZERO;
        }
    }

    if remaining.is_negative() {
        return Err(LoanError::new(
            "short_payment",
            "Transaction amount does not cover interest and escrow",
        ));
    }

    let scheduled_principal = sp.principal_minor;
    let (principal, extra_principal) = if remaining >= scheduled_principal {
        (scheduled_principal, remaining - scheduled_principal)
    } else {
        (remaining, Cents::ZERO)
    };

    let exact = extra_principal.is_zero() && principal == sp.principal_minor && interest == sp.interest_minor;

    Ok(PaymentSplit {
        total_minor: total,
        interest_minor: interest,
        principal_minor: principal,
        extra_principal_minor: extra_principal,
        escrow_minor: escrow,
        exact,
    })
}

/// Canonical journal entry memo for a loan payment.
pub fn payment_journal_memo(loan_name: &str, period_number: Option<i32>) -> String {
    match period_number {
        None => format!("Loan payment: {loan_name} — Principal paydown"),
        Some(0) => format!("Loan payment: {loan_name} — Stub interest"),
        Some(n) => format!("Loan payment: {loan_name} — Period {n}"),
    }
}

/// Accounts and split needed to construct balanced payment journal lines.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PaymentJournalLinesInput {
    pub direction: LoanDirection,
    pub period_number: Option<i32>,
    pub split: PaymentSplit,
    pub liability_account_id: Uuid,
    pub interest_account_id: Uuid,
    /// Cash/bank/card GL account of the feed the bank row came from.
    pub source_cash_account_id: Uuid,
    pub escrow_account_id: Option<Uuid>,
}

/// Builds balanced journal lines for a loan payment (zero lines dropped) and
/// mirrors them via [`orient_lines`] for `LoanDirection::Lent`.
pub fn build_payment_journal_lines(input: PaymentJournalLinesInput) -> Result<Vec<JournalLine>, LoanError> {
    let s = input.split;
    let mut lines = Vec::with_capacity(4);

    match input.period_number {
        None => {
            lines.push(JournalLine {
                account_id: input.liability_account_id,
                side: Side::Debit,
                amount: s.extra_principal_minor,
                memo: Some("Principal paydown".to_owned()),
            });
            lines.push(JournalLine {
                account_id: input.source_cash_account_id,
                side: Side::Credit,
                amount: s.total_minor,
                memo: Some("Cash disbursement".to_owned()),
            });
        }
        Some(0) => {
            if s.interest_minor.is_positive() {
                lines.push(JournalLine {
                    account_id: input.interest_account_id,
                    side: Side::Debit,
                    amount: s.interest_minor,
                    memo: Some("Prepaid interest at closing".to_owned()),
                });
            }
            let total_principal = s.principal_minor + s.extra_principal_minor;
            if total_principal.is_positive() {
                lines.push(JournalLine {
                    account_id: input.liability_account_id,
                    side: Side::Debit,
                    amount: total_principal,
                    memo: Some("Principal repayment".to_owned()),
                });
            }
            if s.total_minor.is_positive() {
                lines.push(JournalLine {
                    account_id: input.source_cash_account_id,
                    side: Side::Credit,
                    amount: s.total_minor,
                    memo: Some("Cash disbursement".to_owned()),
                });
            }
        }
        Some(_) => {
            if s.interest_minor.is_positive() {
                lines.push(JournalLine {
                    account_id: input.interest_account_id,
                    side: Side::Debit,
                    amount: s.interest_minor,
                    memo: Some("Interest expense".to_owned()),
                });
            }
            let total_principal = s.principal_minor + s.extra_principal_minor;
            if total_principal.is_positive() {
                lines.push(JournalLine {
                    account_id: input.liability_account_id,
                    side: Side::Debit,
                    amount: total_principal,
                    memo: Some("Principal repayment".to_owned()),
                });
            }
            if s.escrow_minor.is_positive() {
                let escrow_acct = input.escrow_account_id.ok_or_else(|| {
                    LoanError::new(
                        "escrow_account_required",
                        "escrow_account_id is required to book an escrow deposit",
                    )
                })?;
                lines.push(JournalLine {
                    account_id: escrow_acct,
                    side: Side::Debit,
                    amount: s.escrow_minor,
                    memo: Some("Escrow deposit".to_owned()),
                });
            }
            if s.total_minor.is_positive() {
                lines.push(JournalLine {
                    account_id: input.source_cash_account_id,
                    side: Side::Credit,
                    amount: s.total_minor,
                    memo: Some("Cash disbursement".to_owned()),
                });
            }
        }
    }

    Ok(orient_lines(input.direction, lines))
}

/// Inputs to [`recast_schedule`].
#[derive(Debug, Clone)]
pub struct RecastInput<'a> {
    pub principal_minor: Cents,
    pub annual_rate_millipercent: i32,
    pub day_count_convention: DayCountConvention,
    pub interest_only_months: i32,
    /// Level periodic P&I payment (`loan.payment_minor`).
    pub level_payment_minor: Cents,
    /// All existing schedule periods for the loan (may include negative deferral
    /// periods and period 0; only `period_number >= 1` are eligible for recast).
    pub schedule_periods: &'a [SchedulePeriod],
    /// All active payments on the loan (both scheduled and principal-only).
    pub active_payments: &'a [RecordedPaymentRef],
}

/// Result of [`recast_schedule`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecastOutput {
    /// Updated `period_number >= 1` periods that changed from their previous values.
    pub updated_periods: Vec<SchedulePeriod>,
    /// All `period_number >= 1` periods after recast, ordered by `period_number` ascending.
    pub all_regular_periods: Vec<SchedulePeriod>,
}

fn div_round_half_up_u128(numerator: u128, denominator: u128) -> Result<Cents, LoanError> {
    debug_assert!(denominator > 0);
    let q = numerator / denominator;
    let r = numerator % denominator;
    let rounded = if r.saturating_mul(2) >= denominator { q + 1 } else { q };
    i64::try_from(rounded)
        .map(Cents)
        .map_err(|_| LoanError::new("amount_overflow", "calculated amount exceeds Cents range"))
}

fn take_before(pending: &[(NaiveDate, Cents)], cursor: &mut usize, date: NaiveDate) -> Cents {
    let mut taken = Cents::ZERO;
    while *cursor < pending.len() && pending[*cursor].0 < date {
        taken += pending[*cursor].1;
        *cursor += 1;
    }
    taken
}

fn recast_interest_cents(
    balance: Cents,
    annual_rate_millipercent: i32,
    convention: DayCountConvention,
    start: NaiveDate,
    finish: NaiveDate,
    pending_from_cursor: &[(NaiveDate, Cents)],
) -> Result<Cents, LoanError> {
    if balance.0 <= 0 {
        return Ok(Cents::ZERO);
    }
    let bps = annual_rate_millipercent as u128;

    match convention {
        DayCountConvention::Thirty360 => {
            let num = (balance.0 as u128)
                .checked_mul(bps)
                .ok_or_else(|| LoanError::new("amount_overflow", "recast interest overflow"))?;
            div_round_half_up_u128(num, THIRTY_360_DENOM)
        }
        DayCountConvention::Actual365 | DayCountConvention::Actual360 => {
            let denom = if convention == DayCountConvention::Actual360 {
                ACTUAL_360_DENOM
            } else {
                ACTUAL_365_DENOM
            };
            let mut balance_days: u128 = 0;
            let mut day = start;
            let mut bal = balance.0;

            for &(date, amount) in pending_from_cursor {
                if date >= finish {
                    break;
                }
                let seg_days = (date - day).num_days();
                if seg_days > 0 && bal > 0 {
                    balance_days = balance_days
                        .checked_add((bal as u128) * (seg_days as u128))
                        .ok_or_else(|| LoanError::new("amount_overflow", "recast balance_days overflow"))?;
                }
                bal -= amount.0;
                day = date;
            }
            let tail_days = (finish - day).num_days();
            if tail_days > 0 && bal > 0 {
                balance_days = balance_days
                    .checked_add((bal as u128) * (tail_days as u128))
                    .ok_or_else(|| LoanError::new("amount_overflow", "recast balance_days overflow"))?;
            }

            let num = balance_days
                .checked_mul(bps)
                .ok_or_else(|| LoanError::new("amount_overflow", "recast interest overflow"))?;
            div_round_half_up_u128(num, denom)
        }
    }
}

/// Rebuilds unpaid regular schedule periods (`period_number >= 1`) from the
/// balance actually owed after recorded payments and principal paydowns.
///
/// Rules:
/// - Paid periods are history and left untouched; their recorded `principal_minor`
///   carries the balance forward.
/// - Extra principal (from principal-only paydowns or regular overpayments)
///   reduces the balance from its `payment_date`.
/// - Actual-day loans (`actual_360`, `actual_365`) accrue interest day-by-day
///   across paydowns inside the period; `thirty_360` loans charge the month on
///   the balance at its start, so a paydown inside the month counts from the
///   next period.
/// - Interest-only periods stay interest-only; amortizing periods keep the level
///   payment with more going to principal; the final period absorbs what is left;
///   once the balance reaches zero, later periods expect nothing.
pub fn recast_schedule(input: RecastInput<'_>) -> Result<RecastOutput, LoanError> {
    let mut regular: Vec<SchedulePeriod> = input
        .schedule_periods
        .iter()
        .filter(|sp| sp.period_number >= 1)
        .cloned()
        .collect();
    regular.sort_by_key(|sp| sp.period_number);

    if regular.is_empty() {
        return Ok(RecastOutput {
            updated_periods: Vec::new(),
            all_regular_periods: Vec::new(),
        });
    }

    let deferral_end = input
        .schedule_periods
        .iter()
        .filter(|sp| sp.period_number < 0)
        .max_by_key(|sp| sp.period_number);

    let first_start = match deferral_end {
        Some(dp) => dp.due_date,
        None => sub_months(regular[0].due_date, 1)?,
    };

    // Start from the true pre-period-1 balance (post-deferral ending balance if
    // deferral periods exist, else the loan's principal_minor) so recast is
    // strictly idempotent even when a paydown is dated before `first_start` and
    // later voided.
    let initial_balance = deferral_end
        .map(|dp| dp.ending_balance_minor)
        .unwrap_or(input.principal_minor);

    let scheduled_paid: HashMap<i32, &RecordedPaymentRef> = input
        .active_payments
        .iter()
        .filter_map(|p| p.period_number.map(|pn| (pn, p)))
        .collect();

    let mut pending_paydowns: Vec<(NaiveDate, Cents)> = input
        .active_payments
        .iter()
        .filter(|p| p.extra_principal_minor.is_positive())
        .map(|p| (p.payment_date, p.extra_principal_minor))
        .collect();
    pending_paydowns.sort_by_key(|(date, _)| *date);

    let last_number = regular.last().expect("non-empty").period_number;
    let level = input.level_payment_minor;

    let mut cursor = 0usize;
    let mut start = first_start;
    let mut balance = initial_balance - take_before(&pending_paydowns, &mut cursor, start);

    let mut updated_periods = Vec::new();
    let mut all_regular_periods = Vec::with_capacity(regular.len());

    for sp in regular {
        let finish = sp.due_date;

        if let Some(paid) = scheduled_paid.get(&sp.period_number) {
            balance -= take_before(&pending_paydowns, &mut cursor, finish) + paid.principal_minor;
            start = finish;
            all_regular_periods.push(sp);
            continue;
        }

        let beginning = balance;
        let interest = recast_interest_cents(
            balance,
            input.annual_rate_millipercent,
            input.day_count_convention,
            start,
            finish,
            &pending_paydowns[cursor..],
        )?;
        let after_paydowns = balance - take_before(&pending_paydowns, &mut cursor, finish);

        let principal = if after_paydowns.0 <= 0 {
            Cents::ZERO
        } else if sp.period_number == last_number {
            after_paydowns
        } else if sp.period_number <= input.interest_only_months {
            Cents::ZERO
        } else {
            let raw = level - interest;
            Cents(raw.0.clamp(0, after_paydowns.0))
        };

        let next = SchedulePeriod {
            period_number: sp.period_number,
            due_date: sp.due_date,
            beginning_balance_minor: Cents(beginning.0.max(0)),
            interest_minor: interest,
            principal_minor: principal,
            payment_minor: interest + principal,
            ending_balance_minor: Cents((after_paydowns - principal).0.max(0)),
        };

        if next != sp {
            updated_periods.push(next.clone());
        }
        all_regular_periods.push(next);

        balance = after_paydowns - principal;
        start = finish;
    }

    Ok(RecastOutput {
        updated_periods,
        all_regular_periods,
    })
}

/// Inputs to [`find_auto_match_period`].
#[derive(Debug, Clone, Copy)]
pub struct AutoMatchInput<'a> {
    pub direction: LoanDirection,
    pub interest_only_months: i32,
    pub base_monthly_escrow: Option<Cents>,
    pub escrow_changes: &'a [EscrowChangePoint],
    pub schedule_periods: &'a [SchedulePeriod],
    pub paid_period_numbers: &'a HashSet<i32>,
    pub posted_on: NaiveDate,
    pub bank_amount_cents: Cents,
}

/// Finds the oldest unpaid schedule period that ties **to the cent** to a
/// pending bank transaction within `[-45, +365]` days of the period's due date.
///
/// Returns `None` if direction mismatches, no unpaid period lies in the date
/// window, or the amount does not tie out exactly.
pub fn find_auto_match_period(input: AutoMatchInput<'_>) -> Option<i32> {
    if !is_valid_payment_direction(input.direction, input.bank_amount_cents) {
        return None;
    }

    let abs_amount = input.bank_amount_cents.abs();
    if !abs_amount.is_positive() {
        return None;
    }

    let mut best: Option<&SchedulePeriod> = None;

    for sp in input.schedule_periods {
        if input.paid_period_numbers.contains(&sp.period_number) {
            continue;
        }
        if !sp.payment_minor.is_positive() {
            continue;
        }
        let days_late = (input.posted_on - sp.due_date).num_days();
        if !(-AUTO_MATCH_EARLY_WINDOW_DAYS..=AUTO_MATCH_LATE_WINDOW_DAYS).contains(&days_late) {
            continue;
        }

        let expected = expected_period_total_with_escrow(sp, input.base_monthly_escrow, input.escrow_changes);
        if expected != abs_amount {
            continue;
        }

        // Confirm through the canonical split rule that this is strictly exact.
        let escrow = expected - sp.payment_minor;
        let Ok(split) = compute_payment_split(PaymentSplitInput {
            amount_minor: abs_amount,
            period: Some(sp),
            interest_only_months: input.interest_only_months,
            escrow_minor: escrow,
        }) else {
            continue;
        };
        if !split.exact {
            continue;
        }

        if best.is_none_or(|b| sp.period_number < b.period_number) {
            best = Some(sp);
        }
    }

    best.map(|sp| sp.period_number)
}

/// Computes the agent/UI summary for a loan using real active payments and
/// escrow change history.
pub fn compute_loan_summary_with_escrow(
    principal_minor: Cents,
    base_monthly_escrow: Option<Cents>,
    escrow_changes: &[EscrowChangePoint],
    periods: &[SchedulePeriod],
    active_payments: &[RecordedPaymentRef],
    as_of: NaiveDate,
) -> LoanSummary {
    let paid_period_numbers: HashSet<i32> = active_payments.iter().filter_map(|p| p.period_number).collect();

    let paid_principal_total: Cents = active_payments
        .iter()
        .map(|p| p.principal_minor + p.extra_principal_minor)
        .sum();

    let last_payment = active_payments
        .iter()
        .filter_map(|p| {
            p.period_number.map(|pn| LastPaymentSummary {
                period_number: pn,
                payment_date: p.payment_date,
                total_minor: p.total_minor,
            })
        })
        .max_by_key(|lp| lp.period_number);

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
            due_unpaid_minor += expected_period_total_with_escrow(sp, base_monthly_escrow, escrow_changes);
        }
    }

    let next_unpaid = unpaid.first().map(|sp| NextUnpaidPeriod {
        period_number: sp.period_number,
        due_date: sp.due_date,
        expected_total_minor: expected_period_total_with_escrow(sp, base_monthly_escrow, escrow_changes),
    });

    let has_escrow = base_monthly_escrow.is_some_and(Cents::is_positive) || !escrow_changes.is_empty();
    let current_monthly_escrow = if has_escrow {
        resolve_escrow_for_date(base_monthly_escrow, escrow_changes, as_of)
    } else {
        Cents::ZERO
    };

    LoanSummary {
        periods_total: sorted.len(),
        periods_paid: paid_period_numbers.len(),
        periods_due_unpaid,
        due_unpaid_minor,
        next_unpaid,
        last_payment,
        monthly_escrow_minor: current_monthly_escrow,
        remaining_balance_minor: principal_minor - paid_principal_total,
    }
}

/// Computes unpaid schedule periods due on or before `until` (default `as_of + 31 days`),
/// using escrow history as of each period's due date.
pub fn compute_unpaid_periods_with_escrow(
    base_monthly_escrow: Option<Cents>,
    escrow_changes: &[EscrowChangePoint],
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
            let expected = expected_period_total_with_escrow(sp, base_monthly_escrow, escrow_changes);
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

/// Computes the remaining balance of a loan given its principal and active payments.
pub fn remaining_balance_minor(principal_minor: Cents, active_payments: &[RecordedPaymentRef]) -> Cents {
    let paid_principal: Cents = active_payments
        .iter()
        .map(|p| p.principal_minor + p.extra_principal_minor)
        .sum();
    principal_minor - paid_principal
}

/// Validates a loan payment note (optional, <= 5000 chars).
pub fn validate_payment_notes(notes: Option<&str>) -> Result<(), LoanError> {
    if let Some(n) = notes
        && n.chars().count() > MAX_NOTES_CHARS
    {
        return Err(LoanError::new(
            "invalid_notes",
            format!("notes must be at most {MAX_NOTES_CHARS} characters"),
        ));
    }
    Ok(())
}

/// Helper re-export so callers have all schedule & payment math from one place.
pub fn generate_baseline_schedule(terms: &loan::LoanTerms) -> Result<loan::GeneratedSchedule, LoanError> {
    loan::generate_schedule(terms)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::loan::LoanTerms;
    use proptest::prelude::*;

    fn d(y: i32, m: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, day).unwrap()
    }

    // ── Commercial Note fixture (spec/services/books/loans/principal_paydown_spec.rb)

    fn commercial_io_terms() -> LoanTerms {
        LoanTerms {
            name: "Commercial Note A".into(),
            lender_name: Some("Commercial Bank".into()),
            direction: LoanDirection::Borrowed,
            day_count_convention: DayCountConvention::Actual360,
            principal_minor: Cents(250_000_000),
            annual_rate_millipercent: 6_080,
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

    fn paydown_ref(amount: i64, date: NaiveDate) -> RecordedPaymentRef {
        RecordedPaymentRef {
            period_number: None,
            payment_date: date,
            interest_minor: Cents::ZERO,
            principal_minor: Cents::ZERO,
            extra_principal_minor: Cents(amount),
            escrow_minor: Cents::ZERO,
            total_minor: Cents(amount),
            escrow_change_id: None,
        }
    }

    fn monthly_paydowns_through_june() -> Vec<RecordedPaymentRef> {
        vec![
            paydown_ref(2_500_000, d(2026, 1, 5)),
            paydown_ref(2_475_000, d(2026, 2, 5)),
            paydown_ref(2_450_250, d(2026, 3, 6)),
            paydown_ref(2_425_748, d(2026, 4, 6)),
            paydown_ref(2_401_490, d(2026, 5, 1)),
            paydown_ref(2_377_475, d(2026, 6, 3)),
        ]
    }

    #[test]
    fn daily_accrual_recast_matches_rails_principal_paydown_spec_to_the_cent() {
        let terms = commercial_io_terms();
        let sched = loan::generate_schedule(&terms).unwrap();
        let paydowns = monthly_paydowns_through_june();

        let recast = recast_schedule(RecastInput {
            principal_minor: terms.principal_minor,
            annual_rate_millipercent: terms.annual_rate_millipercent,
            day_count_convention: terms.day_count_convention,
            interest_only_months: terms.interest_only_months,
            level_payment_minor: sched.payment_minor,
            schedule_periods: &sched.periods,
            active_payments: &paydowns,
        })
        .unwrap();

        let by_num: HashMap<i32, &SchedulePeriod> = recast
            .all_regular_periods
            .iter()
            .map(|p| (p.period_number, p))
            .collect();

        // Period 6 (due Apr 1 = March interest): 5 days at 2,450,250.00, 26 days at 2,425,747.50
        let p6 = by_num[&6];
        assert_eq!(p6.interest_minor, Cents(1_272_083));
        assert_eq!(p6.payment_minor, Cents(1_272_083));
        assert_eq!(p6.principal_minor, Cents::ZERO);
        assert_eq!(p6.beginning_balance_minor, Cents(245_025_000));
        assert_eq!(p6.ending_balance_minor, Cents(242_574_750));

        // Period 8 (due Jun 1 = May interest): paydown dated May 1 counts for all 31 days.
        let p8 = by_num[&8];
        assert_eq!(p8.interest_minor, Cents(1_244_740));

        // Period 9 (due Jul 1 = June interest): 2 days at 2,377,475.12, 28 days at 2,353,700.37
        let p9 = by_num[&9];
        assert_eq!(p9.beginning_balance_minor, Cents(237_747_512));
        assert_eq!(p9.interest_minor, Cents(1_193_345));

        assert_eq!(
            remaining_balance_minor(terms.principal_minor, &paydowns),
            Cents(235_370_037)
        );
    }

    #[test]
    fn interest_only_two_percent_tolerance_and_overpayment_match_rails_spec() {
        let terms = commercial_io_terms();
        let sched = loan::generate_schedule(&terms).unwrap();
        let paydowns = monthly_paydowns_through_june();
        let recast = recast_schedule(RecastInput {
            principal_minor: terms.principal_minor,
            annual_rate_millipercent: terms.annual_rate_millipercent,
            day_count_convention: terms.day_count_convention,
            interest_only_months: terms.interest_only_months,
            level_payment_minor: sched.payment_minor,
            schedule_periods: &sched.periods,
            active_payments: &paydowns,
        })
        .unwrap();

        let p6 = recast
            .all_regular_periods
            .iter()
            .find(|p| p.period_number == 6)
            .unwrap();
        let p8 = recast
            .all_regular_periods
            .iter()
            .find(|p| p.period_number == 8)
            .unwrap();

        // Exact match on March interest ($12,720.83)
        let exact = compute_payment_split(PaymentSplitInput {
            amount_minor: Cents(1_272_083),
            period: Some(p6),
            interest_only_months: 36,
            escrow_minor: Cents::ZERO,
        })
        .unwrap();
        assert!(exact.exact);
        assert_eq!(exact.interest_minor, Cents(1_272_083));
        assert_eq!(exact.principal_minor, Cents::ZERO);
        assert_eq!(exact.extra_principal_minor, Cents::ZERO);

        // 1 cent over scheduled May interest ($12,447.41 vs $12,447.40) -> booked entirely as interest, not exact.
        let one_cent_over = compute_payment_split(PaymentSplitInput {
            amount_minor: Cents(1_244_741),
            period: Some(p8),
            interest_only_months: 36,
            escrow_minor: Cents::ZERO,
        })
        .unwrap();
        assert!(!one_cent_over.exact);
        assert_eq!(one_cent_over.interest_minor, Cents(1_244_741));
        assert_eq!(one_cent_over.principal_minor, Cents::ZERO);
        assert_eq!(one_cent_over.extra_principal_minor, Cents::ZERO);

        // Slightly under scheduled May interest (within 2%) -> also absorbed as interest.
        let slightly_under = compute_payment_split(PaymentSplitInput {
            amount_minor: Cents(1_244_700),
            period: Some(p8),
            interest_only_months: 36,
            escrow_minor: Cents::ZERO,
        })
        .unwrap();
        assert!(!slightly_under.exact);
        assert_eq!(slightly_under.interest_minor, Cents(1_244_700));
        assert_eq!(slightly_under.principal_minor, Cents::ZERO);

        // Well under (> 2% below interest) -> short_payment.
        let way_under = compute_payment_split(PaymentSplitInput {
            amount_minor: Cents(1_000_000),
            period: Some(p8),
            interest_only_months: 36,
            escrow_minor: Cents::ZERO,
        })
        .unwrap_err();
        assert_eq!(way_under.code, "short_payment");

        // Well above interest (+$20,000) -> scheduled interest + $20,000 extra principal.
        let big_over = compute_payment_split(PaymentSplitInput {
            amount_minor: Cents(1_272_083 + 2_000_000),
            period: Some(p6),
            interest_only_months: 36,
            escrow_minor: Cents::ZERO,
        })
        .unwrap();
        assert!(!big_over.exact);
        assert_eq!(big_over.interest_minor, Cents(1_272_083));
        assert_eq!(big_over.extra_principal_minor, Cents(2_000_000));
    }

    #[test]
    fn recast_leaves_paid_periods_untouched_and_restores_on_void_and_keeps_post_io_level_payment() {
        let terms = commercial_io_terms();
        let sched = loan::generate_schedule(&terms).unwrap();

        // Period 4 already paid.
        let p4_orig = sched.periods.iter().find(|p| p.period_number == 4).unwrap().clone();
        let paid_p4 = RecordedPaymentRef {
            period_number: Some(4),
            payment_date: d(2026, 2, 13),
            interest_minor: p4_orig.interest_minor,
            principal_minor: p4_orig.principal_minor,
            extra_principal_minor: Cents::ZERO,
            escrow_minor: Cents::ZERO,
            total_minor: p4_orig.payment_minor,
            escrow_change_id: None,
        };
        let paydown_jan20 = paydown_ref(2_500_000, d(2026, 1, 20));

        let recast = recast_schedule(RecastInput {
            principal_minor: terms.principal_minor,
            annual_rate_millipercent: terms.annual_rate_millipercent,
            day_count_convention: terms.day_count_convention,
            interest_only_months: terms.interest_only_months,
            level_payment_minor: sched.payment_minor,
            schedule_periods: &sched.periods,
            active_payments: &[paid_p4, paydown_jan20],
        })
        .unwrap();

        let p4_after = recast
            .all_regular_periods
            .iter()
            .find(|p| p.period_number == 4)
            .unwrap();
        let p5_after = recast
            .all_regular_periods
            .iter()
            .find(|p| p.period_number == 5)
            .unwrap();
        assert_eq!(p4_after, &p4_orig);
        assert_eq!(p5_after.beginning_balance_minor, Cents(247_500_000));

        // Voiding paydown restores period 6 interest.
        let p6_orig = sched
            .periods
            .iter()
            .find(|p| p.period_number == 6)
            .unwrap()
            .interest_minor;
        let with_march_paydown = recast_schedule(RecastInput {
            principal_minor: terms.principal_minor,
            annual_rate_millipercent: terms.annual_rate_millipercent,
            day_count_convention: terms.day_count_convention,
            interest_only_months: terms.interest_only_months,
            level_payment_minor: sched.payment_minor,
            schedule_periods: &sched.periods,
            active_payments: &[paydown_ref(2_450_250, d(2026, 3, 6))],
        })
        .unwrap();
        assert!(
            with_march_paydown
                .all_regular_periods
                .iter()
                .find(|p| p.period_number == 6)
                .unwrap()
                .interest_minor
                < p6_orig
        );
        let restored = recast_schedule(RecastInput {
            principal_minor: terms.principal_minor,
            annual_rate_millipercent: terms.annual_rate_millipercent,
            day_count_convention: terms.day_count_convention,
            interest_only_months: terms.interest_only_months,
            level_payment_minor: sched.payment_minor,
            schedule_periods: &with_march_paydown.all_regular_periods,
            active_payments: &[],
        })
        .unwrap();
        assert_eq!(
            restored
                .all_regular_periods
                .iter()
                .find(|p| p.period_number == 6)
                .unwrap()
                .interest_minor,
            p6_orig
        );

        // Post-IO level payment kept; savings go to principal; period 120 ends at 0;
        // sum(principal) == 247_500_000.
        let after_single = recast_schedule(RecastInput {
            principal_minor: terms.principal_minor,
            annual_rate_millipercent: terms.annual_rate_millipercent,
            day_count_convention: terms.day_count_convention,
            interest_only_months: terms.interest_only_months,
            level_payment_minor: sched.payment_minor,
            schedule_periods: &sched.periods,
            active_payments: &[paydown_ref(2_500_000, d(2026, 1, 5))],
        })
        .unwrap();
        let p37 = after_single
            .all_regular_periods
            .iter()
            .find(|p| p.period_number == 37)
            .unwrap();
        assert_eq!(p37.payment_minor, sched.payment_minor);
        assert_eq!(p37.principal_minor, sched.payment_minor - p37.interest_minor);
        let p120 = after_single
            .all_regular_periods
            .iter()
            .find(|p| p.period_number == 120)
            .unwrap();
        assert_eq!(p120.ending_balance_minor, Cents::ZERO);
        let total_prin: Cents = after_single.all_regular_periods.iter().map(|p| p.principal_minor).sum();
        assert_eq!(total_prin, Cents(247_500_000));
    }

    #[test]
    fn thirty_360_paydown_counts_from_next_period_and_zero_after_payoff() {
        let terms = LoanTerms {
            name: "30/360 Term Loan".into(),
            lender_name: None,
            direction: LoanDirection::Borrowed,
            day_count_convention: DayCountConvention::Thirty360,
            principal_minor: Cents(1_000_000), // $10,000
            annual_rate_millipercent: 6_000,   // 6% -> $50/month on $10,000
            term_months: Some(12),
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
        };
        let sched = loan::generate_schedule(&terms).unwrap();

        // Mid-month paydown on Jan 15 ($5,000) during period 1 (Jan 1..Feb 1):
        // 30/360 charges period 1 on $10,000 ($50.00), then period 2 starts on lower balance!
        let mid_recast = recast_schedule(RecastInput {
            principal_minor: terms.principal_minor,
            annual_rate_millipercent: terms.annual_rate_millipercent,
            day_count_convention: terms.day_count_convention,
            interest_only_months: 0,
            level_payment_minor: sched.payment_minor,
            schedule_periods: &sched.periods,
            active_payments: &[paydown_ref(500_000, d(2026, 1, 15))],
        })
        .unwrap();
        let p1 = &mid_recast.all_regular_periods[0];
        let p2 = &mid_recast.all_regular_periods[1];
        assert_eq!(p1.interest_minor, Cents(5_000)); // full month on $10,000
        assert!(p2.beginning_balance_minor < Cents(500_000));
        // Final months after payoff expect 0!
        let last = mid_recast.all_regular_periods.last().unwrap();
        assert_eq!(last.payment_minor, Cents::ZERO);
        assert_eq!(last.interest_minor, Cents::ZERO);
        assert_eq!(last.principal_minor, Cents::ZERO);
        assert_eq!(last.ending_balance_minor, Cents::ZERO);
        // Total principal across regular periods == remaining $5,000.
        let total_prin: Cents = mid_recast.all_regular_periods.iter().map(|p| p.principal_minor).sum();
        assert_eq!(total_prin, Cents(500_000));
    }

    #[test]
    fn underpayment_and_overpayment_and_short_payment_splits() {
        let sp = SchedulePeriod {
            period_number: 1,
            due_date: d(2026, 2, 1),
            beginning_balance_minor: Cents(10_000_000),
            payment_minor: Cents(195_661),
            interest_minor: Cents(54_167),
            principal_minor: Cents(141_494),
            ending_balance_minor: Cents(9_858_506),
        };

        // Overpayment by $100 -> extra_principal = 10_000
        let over = compute_payment_split(PaymentSplitInput {
            amount_minor: Cents(195_661 + 10_000),
            period: Some(&sp),
            interest_only_months: 0,
            escrow_minor: Cents::ZERO,
        })
        .unwrap();
        assert!(!over.exact);
        assert_eq!(over.interest_minor, Cents(54_167));
        assert_eq!(over.principal_minor, Cents(141_494));
        assert_eq!(over.extra_principal_minor, Cents(10_000));

        // Underpayment by $1 -> all remaining goes to principal, extra = 0
        let under = compute_payment_split(PaymentSplitInput {
            amount_minor: Cents(195_561),
            period: Some(&sp),
            interest_only_months: 0,
            escrow_minor: Cents::ZERO,
        })
        .unwrap();
        assert!(!under.exact);
        assert_eq!(under.interest_minor, Cents(54_167));
        assert_eq!(under.principal_minor, Cents(141_394));
        assert_eq!(under.extra_principal_minor, Cents::ZERO);

        // Short payment: cannot cover interest + escrow
        let short = compute_payment_split(PaymentSplitInput {
            amount_minor: Cents(60_000),
            period: Some(&sp),
            interest_only_months: 0,
            escrow_minor: Cents(20_000),
        })
        .unwrap_err();
        assert_eq!(short.code, "short_payment");
    }

    // ── Amortizing mortgage fixture (spec/services/books/loans/auto_match_payments_spec.rb)

    #[test]
    fn auto_match_tie_windows_escrow_history_and_oldest_unpaid_match_rails_spec() {
        let periods = vec![
            SchedulePeriod {
                period_number: 17,
                due_date: d(2026, 5, 1),
                beginning_balance_minor: Cents(1_091_858),
                payment_minor: Cents(94_860),
                interest_minor: Cents(3_002),
                principal_minor: Cents(91_858),
                ending_balance_minor: Cents(1_000_000),
            },
            SchedulePeriod {
                period_number: 18,
                due_date: d(2026, 6, 1),
                beginning_balance_minor: Cents(1_000_000),
                payment_minor: Cents(94_860),
                interest_minor: Cents(2_753),
                principal_minor: Cents(92_107),
                ending_balance_minor: Cents(907_893),
            },
        ];
        let base_escrow = Some(Cents(24_691));
        let empty_paid = HashSet::new();

        // Exact tie on period 17 ($948.60 + $246.91 = $1,195.51)
        assert_eq!(
            find_auto_match_period(AutoMatchInput {
                direction: LoanDirection::Borrowed,
                interest_only_months: 0,
                base_monthly_escrow: base_escrow,
                escrow_changes: &[],
                schedule_periods: &periods,
                paid_period_numbers: &empty_paid,
                posted_on: d(2026, 5, 5),
                bank_amount_cents: Cents(-119_551),
            }),
            Some(17)
        );

        // Mid-schedule escrow analysis effective 2026-06-01 ($322.04 -> $1,270.64) matches period 18.
        let change = EscrowChangePoint {
            id: Uuid::now_v7(),
            effective_date: d(2026, 6, 1),
            monthly_escrow_minor: Cents(32_204),
        };
        assert_eq!(
            find_auto_match_period(AutoMatchInput {
                direction: LoanDirection::Borrowed,
                interest_only_months: 0,
                base_monthly_escrow: base_escrow,
                escrow_changes: &[change],
                schedule_periods: &periods,
                paid_period_numbers: &empty_paid,
                posted_on: d(2026, 6, 5),
                bank_amount_cents: Cents(-127_064),
            }),
            Some(18)
        );

        // Without escrow change, $1,270.64 does NOT match.
        assert_eq!(
            find_auto_match_period(AutoMatchInput {
                direction: LoanDirection::Borrowed,
                interest_only_months: 0,
                base_monthly_escrow: base_escrow,
                escrow_changes: &[],
                schedule_periods: &periods,
                paid_period_numbers: &empty_paid,
                posted_on: d(2026, 6, 5),
                bank_amount_cents: Cents(-127_064),
            }),
            None
        );

        // Oldest unpaid period wins on late catchup (Aug 7 -> period 17, then period 18).
        assert_eq!(
            find_auto_match_period(AutoMatchInput {
                direction: LoanDirection::Borrowed,
                interest_only_months: 0,
                base_monthly_escrow: base_escrow,
                escrow_changes: &[],
                schedule_periods: &periods,
                paid_period_numbers: &empty_paid,
                posted_on: d(2026, 8, 7),
                bank_amount_cents: Cents(-119_551),
            }),
            Some(17)
        );

        // Exact window boundaries for period 17 (due 2026-05-01):
        // -45 days = 2026-03-17 (included), -46 days = 2026-03-16 (excluded)
        // +365 days = 2027-05-01 (included), +366 days = 2027-05-02 (excluded for p17; p18 still in range until 2027-06-01)
        let only_p17 = &periods[..1];
        assert_eq!(
            find_auto_match_period(AutoMatchInput {
                direction: LoanDirection::Borrowed,
                interest_only_months: 0,
                base_monthly_escrow: base_escrow,
                escrow_changes: &[],
                schedule_periods: only_p17,
                paid_period_numbers: &empty_paid,
                posted_on: d(2026, 3, 17),
                bank_amount_cents: Cents(-119_551),
            }),
            Some(17)
        );
        assert_eq!(
            find_auto_match_period(AutoMatchInput {
                direction: LoanDirection::Borrowed,
                interest_only_months: 0,
                base_monthly_escrow: base_escrow,
                escrow_changes: &[],
                schedule_periods: only_p17,
                paid_period_numbers: &empty_paid,
                posted_on: d(2026, 3, 16),
                bank_amount_cents: Cents(-119_551),
            }),
            None
        );
        assert_eq!(
            find_auto_match_period(AutoMatchInput {
                direction: LoanDirection::Borrowed,
                interest_only_months: 0,
                base_monthly_escrow: base_escrow,
                escrow_changes: &[],
                schedule_periods: only_p17,
                paid_period_numbers: &empty_paid,
                posted_on: d(2027, 5, 1),
                bank_amount_cents: Cents(-119_551),
            }),
            Some(17)
        );
        assert_eq!(
            find_auto_match_period(AutoMatchInput {
                direction: LoanDirection::Borrowed,
                interest_only_months: 0,
                base_monthly_escrow: base_escrow,
                escrow_changes: &[],
                schedule_periods: only_p17,
                paid_period_numbers: &empty_paid,
                posted_on: d(2027, 5, 2),
                bank_amount_cents: Cents(-119_551),
            }),
            None
        );

        // Deposit (positive amount) never matches a borrowed loan.
        assert_eq!(
            find_auto_match_period(AutoMatchInput {
                direction: LoanDirection::Borrowed,
                interest_only_months: 0,
                base_monthly_escrow: base_escrow,
                escrow_changes: &[],
                schedule_periods: &periods,
                paid_period_numbers: &empty_paid,
                posted_on: d(2026, 5, 5),
                bank_amount_cents: Cents(119_551),
            }),
            None
        );
    }

    #[test]
    fn payment_journal_lines_drop_zeros_and_mirror_lent_loans() {
        let liab = Uuid::now_v7();
        let interest = Uuid::now_v7();
        let cash = Uuid::now_v7();
        let escrow = Uuid::now_v7();

        // Regular borrowed with escrow -> 4 lines
        let lines = build_payment_journal_lines(PaymentJournalLinesInput {
            direction: LoanDirection::Borrowed,
            period_number: Some(17),
            split: PaymentSplit {
                total_minor: Cents(119_551),
                interest_minor: Cents(3_002),
                principal_minor: Cents(91_858),
                extra_principal_minor: Cents::ZERO,
                escrow_minor: Cents(24_691),
                exact: true,
            },
            liability_account_id: liab,
            interest_account_id: interest,
            source_cash_account_id: cash,
            escrow_account_id: Some(escrow),
        })
        .unwrap();
        assert_eq!(lines.len(), 4);
        assert_eq!(lines[0].side, Side::Debit);
        assert_eq!(lines[0].amount, Cents(3_002));
        assert_eq!(lines[3].side, Side::Credit);
        assert_eq!(lines[3].amount, Cents(119_551));

        // Interest-only -> 2 lines (no zero principal line)
        let io_lines = build_payment_journal_lines(PaymentJournalLinesInput {
            direction: LoanDirection::Borrowed,
            period_number: Some(8),
            split: PaymentSplit {
                total_minor: Cents(1_244_741),
                interest_minor: Cents(1_244_741),
                principal_minor: Cents::ZERO,
                extra_principal_minor: Cents::ZERO,
                escrow_minor: Cents::ZERO,
                exact: false,
            },
            liability_account_id: liab,
            interest_account_id: interest,
            source_cash_account_id: cash,
            escrow_account_id: None,
        })
        .unwrap();
        assert_eq!(io_lines.len(), 2);

        // Lent loan mirrors debits/credits and rewrites memos
        let lent_lines = build_payment_journal_lines(PaymentJournalLinesInput {
            direction: LoanDirection::Lent,
            period_number: Some(1),
            split: PaymentSplit {
                total_minor: Cents(119_018),
                interest_minor: Cents(38_939),
                principal_minor: Cents(80_079),
                extra_principal_minor: Cents::ZERO,
                escrow_minor: Cents::ZERO,
                exact: true,
            },
            liability_account_id: liab,
            interest_account_id: interest,
            source_cash_account_id: cash,
            escrow_account_id: None,
        })
        .unwrap();
        assert_eq!(lent_lines.len(), 3);
        assert_eq!(lent_lines[0].side, Side::Credit);
        assert_eq!(lent_lines[0].memo.as_deref(), Some("Interest income"));
        assert_eq!(lent_lines[1].side, Side::Credit);
        assert_eq!(lent_lines[1].memo.as_deref(), Some("Principal received"));
        assert_eq!(lent_lines[2].side, Side::Debit);
        assert_eq!(lent_lines[2].memo.as_deref(), Some("Cash received"));
    }

    #[test]
    fn escrow_change_relied_on_detects_direct_and_imported_payments() {
        let c1 = EscrowChangePoint {
            id: Uuid::now_v7(),
            effective_date: d(2026, 6, 1),
            monthly_escrow_minor: Cents(32_204),
        };
        let c2 = EscrowChangePoint {
            id: Uuid::now_v7(),
            effective_date: d(2026, 9, 1),
            monthly_escrow_minor: Cents(35_000),
        };
        let periods = vec![SchedulePeriod {
            period_number: 18,
            due_date: d(2026, 6, 1),
            beginning_balance_minor: Cents(1_000_000),
            payment_minor: Cents(94_860),
            interest_minor: Cents(2_753),
            principal_minor: Cents(92_107),
            ending_balance_minor: Cents(907_893),
        }];

        // Imported payment (no escrow_change_id stored, but escrow_minor > 0 on period 18 due 2026-06-01).
        let imported_payment = RecordedPaymentRef {
            period_number: Some(18),
            payment_date: d(2026, 6, 5),
            interest_minor: Cents(2_753),
            principal_minor: Cents(92_107),
            extra_principal_minor: Cents::ZERO,
            escrow_minor: Cents(32_204),
            total_minor: Cents(127_064),
            escrow_change_id: None,
        };
        assert!(is_escrow_change_relied_on(
            c1.id,
            Some(Cents(24_691)),
            &[c1, c2],
            &periods,
            &[imported_payment],
        ));
        assert!(!is_escrow_change_relied_on(
            c2.id,
            Some(Cents(24_691)),
            &[c1, c2],
            &periods,
            &[imported_payment],
        ));
    }

    proptest! {
        #[test]
        fn payment_split_always_balances_to_total_and_journal_lines_balance(
            interest in 0i64..500_000i64,
            scheduled_principal in 0i64..1_000_000i64,
            escrow in 0i64..200_000i64,
            delta in -100_000i64..500_000i64,
            is_io in any::<bool>(),
            is_lent in any::<bool>(),
        ) {
            let eff_escrow = if is_lent { 0 } else { escrow };
            let eff_sched_prin = if is_io { 0 } else { scheduled_principal };
            let total = interest + eff_sched_prin + eff_escrow + delta;
            prop_assume!(total > 0);
            let sp = SchedulePeriod {
                period_number: 1,
                due_date: d(2026, 2, 1),
                beginning_balance_minor: Cents(10_000_000),
                payment_minor: Cents(interest + eff_sched_prin),
                interest_minor: Cents(interest),
                principal_minor: Cents(eff_sched_prin),
                ending_balance_minor: Cents(10_000_000 - eff_sched_prin),
            };
            let res = compute_payment_split(PaymentSplitInput {
                amount_minor: Cents(total),
                period: Some(&sp),
                interest_only_months: if is_io { 12 } else { 0 },
                escrow_minor: Cents(eff_escrow),
            });
            if let Ok(split) = res {
                prop_assert_eq!(
                    split.interest_minor + split.principal_minor + split.extra_principal_minor + split.escrow_minor,
                    split.total_minor
                );
                prop_assert!(split.interest_minor.0 >= 0);
                prop_assert!(split.principal_minor.0 >= 0);
                prop_assert!(split.extra_principal_minor.0 >= 0);
                prop_assert!(split.escrow_minor.0 >= 0);

                let lines = build_payment_journal_lines(PaymentJournalLinesInput {
                    direction: if is_lent { LoanDirection::Lent } else { LoanDirection::Borrowed },
                    period_number: Some(1),
                    split,
                    liability_account_id: Uuid::now_v7(),
                    interest_account_id: Uuid::now_v7(),
                    source_cash_account_id: Uuid::now_v7(),
                    escrow_account_id: if eff_escrow > 0 { Some(Uuid::now_v7()) } else { None },
                }).unwrap();
                let debits: i64 = lines.iter().filter(|l| l.side == Side::Debit).map(|l| l.amount.0).sum();
                let credits: i64 = lines.iter().filter(|l| l.side == Side::Credit).map(|l| l.amount.0).sum();
                prop_assert_eq!(debits, credits);
                prop_assert!(lines.iter().all(|l| l.amount.is_positive()));
            }
        }

        #[test]
        fn recast_preserves_total_principal_invariant_and_is_idempotent(
            principal in 100_000i64..50_000_000i64,
            rate in 1_000i32..12_000i32,
            term in 6i32..48i32,
            paydown_frac in 1i64..80i64,
            conv_idx in 0u8..3u8,
        ) {
            let conv = match conv_idx {
                0 => DayCountConvention::Thirty360,
                1 => DayCountConvention::Actual365,
                _ => DayCountConvention::Actual360,
            };
            let terms = LoanTerms {
                name: "Prop Loan".into(),
                lender_name: None,
                direction: LoanDirection::Borrowed,
                day_count_convention: conv,
                principal_minor: Cents(principal),
                annual_rate_millipercent: rate,
                term_months: Some(term),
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
            };
            let sched = loan::generate_schedule(&terms).unwrap();
            let paydown_amt = (principal * paydown_frac) / 100;
            prop_assume!(paydown_amt > 0 && paydown_amt < principal);
            let payments = vec![paydown_ref(paydown_amt, d(2026, 2, 15))];

            let first = recast_schedule(RecastInput {
                principal_minor: terms.principal_minor,
                annual_rate_millipercent: terms.annual_rate_millipercent,
                day_count_convention: terms.day_count_convention,
                interest_only_months: 0,
                level_payment_minor: sched.payment_minor,
                schedule_periods: &sched.periods,
                active_payments: &payments,
            }).unwrap();

            let total_prin: Cents = first.all_regular_periods.iter().map(|p| p.principal_minor).sum();
            prop_assert_eq!(total_prin, Cents(principal - paydown_amt));
            prop_assert_eq!(first.all_regular_periods.last().unwrap().ending_balance_minor, Cents::ZERO);

            // Second recast with same inputs must report zero changes (idempotent).
            let second = recast_schedule(RecastInput {
                principal_minor: terms.principal_minor,
                annual_rate_millipercent: terms.annual_rate_millipercent,
                day_count_convention: terms.day_count_convention,
                interest_only_months: 0,
                level_payment_minor: sched.payment_minor,
                schedule_periods: &first.all_regular_periods,
                active_payments: &payments,
            }).unwrap();
            prop_assert!(second.updated_periods.is_empty());
        }
    }
}
