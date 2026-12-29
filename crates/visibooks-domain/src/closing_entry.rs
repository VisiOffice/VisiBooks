//! Year-end closing entry calculation and split allocation.
//!
//! Pure domain rules with no I/O, no clock, and no database.
//!
//! Computes closing lines directly from the shared [`TrialBalance`] output
//! (which already includes posted, reversed, reversing, and prior closing
//! entries through `close_date`) so an already-closed year nets to zero and
//! yields [`ClosingError::NothingToClose`]. Split percentages are exact
//! thousandths of a percent (`100.000% = 100_000`), never floating point.

use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

use chrono::{Datelike, NaiveDate};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::Cents;
use crate::account::AccountType;
use crate::ledger::{self, JournalEntry, JournalLine, TrialBalance};

/// 100.000% expressed in thousandths of a percent.
pub const FULL_PERCENT_THOUSANDTHS: u32 = 100_000;

/// Exact percentage represented as integer thousandths of 1% (`"33.333"` -> `33_333`,
/// `"100"` -> `100_000`). Never a floating-point number.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SplitPercent(u32);

impl SplitPercent {
    pub const ZERO: SplitPercent = SplitPercent(0);
    pub const HUNDRED: SplitPercent = SplitPercent(FULL_PERCENT_THOUSANDTHS);

    pub const fn from_thousandths(thousandths: u32) -> Self {
        Self(thousandths)
    }

    pub const fn thousandths(self) -> u32 {
        self.0
    }

    pub const fn is_zero(self) -> bool {
        self.0 == 0
    }
}

impl fmt::Display for SplitPercent {
    /// Formats without unnecessary trailing zeros (`50_000` -> `"50"`,
    /// `33_500` -> `"33.5"`, `33_333` -> `"33.333"`).
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let whole = self.0 / 1000;
        let frac = self.0 % 1000;
        if frac == 0 {
            write!(f, "{whole}")
        } else if frac.is_multiple_of(100) {
            write!(f, "{whole}.{}", frac / 100)
        } else if frac.is_multiple_of(10) {
            write!(f, "{whole}.{:02}", frac / 10)
        } else {
            write!(f, "{whole}.{frac:03}")
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error(
    "invalid split percent {0:?} (expected a non-negative decimal string with at most 3 decimals, e.g. \"33.333\")"
)]
pub struct ParseSplitPercentError(pub String);

impl FromStr for SplitPercent {
    type Err = ParseSplitPercentError;

    /// Parses `"50"`, `"50.0"`, `"33.333"`, `".5"`. Rejects negatives, signs,
    /// non-digits, and more than 3 decimal places rather than rounding.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let err = || ParseSplitPercentError(s.to_owned());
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
        if !whole.bytes().all(|b| b.is_ascii_digit()) || !frac.bytes().all(|b| b.is_ascii_digit()) || frac.len() > 3 {
            return Err(err());
        }
        let w: u32 = if whole.is_empty() {
            0
        } else {
            whole.parse().map_err(|_| err())?
        };
        let f: u32 = match frac.len() {
            0 => 0,
            1 => frac.parse::<u32>().map_err(|_| err())? * 100,
            2 => frac.parse::<u32>().map_err(|_| err())? * 10,
            3 => frac.parse::<u32>().map_err(|_| err())?,
            _ => unreachable!(),
        };
        let thousandths = w.checked_mul(1000).and_then(|v| v.checked_add(f)).ok_or_else(err)?;
        Ok(SplitPercent(thousandths))
    }
}

/// One resolved target account and percentage share in a closing entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClosingSplit {
    pub account_id: Uuid,
    pub account_number: String,
    pub account_name: String,
    pub account_type: AccountType,
    pub percent: SplitPercent,
}

/// Snapshot of per-account P&L net balances through `close_date`, used to
/// detect whether anything posted on or before `close_date` between
/// `proposal.create` and `proposal.approve`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClosingSnapshot {
    pub close_date: NaiveDate,
    /// Total net income (`revenue - expenses`) across all P&L accounts through `close_date`.
    pub net_income: Cents,
    /// Lowercase hex SHA-256 digest of the canonical per-account non-zero P&L
    /// net balances through `close_date`.
    pub pl_nets_sha256: String,
}

/// Generated closing entry ready to store as a `journal_entry` proposal with
/// `entry_type: closing`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClosingEntryPlan {
    pub close_date: NaiveDate,
    pub entry_date: NaiveDate,
    pub memo: String,
    /// Total net income (`revenue - expenses`) being closed into equity.
    /// Negative when expenses exceed revenue (net loss).
    pub net_income: Cents,
    /// Digest of per-account non-zero P&L net balances through `close_date`.
    pub pl_nets_sha256: String,
    /// Zeroing lines for every non-zero P&L account (in trial-balance order)
    /// followed by non-zero equity allocation lines (in split order).
    pub lines: Vec<JournalLine>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ClosingError {
    #[error("split percents must sum to exactly 100.000% (got {})", format_thousandths_u64(*.total_thousandths))]
    SplitsMustTotal100 { total_thousandths: u64 },

    #[error("split percent for account {account_number} must be greater than 0%")]
    ZeroSplitPercent { account_number: String },

    #[error("{account_number} {account_name} is not an equity account")]
    SplitNotEquity {
        account_number: String,
        account_name: String,
    },

    #[error("all P&L accounts already net to zero through {close_date}")]
    NothingToClose { close_date: NaiveDate },

    #[error(
        "closing entry date {entry_date} is outside the allowed range {min_date}..={max_date} for close_date {close_date}"
    )]
    InvalidEntryDate {
        close_date: NaiveDate,
        entry_date: NaiveDate,
        min_date: NaiveDate,
        max_date: NaiveDate,
    },

    #[error("closing entry amounts overflow supported range")]
    AmountOverflow,
}

impl ClosingError {
    pub fn code(&self) -> &'static str {
        match self {
            ClosingError::SplitsMustTotal100 { .. } => "splits_must_total_100",
            ClosingError::ZeroSplitPercent { .. } => "invalid_split_percent",
            ClosingError::SplitNotEquity { .. } => "split_not_equity",
            ClosingError::NothingToClose { .. } => "nothing_to_close",
            ClosingError::InvalidEntryDate { .. } => "invalid_closing_entry_date",
            ClosingError::AmountOverflow => "amount_overflow",
        }
    }
}

fn format_thousandths_u64(t: u64) -> String {
    let whole = t / 1000;
    let frac = t % 1000;
    format!("{whole}.{frac:03}%")
}

/// Rounds `amount * percent / 100_000` half-away-from-zero using exact `i128`
/// integer arithmetic (matching Ruby's `Float#round` without floating point).
fn round_share(amount: i64, percent: SplitPercent) -> Result<i64, ClosingError> {
    let denom = i128::from(FULL_PERCENT_THOUSANDTHS);
    let half = denom / 2;
    let prod = i128::from(amount) * i128::from(percent.thousandths());
    let rounded = if prod >= 0 {
        (prod + half) / denom
    } else {
        -((-prod + half) / denom)
    };
    i64::try_from(rounded).map_err(|_| ClosingError::AmountOverflow)
}

/// Allocates `net_income` across `percents` (which must sum to exactly
/// `100.000%` with every split strictly positive).
///
/// Each split before the last receives its half-away-from-zero rounded share,
/// and the last split absorbs the rounding remainder so the returned amounts
/// ALWAYS sum to `net_income` exactly.
pub fn allocate_net_income(net_income: Cents, percents: &[SplitPercent]) -> Result<Vec<Cents>, ClosingError> {
    let total: u64 = percents.iter().map(|p| u64::from(p.thousandths())).sum();
    if total != u64::from(FULL_PERCENT_THOUSANDTHS) {
        return Err(ClosingError::SplitsMustTotal100 {
            total_thousandths: total,
        });
    }
    if percents.iter().any(|p| p.is_zero()) {
        return Err(ClosingError::ZeroSplitPercent {
            account_number: String::new(),
        });
    }

    let mut out = Vec::with_capacity(percents.len());
    let mut allocated: i128 = 0;
    let last_idx = percents.len() - 1;

    for (idx, pct) in percents.iter().enumerate() {
        let share = if idx == last_idx {
            let rem = i128::from(net_income.0) - allocated;
            i64::try_from(rem).map_err(|_| ClosingError::AmountOverflow)?
        } else {
            let s = round_share(net_income.0, *pct)?;
            allocated += i128::from(s);
            s
        };
        out.push(Cents(share));
    }

    Ok(out)
}

/// Returns the inclusive `(start, end)` bounds of the fiscal year containing
/// `date` for a company whose fiscal year begins on day 1 of
/// `fiscal_year_start_month` (`1..=12`).
pub fn fiscal_year_bounds(date: NaiveDate, fiscal_year_start_month: u32) -> (NaiveDate, NaiveDate) {
    let start_month = fiscal_year_start_month.clamp(1, 12);
    let start_year = if date.month() >= start_month {
        date.year()
    } else {
        date.year() - 1
    };
    let start = NaiveDate::from_ymd_opt(start_year, start_month, 1).expect("valid fiscal year start date");
    let next_start =
        NaiveDate::from_ymd_opt(start_year + 1, start_month, 1).expect("valid next fiscal year start date");
    let end = next_start.pred_opt().expect("valid fiscal year end date");
    (start, end)
}

/// Returns the `(after, through)` date window `(fy_start, next_fy_start]` for
/// live closing entries belonging to the fiscal year of `close_date`.
///
/// Closing entries for a fiscal year are dated either within the fiscal year
/// (e.g. on `fy_end`) or on `next_fy_start` (`fy_end + 1`, the default closing
/// entry date). The half-open interval `(fy_start, next_fy_start]` groups both
/// into the same fiscal year while keeping the prior fiscal year's closing
/// entry on `fy_start` disjoint.
pub fn fiscal_year_closing_window(close_date: NaiveDate, fiscal_year_start_month: u32) -> (NaiveDate, NaiveDate) {
    let (fy_start, fy_end) = fiscal_year_bounds(close_date, fiscal_year_start_month);
    let next_fy_start = fy_end.succ_opt().expect("valid next fiscal year start date");
    (fy_start, next_fy_start)
}

/// Validates that a closing entry's `entry_date` falls within the allowed range
/// for `close_date` and its fiscal year:
///
/// - On `close_date` itself or `close_date + 1 day` (the default next-day close).
/// - Strictly inside `close_date`'s fiscal-year closing window
///   `(fy_start, next_fy_start]`, so consecutive fiscal years remain disjoint
///   for duplicate-closing checks and a closing entry can never spill into the
///   prior or next fiscal year's window (if `close_date == fy_start`, only
///   `close_date + 1 day` is allowed).
pub fn validate_closing_entry_date(
    close_date: NaiveDate,
    entry_date: NaiveDate,
    fiscal_year_start_month: u32,
) -> Result<(), ClosingError> {
    let (fy_start, next_fy_start) = fiscal_year_closing_window(close_date, fiscal_year_start_month);
    let min_date = if close_date == fy_start {
        close_date.succ_opt().unwrap_or(close_date)
    } else {
        close_date
    };
    let max_date = close_date
        .succ_opt()
        .map(|next| next.min(next_fy_start))
        .unwrap_or(next_fy_start);
    if entry_date < min_date || entry_date > max_date {
        return Err(ClosingError::InvalidEntryDate {
            close_date,
            entry_date,
            min_date,
            max_date,
        });
    }
    Ok(())
}

/// Computes the canonical P&L closing snapshot through `tb.as_of`
/// (`close_date`), hashing every non-zero Revenue/Expense account's net debit
/// balance keyed by `account_id` in ascending order alongside `close_date` and
/// `net_income`.
pub fn compute_closing_snapshot(tb: &TrialBalance) -> Result<ClosingSnapshot, ClosingError> {
    let mut non_zero_nets: BTreeMap<Uuid, i64> = BTreeMap::new();
    let mut sum_net_debit: i128 = 0;

    for row in &tb.accounts {
        if !matches!(row.account_type, AccountType::Revenue | AccountType::Expense) {
            continue;
        }
        let net_debit = row
            .debit_total
            .checked_sub(row.credit_total)
            .ok_or(ClosingError::AmountOverflow)?;
        if net_debit.is_zero() {
            continue;
        }
        sum_net_debit += i128::from(net_debit.0);
        non_zero_nets.insert(row.account_id, net_debit.0);
    }

    let net_income = Cents(i64::try_from(-sum_net_debit).map_err(|_| ClosingError::AmountOverflow)?);

    let mut hasher = Sha256::new();
    hasher.update(tb.as_of.to_string().as_bytes());
    hasher.update(b"\n");
    hasher.update(net_income.0.to_string().as_bytes());
    hasher.update(b"\n");
    for (account_id, net_debit) in &non_zero_nets {
        hasher.update(account_id.to_string().as_bytes());
        hasher.update(b":");
        hasher.update(net_debit.to_string().as_bytes());
        hasher.update(b"\n");
    }

    Ok(ClosingSnapshot {
        close_date: tb.as_of,
        net_income,
        pl_nets_sha256: hex::encode(hasher.finalize()),
    })
}

/// Formats the default closing entry memo:
/// `<year> year-end close: income to equity (<acct> <pct>%, ...)`.
pub fn default_closing_memo(close_date: NaiveDate, splits: &[ClosingSplit]) -> String {
    let summary = splits
        .iter()
        .map(|s| format!("{} {}%", s.account_number, s.percent))
        .collect::<Vec<_>>()
        .join(", ");
    format!("{} year-end close: income to equity ({summary})", close_date.year())
}

/// Computes the year-end closing entry from a [`TrialBalance`] through
/// `tb.as_of` (the `close_date`).
///
/// Rules:
/// - `splits` must sum to exactly `100.000%` (`splits_must_total_100`), every
///   split must be positive (`invalid_split_percent`), and every split must
///   name an equity account (`split_not_equity`).
/// - Every `Revenue` and `Expense` row in `tb.accounts` with non-zero
///   `debit_total - credit_total` receives an opposite closing line (preserving
///   `tb.accounts` order). Prior closing entries are already included in `tb`,
///   so an already-closed year produces no P&L lines (`nothing_to_close`).
/// - Net income (`-(sum of P&L debit - credit)`) is allocated across `splits`
///   via [`allocate_net_income`], with the last split absorbing rounding. Zero
///   allocations are skipped; positive allocations credit equity; negative
///   allocations debit equity.
pub fn build_closing_entry(
    tb: &TrialBalance,
    entry_date: NaiveDate,
    splits: &[ClosingSplit],
    custom_memo: Option<&str>,
) -> Result<ClosingEntryPlan, ClosingError> {
    let total_pct: u64 = splits.iter().map(|s| u64::from(s.percent.thousandths())).sum();
    if total_pct != u64::from(FULL_PERCENT_THOUSANDTHS) {
        return Err(ClosingError::SplitsMustTotal100 {
            total_thousandths: total_pct,
        });
    }
    for split in splits {
        if split.percent.is_zero() {
            return Err(ClosingError::ZeroSplitPercent {
                account_number: split.account_number.clone(),
            });
        }
        if split.account_type != AccountType::Equity {
            return Err(ClosingError::SplitNotEquity {
                account_number: split.account_number.clone(),
                account_name: split.account_name.clone(),
            });
        }
    }

    let mut lines = Vec::new();

    for row in &tb.accounts {
        if !matches!(row.account_type, AccountType::Revenue | AccountType::Expense) {
            continue;
        }
        let net_debit = row
            .debit_total
            .checked_sub(row.credit_total)
            .ok_or(ClosingError::AmountOverflow)?;
        if net_debit.is_zero() {
            continue;
        }

        if net_debit.is_positive() {
            lines.push(JournalLine::credit(row.account_id, net_debit, None));
        } else {
            let abs = net_debit.0.checked_neg().ok_or(ClosingError::AmountOverflow)?;
            lines.push(JournalLine::debit(row.account_id, Cents(abs), None));
        }
    }

    if lines.is_empty() {
        return Err(ClosingError::NothingToClose { close_date: tb.as_of });
    }

    let snapshot = compute_closing_snapshot(tb)?;
    let net_income = snapshot.net_income;

    let percents: Vec<SplitPercent> = splits.iter().map(|s| s.percent).collect();
    let allocations = allocate_net_income(net_income, &percents)?;

    for (split, amount) in splits.iter().zip(allocations) {
        if amount.is_zero() {
            continue;
        }
        if amount.is_positive() {
            lines.push(JournalLine::credit(split.account_id, amount, None));
        } else {
            let abs = amount.0.checked_neg().ok_or(ClosingError::AmountOverflow)?;
            lines.push(JournalLine::debit(split.account_id, Cents(abs), None));
        }
    }

    let memo = custom_memo
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| default_closing_memo(tb.as_of, splits));

    // Invariant check: generated closing entry must always satisfy double-entry rules.
    let domain_entry = JournalEntry::new(entry_date, Some(memo.clone()), lines.clone());
    ledger::validate_entry(&domain_entry).map_err(|_| ClosingError::AmountOverflow)?;

    Ok(ClosingEntryPlan {
        close_date: tb.as_of,
        entry_date,
        memo,
        net_income,
        pl_nets_sha256: snapshot.pl_nets_sha256,
        lines,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::account::NormalBalance;
    use crate::ledger::{EntryStatus, EntryType, PostedLine, Side, TrialBalanceAccount};
    use proptest::prelude::*;

    fn d(y: i32, m: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, day).unwrap()
    }

    fn acct(id: Uuid, number: &str, name: &str, account_type: AccountType) -> TrialBalanceAccount {
        TrialBalanceAccount {
            id,
            number: number.to_owned(),
            name: name.to_owned(),
            account_type,
            normal_balance: account_type.default_normal_balance(),
            active: true,
        }
    }

    fn equity_split(id: Uuid, number: &str, name: &str, pct: &str) -> ClosingSplit {
        ClosingSplit {
            account_id: id,
            account_number: number.to_owned(),
            account_name: name.to_owned(),
            account_type: AccountType::Equity,
            percent: pct.parse().unwrap(),
        }
    }

    #[test]
    fn split_percent_parses_and_displays() {
        assert_eq!("100".parse::<SplitPercent>().unwrap().thousandths(), 100_000);
        assert_eq!("50".parse::<SplitPercent>().unwrap().to_string(), "50");
        assert_eq!("50.000".parse::<SplitPercent>().unwrap().to_string(), "50");
        assert_eq!("33.5".parse::<SplitPercent>().unwrap().to_string(), "33.5");
        assert_eq!("33.50".parse::<SplitPercent>().unwrap().to_string(), "33.5");
        assert_eq!("12.25".parse::<SplitPercent>().unwrap().to_string(), "12.25");
        assert_eq!("33.333".parse::<SplitPercent>().unwrap().to_string(), "33.333");
        assert_eq!("0.001".parse::<SplitPercent>().unwrap().to_string(), "0.001");
        assert_eq!(".5".parse::<SplitPercent>().unwrap().thousandths(), 500);
        assert_eq!("  25.5  ".parse::<SplitPercent>().unwrap().thousandths(), 25_500);

        for bad in ["", "   ", ".", "-10", "+50", "33.3333", "abc", "50%", "12.3.4"] {
            assert!(bad.parse::<SplitPercent>().is_err(), "expected {bad:?} to fail");
        }
    }

    #[test]
    fn fifty_fifty_positive_net_income_and_default_memo() {
        let cash_id = Uuid::now_v7();
        let rev_id = Uuid::now_v7();
        let exp_id = Uuid::now_v7();
        let cap_a = Uuid::now_v7();
        let cap_b = Uuid::now_v7();

        let accounts = vec![
            acct(cash_id, "1010", "Checking", AccountType::Asset),
            acct(rev_id, "4010", "Rent Income", AccountType::Revenue),
            acct(exp_id, "5010", "Repairs", AccountType::Expense),
            acct(cap_a, "3240", "Capital A", AccountType::Equity),
            acct(cap_b, "3250", "Capital B", AccountType::Equity),
        ];
        let lines = vec![
            PostedLine {
                account_id: cash_id,
                side: Side::Debit,
                amount: Cents(100_000),
                date: d(2026, 1, 15),
                status: EntryStatus::Posted,
                entry_type: EntryType::Standard,
            },
            PostedLine {
                account_id: rev_id,
                side: Side::Credit,
                amount: Cents(100_000),
                date: d(2026, 1, 15),
                status: EntryStatus::Posted,
                entry_type: EntryType::Standard,
            },
            PostedLine {
                account_id: exp_id,
                side: Side::Debit,
                amount: Cents(40_000),
                date: d(2026, 1, 20),
                status: EntryStatus::Posted,
                entry_type: EntryType::Standard,
            },
            PostedLine {
                account_id: cash_id,
                side: Side::Credit,
                amount: Cents(40_000),
                date: d(2026, 1, 20),
                status: EntryStatus::Posted,
                entry_type: EntryType::Standard,
            },
        ];

        let tb = ledger::trial_balance(&lines, &accounts, d(2026, 1, 31)).unwrap();
        let splits = vec![
            equity_split(cap_a, "3240", "Capital A", "50"),
            equity_split(cap_b, "3250", "Capital B", "50"),
        ];

        let plan = build_closing_entry(&tb, d(2026, 2, 1), &splits, None).unwrap();
        assert_eq!(plan.net_income, Cents(60_000));
        assert_eq!(plan.entry_date, d(2026, 2, 1));
        assert_eq!(plan.memo, "2026 year-end close: income to equity (3240 50%, 3250 50%)");
        assert_eq!(plan.lines.len(), 4);
        assert_eq!(plan.lines[0], JournalLine::debit(rev_id, Cents(100_000), None));
        assert_eq!(plan.lines[1], JournalLine::credit(exp_id, Cents(40_000), None));
        assert_eq!(plan.lines[2], JournalLine::credit(cap_a, Cents(30_000), None));
        assert_eq!(plan.lines[3], JournalLine::credit(cap_b, Cents(30_000), None));
    }

    #[test]
    fn last_split_absorbs_rounding_and_skips_zero_allocations() {
        let rev_id = Uuid::now_v7();
        let cash_id = Uuid::now_v7();
        let a = Uuid::now_v7();
        let b = Uuid::now_v7();
        let c = Uuid::now_v7();
        let accounts = vec![
            acct(cash_id, "1010", "Cash", AccountType::Asset),
            acct(rev_id, "4010", "Sales", AccountType::Revenue),
            acct(a, "3100", "A", AccountType::Equity),
            acct(b, "3200", "B", AccountType::Equity),
            acct(c, "3300", "C", AccountType::Equity),
        ];

        // $1.00 across 33.333 / 33.333 / 33.334 -> 33, 33, 34.
        let tb = ledger::trial_balance(
            &[
                PostedLine {
                    account_id: cash_id,
                    side: Side::Debit,
                    amount: Cents(100),
                    date: d(2025, 12, 1),
                    status: EntryStatus::Posted,
                    entry_type: EntryType::Standard,
                },
                PostedLine {
                    account_id: rev_id,
                    side: Side::Credit,
                    amount: Cents(100),
                    date: d(2025, 12, 1),
                    status: EntryStatus::Posted,
                    entry_type: EntryType::Standard,
                },
            ],
            &accounts,
            d(2025, 12, 31),
        )
        .unwrap();
        let splits = vec![
            equity_split(a, "3100", "A", "33.333"),
            equity_split(b, "3200", "B", "33.333"),
            equity_split(c, "3300", "C", "33.334"),
        ];
        let plan = build_closing_entry(&tb, d(2026, 1, 1), &splits, None).unwrap();
        assert_eq!(plan.net_income, Cents(100));
        assert_eq!(plan.lines.len(), 4);
        assert_eq!(plan.lines[1], JournalLine::credit(a, Cents(33), None));
        assert_eq!(plan.lines[2], JournalLine::credit(b, Cents(33), None));
        assert_eq!(plan.lines[3], JournalLine::credit(c, Cents(34), None));
        assert_eq!(
            plan.memo,
            "2025 year-end close: income to equity (3100 33.333%, 3200 33.333%, 3300 33.334%)"
        );

        // $0.01 across 50/50 -> first gets 1 cent, second gets 0 and is skipped.
        let tb_one_cent = ledger::trial_balance(
            &[
                PostedLine {
                    account_id: cash_id,
                    side: Side::Debit,
                    amount: Cents(1),
                    date: d(2025, 12, 1),
                    status: EntryStatus::Posted,
                    entry_type: EntryType::Standard,
                },
                PostedLine {
                    account_id: rev_id,
                    side: Side::Credit,
                    amount: Cents(1),
                    date: d(2025, 12, 1),
                    status: EntryStatus::Posted,
                    entry_type: EntryType::Standard,
                },
            ],
            &accounts,
            d(2025, 12, 31),
        )
        .unwrap();
        let two_splits = vec![equity_split(a, "3100", "A", "50"), equity_split(b, "3200", "B", "50")];
        let one_plan = build_closing_entry(&tb_one_cent, d(2026, 1, 1), &two_splits, None).unwrap();
        assert_eq!(one_plan.lines.len(), 2);
        assert_eq!(one_plan.lines[0], JournalLine::debit(rev_id, Cents(1), None));
        assert_eq!(one_plan.lines[1], JournalLine::credit(a, Cents(1), None));
    }

    #[test]
    fn negative_net_income_debits_equity_and_zero_net_income_still_zeroes_pl() {
        let cash_id = Uuid::now_v7();
        let rev_id = Uuid::now_v7();
        let exp_id = Uuid::now_v7();
        let cap_id = Uuid::now_v7();
        let accounts = vec![
            acct(cash_id, "1010", "Cash", AccountType::Asset),
            acct(rev_id, "4010", "Sales", AccountType::Revenue),
            acct(exp_id, "5010", "Rent", AccountType::Expense),
            acct(cap_id, "3100", "Retained Earnings", AccountType::Equity),
        ];

        // Net loss: $300 rev, $700 exp -> net_income = -$400 -> debit equity $400.
        let loss_tb = ledger::trial_balance(
            &[
                PostedLine {
                    account_id: cash_id,
                    side: Side::Debit,
                    amount: Cents(30_000),
                    date: d(2025, 6, 1),
                    status: EntryStatus::Posted,
                    entry_type: EntryType::Standard,
                },
                PostedLine {
                    account_id: rev_id,
                    side: Side::Credit,
                    amount: Cents(30_000),
                    date: d(2025, 6, 1),
                    status: EntryStatus::Posted,
                    entry_type: EntryType::Standard,
                },
                PostedLine {
                    account_id: exp_id,
                    side: Side::Debit,
                    amount: Cents(70_000),
                    date: d(2025, 6, 2),
                    status: EntryStatus::Posted,
                    entry_type: EntryType::Standard,
                },
                PostedLine {
                    account_id: cash_id,
                    side: Side::Credit,
                    amount: Cents(70_000),
                    date: d(2025, 6, 2),
                    status: EntryStatus::Posted,
                    entry_type: EntryType::Standard,
                },
            ],
            &accounts,
            d(2025, 12, 31),
        )
        .unwrap();
        let splits = vec![equity_split(cap_id, "3100", "Retained Earnings", "100")];
        let loss_plan = build_closing_entry(&loss_tb, d(2026, 1, 1), &splits, Some("  Custom close  ")).unwrap();
        assert_eq!(loss_plan.net_income, Cents(-40_000));
        assert_eq!(loss_plan.memo, "Custom close");
        assert_eq!(loss_plan.lines[0], JournalLine::debit(rev_id, Cents(30_000), None));
        assert_eq!(loss_plan.lines[1], JournalLine::credit(exp_id, Cents(70_000), None));
        assert_eq!(loss_plan.lines[2], JournalLine::debit(cap_id, Cents(40_000), None));

        // Break-even: $500 rev, $500 exp -> net_income = 0 -> zero equity line skipped, P&L still zeroed.
        let even_tb = ledger::trial_balance(
            &[
                PostedLine {
                    account_id: cash_id,
                    side: Side::Debit,
                    amount: Cents(50_000),
                    date: d(2025, 6, 1),
                    status: EntryStatus::Posted,
                    entry_type: EntryType::Standard,
                },
                PostedLine {
                    account_id: rev_id,
                    side: Side::Credit,
                    amount: Cents(50_000),
                    date: d(2025, 6, 1),
                    status: EntryStatus::Posted,
                    entry_type: EntryType::Standard,
                },
                PostedLine {
                    account_id: exp_id,
                    side: Side::Debit,
                    amount: Cents(50_000),
                    date: d(2025, 6, 2),
                    status: EntryStatus::Posted,
                    entry_type: EntryType::Standard,
                },
                PostedLine {
                    account_id: cash_id,
                    side: Side::Credit,
                    amount: Cents(50_000),
                    date: d(2025, 6, 2),
                    status: EntryStatus::Posted,
                    entry_type: EntryType::Standard,
                },
            ],
            &accounts,
            d(2025, 12, 31),
        )
        .unwrap();
        let even_plan = build_closing_entry(&even_tb, d(2026, 1, 1), &splits, None).unwrap();
        assert_eq!(even_plan.net_income, Cents::ZERO);
        assert_eq!(even_plan.lines.len(), 2);
        assert_eq!(even_plan.lines[0], JournalLine::debit(rev_id, Cents(50_000), None));
        assert_eq!(even_plan.lines[1], JournalLine::credit(exp_id, Cents(50_000), None));
    }

    #[test]
    fn already_closed_year_and_invalid_splits_are_refused() {
        let cash_id = Uuid::now_v7();
        let rev_id = Uuid::now_v7();
        let cap_id = Uuid::now_v7();
        let accounts = vec![
            acct(cash_id, "1010", "Cash", AccountType::Asset),
            acct(rev_id, "4010", "Sales", AccountType::Revenue),
            acct(cap_id, "3100", "Retained Earnings", AccountType::Equity),
        ];

        // Revenue posted and already closed by a prior closing entry through 2025-12-31.
        let closed_lines = vec![
            PostedLine {
                account_id: cash_id,
                side: Side::Debit,
                amount: Cents(10_000),
                date: d(2025, 5, 1),
                status: EntryStatus::Posted,
                entry_type: EntryType::Standard,
            },
            PostedLine {
                account_id: rev_id,
                side: Side::Credit,
                amount: Cents(10_000),
                date: d(2025, 5, 1),
                status: EntryStatus::Posted,
                entry_type: EntryType::Standard,
            },
            PostedLine {
                account_id: rev_id,
                side: Side::Debit,
                amount: Cents(10_000),
                date: d(2025, 12, 31),
                status: EntryStatus::Posted,
                entry_type: EntryType::Closing,
            },
            PostedLine {
                account_id: cap_id,
                side: Side::Credit,
                amount: Cents(10_000),
                date: d(2025, 12, 31),
                status: EntryStatus::Posted,
                entry_type: EntryType::Closing,
            },
        ];
        let closed_tb = ledger::trial_balance(&closed_lines, &accounts, d(2025, 12, 31)).unwrap();
        let ok_splits = vec![equity_split(cap_id, "3100", "Retained Earnings", "100")];
        assert_eq!(
            build_closing_entry(&closed_tb, d(2026, 1, 1), &ok_splits, None)
                .unwrap_err()
                .code(),
            "nothing_to_close"
        );

        // Empty splits or sum != 100.000 -> splits_must_total_100.
        assert_eq!(
            build_closing_entry(&closed_tb, d(2026, 1, 1), &[], None)
                .unwrap_err()
                .code(),
            "splits_must_total_100"
        );
        let bad_sum = vec![equity_split(cap_id, "3100", "Retained Earnings", "99.999")];
        assert_eq!(
            build_closing_entry(&closed_tb, d(2026, 1, 1), &bad_sum, None)
                .unwrap_err()
                .code(),
            "splits_must_total_100"
        );

        // Zero split alongside 100% -> invalid_split_percent.
        let with_zero = vec![
            equity_split(cap_id, "3100", "Retained Earnings", "100"),
            equity_split(cap_id, "3100", "Retained Earnings", "0"),
        ];
        assert_eq!(
            build_closing_entry(&closed_tb, d(2026, 1, 1), &with_zero, None)
                .unwrap_err()
                .code(),
            "invalid_split_percent"
        );

        // Non-equity account -> split_not_equity.
        let non_equity = vec![ClosingSplit {
            account_id: cash_id,
            account_number: "1010".into(),
            account_name: "Cash".into(),
            account_type: AccountType::Asset,
            percent: "100".parse().unwrap(),
        }];
        assert_eq!(
            build_closing_entry(&closed_tb, d(2026, 1, 1), &non_equity, None)
                .unwrap_err()
                .code(),
            "split_not_equity"
        );
    }

    #[test]
    fn contra_revenue_account_gets_opposite_line() {
        let cash_id = Uuid::now_v7();
        let contra_rev = Uuid::now_v7();
        let cap_id = Uuid::now_v7();
        let accounts = vec![
            acct(cash_id, "1010", "Cash", AccountType::Asset),
            TrialBalanceAccount {
                id: contra_rev,
                number: "4900".into(),
                name: "Sales Refunds".into(),
                account_type: AccountType::Revenue,
                normal_balance: NormalBalance::Debit,
                active: true,
            },
            acct(cap_id, "3100", "Equity", AccountType::Equity),
        ];
        // Sales refund: Dr 4900 $25, Cr Cash $25 -> net loss of $25.
        let tb = ledger::trial_balance(
            &[
                PostedLine {
                    account_id: contra_rev,
                    side: Side::Debit,
                    amount: Cents(2500),
                    date: d(2025, 10, 1),
                    status: EntryStatus::Posted,
                    entry_type: EntryType::Standard,
                },
                PostedLine {
                    account_id: cash_id,
                    side: Side::Credit,
                    amount: Cents(2500),
                    date: d(2025, 10, 1),
                    status: EntryStatus::Posted,
                    entry_type: EntryType::Standard,
                },
            ],
            &accounts,
            d(2025, 12, 31),
        )
        .unwrap();
        let splits = vec![equity_split(cap_id, "3100", "Equity", "100")];
        let plan = build_closing_entry(&tb, d(2026, 1, 1), &splits, None).unwrap();
        assert_eq!(plan.net_income, Cents(-2500));
        assert_eq!(plan.lines[0], JournalLine::credit(contra_rev, Cents(2500), None));
        assert_eq!(plan.lines[1], JournalLine::debit(cap_id, Cents(2500), None));
    }

    /// Generates `n` positive [`SplitPercent`] values summing to `100_000`.
    fn arb_splits() -> impl Strategy<Value = Vec<SplitPercent>> {
        (1usize..=8).prop_flat_map(|n| {
            prop::collection::vec(1u32..1000u32, n).prop_map(|weights| {
                let sum: u64 = weights.iter().map(|&w| u64::from(w)).sum();
                let mut out = Vec::with_capacity(weights.len());
                let mut used: u32 = 0;
                for (i, &w) in weights.iter().enumerate() {
                    let remaining_slots = (weights.len() - 1 - i) as u32;
                    let share = if i == weights.len() - 1 {
                        FULL_PERCENT_THOUSANDTHS - used
                    } else {
                        let raw = ((u64::from(w) * u64::from(FULL_PERCENT_THOUSANDTHS)) / sum) as u32;
                        let max_allowed = FULL_PERCENT_THOUSANDTHS - used - remaining_slots;
                        raw.clamp(1, max_allowed)
                    };
                    used += share;
                    out.push(SplitPercent::from_thousandths(share));
                }
                out
            })
        })
    }

    proptest! {
        #[test]
        fn split_percent_display_round_trips(thousandths in 0u32..=100_000u32) {
            let p = SplitPercent::from_thousandths(thousandths);
            prop_assert_eq!(p.to_string().parse::<SplitPercent>().unwrap(), p);
        }

        #[test]
        fn allocations_always_sum_to_net_income_exactly(
            net_income in -10_000_000_000i64..=10_000_000_000i64,
            percents in arb_splits(),
        ) {
            let allocs = allocate_net_income(Cents(net_income), &percents).unwrap();
            prop_assert_eq!(allocs.len(), percents.len());
            let total: i64 = allocs.iter().map(|c| c.0).sum();
            prop_assert_eq!(total, net_income);
        }

        #[test]
        fn generated_closing_entry_always_balances_and_zeroes_pl(
            rev_amounts in prop::collection::vec(1i64..=5_000_000i64, 0..=4),
            exp_amounts in prop::collection::vec(1i64..=5_000_000i64, 0..=4),
            percents in arb_splits(),
        ) {
            prop_assume!(!rev_amounts.is_empty() || !exp_amounts.is_empty());

            let cash_id = Uuid::now_v7();
            let mut accounts = vec![acct(cash_id, "1010", "Cash", AccountType::Asset)];
            let mut posted_lines = Vec::new();

            for (i, &amt) in rev_amounts.iter().enumerate() {
                let id = Uuid::now_v7();
                accounts.push(acct(id, &format!("40{:02}", i + 1), "Rev", AccountType::Revenue));
                posted_lines.push(PostedLine {
                    account_id: cash_id,
                    side: Side::Debit,
                    amount: Cents(amt),
                    date: d(2025, 6, 15),
                    status: EntryStatus::Posted,
                    entry_type: EntryType::Standard,
                });
                posted_lines.push(PostedLine {
                    account_id: id,
                    side: Side::Credit,
                    amount: Cents(amt),
                    date: d(2025, 6, 15),
                    status: EntryStatus::Posted,
                    entry_type: EntryType::Standard,
                });
            }

            for (i, &amt) in exp_amounts.iter().enumerate() {
                let id = Uuid::now_v7();
                accounts.push(acct(id, &format!("50{:02}", i + 1), "Exp", AccountType::Expense));
                posted_lines.push(PostedLine {
                    account_id: id,
                    side: Side::Debit,
                    amount: Cents(amt),
                    date: d(2025, 6, 16),
                    status: EntryStatus::Posted,
                    entry_type: EntryType::Standard,
                });
                posted_lines.push(PostedLine {
                    account_id: cash_id,
                    side: Side::Credit,
                    amount: Cents(amt),
                    date: d(2025, 6, 16),
                    status: EntryStatus::Posted,
                    entry_type: EntryType::Standard,
                });
            }

            let mut splits = Vec::with_capacity(percents.len());
            for (i, pct) in percents.iter().enumerate() {
                let id = Uuid::now_v7();
                let num = format!("30{:02}", i + 1);
                accounts.push(acct(id, &num, "Equity", AccountType::Equity));
                splits.push(ClosingSplit {
                    account_id: id,
                    account_number: num,
                    account_name: "Equity".into(),
                    account_type: AccountType::Equity,
                    percent: *pct,
                });
            }

            let tb = ledger::trial_balance(&posted_lines, &accounts, d(2025, 12, 31)).unwrap();
            let plan = build_closing_entry(&tb, d(2026, 1, 1), &splits, None).unwrap();

            // Closing entry itself balances and has strictly positive lines.
            let je = JournalEntry::new(plan.entry_date, Some(plan.memo.clone()), plan.lines.clone());
            prop_assert!(ledger::validate_entry(&je).is_ok());

            // Equity lines sum to net_income (credit minus debit).
            let equity_ids: std::collections::HashSet<Uuid> = splits.iter().map(|s| s.account_id).collect();
            let equity_net: i64 = plan
                .lines
                .iter()
                .filter(|l| equity_ids.contains(&l.account_id))
                .map(|l| match l.side {
                    Side::Credit => l.amount.0,
                    Side::Debit => -l.amount.0,
                })
                .sum();
            prop_assert_eq!(Cents(equity_net), plan.net_income);

            // Applying the closing entry zeroes every P&L account on post-closing TB.
            let mut all_lines = posted_lines;
            all_lines.extend(je.to_posted_lines_with(EntryStatus::Posted, EntryType::Closing).unwrap());
            let post_tb = ledger::trial_balance(&all_lines, &accounts, d(2026, 1, 1)).unwrap();
            prop_assert!(post_tb.is_balanced());
            for row in &post_tb.accounts {
                if matches!(row.account_type, AccountType::Revenue | AccountType::Expense) {
                    prop_assert_eq!(row.debit_total, row.credit_total);
                }
            }
            // Attempting a second close after posting yields nothing_to_close.
            prop_assert_eq!(
                build_closing_entry(&post_tb, d(2026, 1, 2), &splits, None).unwrap_err().code(),
                "nothing_to_close"
            );
        }
    }

    #[test]
    fn fiscal_year_bounds_and_closing_window_handle_calendar_non_calendar_and_leap_years() {
        // Calendar year (start month 1): 2025-01-01..=2025-12-31, closing window (2025-01-01, 2026-01-01].
        assert_eq!(fiscal_year_bounds(d(2025, 1, 1), 1), (d(2025, 1, 1), d(2025, 12, 31)));
        assert_eq!(fiscal_year_bounds(d(2025, 12, 31), 1), (d(2025, 1, 1), d(2025, 12, 31)));
        assert_eq!(
            fiscal_year_closing_window(d(2025, 12, 31), 1),
            (d(2025, 1, 1), d(2026, 1, 1))
        );
        // Prior year's default closing date (2025-01-01) falls in FY 2024's window, disjoint from FY 2025.
        assert_eq!(
            fiscal_year_closing_window(d(2024, 12, 31), 1),
            (d(2024, 1, 1), d(2025, 1, 1))
        );

        // Non-calendar year starting July 1 (month 7): 2025-07-01..=2026-06-30.
        assert_eq!(fiscal_year_bounds(d(2025, 7, 1), 7), (d(2025, 7, 1), d(2026, 6, 30)));
        assert_eq!(fiscal_year_bounds(d(2026, 6, 30), 7), (d(2025, 7, 1), d(2026, 6, 30)));
        assert_eq!(fiscal_year_bounds(d(2026, 7, 1), 7), (d(2026, 7, 1), d(2027, 6, 30)));
        assert_eq!(
            fiscal_year_closing_window(d(2026, 6, 30), 7),
            (d(2025, 7, 1), d(2026, 7, 1))
        );

        // Leap year ending Feb 29 (start month 3): 2023-03-01..=2024-02-29.
        assert_eq!(fiscal_year_bounds(d(2024, 2, 29), 3), (d(2023, 3, 1), d(2024, 2, 29)));
        assert_eq!(
            fiscal_year_closing_window(d(2024, 2, 29), 3),
            (d(2023, 3, 1), d(2024, 3, 1))
        );
    }

    #[test]
    fn closing_snapshot_detects_per_account_reclassifications_and_ignores_balance_sheet() {
        let cash = Uuid::now_v7();
        let loan = Uuid::now_v7();
        let rev = Uuid::now_v7();
        let exp_a = Uuid::now_v7();
        let exp_b = Uuid::now_v7();
        let accounts = vec![
            acct(cash, "1010", "Cash", AccountType::Asset),
            acct(loan, "2010", "Loan", AccountType::Liability),
            acct(rev, "4010", "Revenue", AccountType::Revenue),
            acct(exp_a, "5010", "Repairs", AccountType::Expense),
            acct(exp_b, "5020", "Supplies", AccountType::Expense),
        ];
        let base_lines = vec![
            PostedLine {
                account_id: cash,
                side: Side::Debit,
                amount: Cents(10_000),
                date: d(2025, 12, 10),
                status: EntryStatus::Posted,
                entry_type: EntryType::Standard,
            },
            PostedLine {
                account_id: rev,
                side: Side::Credit,
                amount: Cents(10_000),
                date: d(2025, 12, 10),
                status: EntryStatus::Posted,
                entry_type: EntryType::Standard,
            },
            PostedLine {
                account_id: exp_a,
                side: Side::Debit,
                amount: Cents(4_000),
                date: d(2025, 12, 15),
                status: EntryStatus::Posted,
                entry_type: EntryType::Standard,
            },
            PostedLine {
                account_id: cash,
                side: Side::Credit,
                amount: Cents(4_000),
                date: d(2025, 12, 15),
                status: EntryStatus::Posted,
                entry_type: EntryType::Standard,
            },
        ];

        let tb1 = ledger::trial_balance(&base_lines, &accounts, d(2025, 12, 31)).unwrap();
        let snap1 = compute_closing_snapshot(&tb1).unwrap();
        assert_eq!(snap1.net_income, Cents(6_000));
        assert_eq!(snap1.pl_nets_sha256.len(), 64);

        // Reordering accounts or renaming account numbers keeps the digest identical.
        let mut reordered = accounts.clone();
        reordered.reverse();
        reordered[0].number = "9999".into();
        let tb_reordered = ledger::trial_balance(&base_lines, &reordered, d(2025, 12, 31)).unwrap();
        assert_eq!(compute_closing_snapshot(&tb_reordered).unwrap(), snap1);

        // Balance-sheet-only entry on or before close_date leaves snapshot unchanged.
        let mut bs_lines = base_lines.clone();
        bs_lines.push(PostedLine {
            account_id: cash,
            side: Side::Debit,
            amount: Cents(5_000),
            date: d(2025, 12, 20),
            status: EntryStatus::Posted,
            entry_type: EntryType::Standard,
        });
        bs_lines.push(PostedLine {
            account_id: loan,
            side: Side::Credit,
            amount: Cents(5_000),
            date: d(2025, 12, 20),
            status: EntryStatus::Posted,
            entry_type: EntryType::Standard,
        });
        let tb_bs = ledger::trial_balance(&bs_lines, &accounts, d(2025, 12, 31)).unwrap();
        assert_eq!(compute_closing_snapshot(&tb_bs).unwrap(), snap1);

        // Net-income-neutral reclassification between exp_a and exp_b changes the digest.
        let mut reclass_lines = base_lines.clone();
        reclass_lines.push(PostedLine {
            account_id: exp_b,
            side: Side::Debit,
            amount: Cents(1_500),
            date: d(2025, 12, 28),
            status: EntryStatus::Posted,
            entry_type: EntryType::Standard,
        });
        reclass_lines.push(PostedLine {
            account_id: exp_a,
            side: Side::Credit,
            amount: Cents(1_500),
            date: d(2025, 12, 28),
            status: EntryStatus::Posted,
            entry_type: EntryType::Standard,
        });
        let tb_reclass = ledger::trial_balance(&reclass_lines, &accounts, d(2025, 12, 31)).unwrap();
        let snap_reclass = compute_closing_snapshot(&tb_reclass).unwrap();
        assert_eq!(snap_reclass.net_income, snap1.net_income);
        assert_ne!(snap_reclass.pl_nets_sha256, snap1.pl_nets_sha256);
    }

    #[test]
    fn validate_closing_entry_date_bounds_calendar_and_non_calendar_fiscal_years() {
        // Calendar FY (start month 1): close_date 2025-12-31 allows 2025-12-31 and 2026-01-01 only.
        assert!(validate_closing_entry_date(d(2025, 12, 31), d(2025, 12, 31), 1).is_ok());
        assert!(validate_closing_entry_date(d(2025, 12, 31), d(2026, 1, 1), 1).is_ok());
        assert_eq!(
            validate_closing_entry_date(d(2025, 12, 31), d(2025, 12, 30), 1)
                .unwrap_err()
                .code(),
            "invalid_closing_entry_date"
        );
        assert_eq!(
            validate_closing_entry_date(d(2025, 12, 31), d(2026, 1, 2), 1)
                .unwrap_err()
                .code(),
            "invalid_closing_entry_date"
        );

        // Non-calendar FY starting July 1 (month 7): FY25 ends 2025-06-30, next FY starts 2025-07-01.
        assert!(validate_closing_entry_date(d(2025, 6, 30), d(2025, 6, 30), 7).is_ok());
        assert!(validate_closing_entry_date(d(2025, 6, 30), d(2025, 7, 1), 7).is_ok());
        for bad in [d(2025, 6, 29), d(2025, 7, 2), d(2025, 7, 15), d(2026, 6, 30)] {
            assert_eq!(
                validate_closing_entry_date(d(2025, 6, 30), bad, 7).unwrap_err().code(),
                "invalid_closing_entry_date",
                "expected {bad} to be refused for FY ending 2025-06-30"
            );
        }

        // First day of non-calendar FY (2025-07-01): must be dated 2025-07-02 so it stays in FY26's
        // (2025-07-01, 2026-07-01] window instead of colliding with FY25's boundary on 2025-07-01.
        assert_eq!(
            validate_closing_entry_date(d(2025, 7, 1), d(2025, 7, 1), 7)
                .unwrap_err()
                .code(),
            "invalid_closing_entry_date"
        );
        assert!(validate_closing_entry_date(d(2025, 7, 1), d(2025, 7, 2), 7).is_ok());
        assert_eq!(
            validate_closing_entry_date(d(2025, 7, 1), d(2025, 7, 3), 7)
                .unwrap_err()
                .code(),
            "invalid_closing_entry_date"
        );

        // Mid-year close in non-calendar FY (2025-12-31): allows 2025-12-31 or 2026-01-01 only.
        assert!(validate_closing_entry_date(d(2025, 12, 31), d(2025, 12, 31), 7).is_ok());
        assert!(validate_closing_entry_date(d(2025, 12, 31), d(2026, 1, 1), 7).is_ok());
        assert_eq!(
            validate_closing_entry_date(d(2025, 12, 31), d(2026, 1, 2), 7)
                .unwrap_err()
                .code(),
            "invalid_closing_entry_date"
        );

        // Leap year FY ending Feb 29 (start month 3).
        assert!(validate_closing_entry_date(d(2024, 2, 29), d(2024, 2, 29), 3).is_ok());
        assert!(validate_closing_entry_date(d(2024, 2, 29), d(2024, 3, 1), 3).is_ok());
        assert_eq!(
            validate_closing_entry_date(d(2024, 2, 29), d(2024, 3, 2), 3)
                .unwrap_err()
                .code(),
            "invalid_closing_entry_date"
        );
    }
}
