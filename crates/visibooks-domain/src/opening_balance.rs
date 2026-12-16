//! Opening balances and opening balance version lineage rules.
//!
//! Pure domain rules with no I/O, no clock, and no database.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;
use std::str::FromStr;

use chrono::NaiveDate;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::Cents;
use crate::account::NormalBalance;
use crate::ledger::{AccountTotals, JournalLine, LedgerError, Side};

/// Canonical name of the system equity offset account for opening balances.
pub const OPENING_EQUITY_ACCOUNT_NAME: &str = "Opening Equity";

/// Standard end reason recorded when an active opening balance version is
/// superseded by a newer save.
pub const END_REASON_REPLACED: &str = "opening_balance_replaced";

/// Standard end reason recorded when an active opening balance version is
/// reset (e.g. legacy QBO cutover reset).
pub const END_REASON_RESET: &str = "opening_balance_reset";

/// How an opening balance version was produced.
///
/// `QboCutover` is retained for reading and importing historical Rails
/// versions; new cutover workflows are not carried over.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OpeningBalanceSource {
    Manual,
    CsvImport,
    QboCutover,
    Legacy,
}

impl OpeningBalanceSource {
    pub fn as_str(self) -> &'static str {
        match self {
            OpeningBalanceSource::Manual => "manual",
            OpeningBalanceSource::CsvImport => "csv_import",
            OpeningBalanceSource::QboCutover => "qbo_cutover",
            OpeningBalanceSource::Legacy => "legacy",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "manual" => OpeningBalanceSource::Manual,
            "csv_import" => OpeningBalanceSource::CsvImport,
            "qbo_cutover" => OpeningBalanceSource::QboCutover,
            "legacy" => OpeningBalanceSource::Legacy,
            _ => return None,
        })
    }
}

impl fmt::Display for OpeningBalanceSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for OpeningBalanceSource {
    type Err = ParseOpeningBalanceEnumError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| ParseOpeningBalanceEnumError {
            kind: "opening_balance_source",
            value: s.to_owned(),
        })
    }
}

/// Lifecycle state of an immutable opening balance version.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VersionLifecycleStatus {
    Active,
    Superseded,
    Reset,
}

impl VersionLifecycleStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            VersionLifecycleStatus::Active => "active",
            VersionLifecycleStatus::Superseded => "superseded",
            VersionLifecycleStatus::Reset => "reset",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "active" => VersionLifecycleStatus::Active,
            "superseded" => VersionLifecycleStatus::Superseded,
            "reset" => VersionLifecycleStatus::Reset,
            _ => return None,
        })
    }

    pub fn is_active(self) -> bool {
        matches!(self, VersionLifecycleStatus::Active)
    }

    pub fn is_terminal(self) -> bool {
        matches!(self, VersionLifecycleStatus::Superseded | VersionLifecycleStatus::Reset)
    }
}

impl fmt::Display for VersionLifecycleStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for VersionLifecycleStatus {
    type Err = ParseOpeningBalanceEnumError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| ParseOpeningBalanceEnumError {
            kind: "version_lifecycle_status",
            value: s.to_owned(),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("unknown {kind}: {value:?}")]
pub struct ParseOpeningBalanceEnumError {
    pub kind: &'static str,
    pub value: String,
}

/// One raw debit/credit line submitted when saving opening balances.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawOpeningLine {
    pub account_id: Uuid,
    pub debit: Cents,
    pub credit: Cents,
    pub memo: Option<String>,
}

/// System-computed balancing line to post to Opening Equity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlugLine {
    pub side: Side,
    pub amount: Cents,
}

/// Result of normalizing user-supplied opening balance lines and computing the
/// Opening Equity plug.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedOpeningLines {
    /// Non-zero, non-Opening-Equity lines in input order.
    pub lines: Vec<JournalLine>,
    /// Balancing plug to Opening Equity, or `None` when already balanced (or start-fresh).
    pub plug: Option<PlugLine>,
    /// Final balanced debit total (after applying `plug`).
    pub total_debits: Cents,
    /// Final balanced credit total (after applying `plug`).
    pub total_credits: Cents,
}

impl PreparedOpeningLines {
    /// True when no non-zero non-Opening-Equity lines remain ("start fresh").
    pub fn is_start_fresh(&self) -> bool {
        self.lines.is_empty()
    }

    /// Combines the user lines and optional Opening Equity plug into the final
    /// journal lines ready for validation and posting.
    pub fn into_journal_lines(mut self, opening_equity_account_id: Option<Uuid>) -> Vec<JournalLine> {
        if let Some(plug) = self.plug {
            let oe_id = opening_equity_account_id.expect("opening_equity_account_id required when plug is present");
            self.lines.push(JournalLine {
                account_id: oe_id,
                side: plug.side,
                amount: plug.amount,
                memo: None,
            });
        }
        self.lines
    }

    /// Non-consuming version of [`Self::into_journal_lines`].
    pub fn to_journal_lines(&self, opening_equity_account_id: Option<Uuid>) -> Vec<JournalLine> {
        self.clone().into_journal_lines(opening_equity_account_id)
    }
}

/// Normalizes opening balance lines and computes the Opening Equity plug:
///
/// - Rejects negative amounts (`NegativeAmount`) and lines with both debit and
///   credit positive (`BothDebitAndCredit`).
/// - Skips zero lines (`debit == 0 && credit == 0`).
/// - Skips any line targeting `opening_equity_account_id` (the system always
///   computes the Opening Equity plug).
/// - Computes `diff = total_debits - total_credits` using checked arithmetic;
///   if `diff > 0`, plugs a `Credit` of `diff` to Opening Equity; if `diff < 0`,
///   plugs a `Debit` of `-diff` to Opening Equity.
pub fn build_opening_lines(
    raw_lines: &[RawOpeningLine],
    opening_equity_account_id: Option<Uuid>,
) -> Result<PreparedOpeningLines, LedgerError> {
    let mut lines = Vec::with_capacity(raw_lines.len());
    let mut total_debits = Cents::ZERO;
    let mut total_credits = Cents::ZERO;

    for (idx, raw) in raw_lines.iter().enumerate() {
        if raw.debit.is_negative() {
            return Err(LedgerError::NegativeAmount {
                line: idx,
                amount: raw.debit,
            });
        }
        if raw.credit.is_negative() {
            return Err(LedgerError::NegativeAmount {
                line: idx,
                amount: raw.credit,
            });
        }
        if raw.debit.is_positive() && raw.credit.is_positive() {
            return Err(LedgerError::BothDebitAndCredit { line: idx });
        }
        if raw.debit.is_zero() && raw.credit.is_zero() {
            continue;
        }
        if opening_equity_account_id == Some(raw.account_id) {
            continue;
        }

        if raw.debit.is_positive() {
            total_debits = total_debits.checked_add(raw.debit).ok_or(LedgerError::AmountOverflow)?;
            lines.push(JournalLine::debit(raw.account_id, raw.debit, raw.memo.clone()));
        } else {
            total_credits = total_credits
                .checked_add(raw.credit)
                .ok_or(LedgerError::AmountOverflow)?;
            lines.push(JournalLine::credit(raw.account_id, raw.credit, raw.memo.clone()));
        }
    }

    // Both `total_debits` and `total_credits` are in `0..=i64::MAX`, so
    // `total_debits - total_credits` always fits in `i64` without overflow.
    let diff = total_debits - total_credits;
    let (plug, final_total) = if diff.is_positive() {
        (
            Some(PlugLine {
                side: Side::Credit,
                amount: diff,
            }),
            total_debits,
        )
    } else if diff.is_negative() {
        (
            Some(PlugLine {
                side: Side::Debit,
                amount: -diff,
            }),
            total_credits,
        )
    } else {
        (None, total_debits)
    };

    debug_assert!(
        !lines.is_empty() || plug.is_none(),
        "start-fresh must never produce a plug line"
    );

    Ok(PreparedOpeningLines {
        lines,
        plug,
        total_debits: final_total,
        total_credits: final_total,
    })
}

/// Converts a signed CSV import balance into `(debit, credit)` using the
/// account's normal balance side:
/// - Positive amounts post to the account's normal side.
/// - Negative amounts post to the opposite side.
/// - Zero returns `Ok(None)` (caller skips zero rows).
pub fn amount_to_debit_credit(
    normal_balance: NormalBalance,
    amount: Cents,
) -> Result<Option<(Cents, Cents)>, LedgerError> {
    if amount.is_zero() {
        return Ok(None);
    }
    let abs = Cents(amount.0.checked_abs().ok_or(LedgerError::AmountOverflow)?);
    let pair = match (normal_balance, amount.is_positive()) {
        (NormalBalance::Debit, true) | (NormalBalance::Credit, false) => (abs, Cents::ZERO),
        (NormalBalance::Credit, true) | (NormalBalance::Debit, false) => (Cents::ZERO, abs),
    };
    Ok(Some(pair))
}

/// Returns `Some((old_date, new_date))` when changing `ledger_start_date` moves
/// the ledger boundary forward, requiring a check for orphaned normal entries
/// in `[old_date, new_date)`.
pub fn forward_start_date_shift(
    previous_start_date: Option<NaiveDate>,
    new_start_date: NaiveDate,
) -> Option<(NaiveDate, NaiveDate)> {
    let old = previous_start_date?;
    (new_start_date > old).then_some((old, new_start_date))
}

/// Canonical opening entry memo matching Rails (`"Opening balances as of YYYY-MM-DD"`).
pub fn opening_entry_memo(start_date: NaiveDate) -> String {
    format!("Opening balances as of {start_date}")
}

/// Net signed debit (`debit - credit`) per account across `lines`, omitting
/// accounts whose lines net to zero.
pub fn net_debits_by_account(lines: &[JournalLine]) -> Result<BTreeMap<Uuid, Cents>, LedgerError> {
    let mut totals: BTreeMap<Uuid, Cents> = BTreeMap::new();
    for line in lines {
        let signed = match line.side {
            Side::Debit => line.amount,
            Side::Credit => Cents::ZERO
                .checked_sub(line.amount)
                .ok_or(LedgerError::AmountOverflow)?,
        };
        let entry = totals.entry(line.account_id).or_insert(Cents::ZERO);
        *entry = entry.checked_add(signed).ok_or(LedgerError::AmountOverflow)?;
    }
    totals.retain(|_, v| !v.is_zero());
    Ok(totals)
}

/// Returns `true` when saving `(new_start_date, new_lines)` would leave both
/// the ledger start date and every account's net opening balance unchanged.
pub fn is_no_change(
    previous_start_date: Option<NaiveDate>,
    new_start_date: NaiveDate,
    existing_lines: &[JournalLine],
    new_lines: &[JournalLine],
) -> Result<bool, LedgerError> {
    if previous_start_date != Some(new_start_date) {
        return Ok(false);
    }
    Ok(net_debits_by_account(existing_lines)? == net_debits_by_account(new_lines)?)
}

/// Compact metadata for a closed accounting period used to check whether an
/// opening-balance change would alter closed history.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClosedPeriodInfo {
    pub id: Uuid,
    pub name: String,
    pub start_date: NaiveDate,
    pub end_date: NaiveDate,
}

impl ClosedPeriodInfo {
    pub fn contains(&self, date: NaiveDate) -> bool {
        self.start_date <= date && date <= self.end_date
    }
}

/// Why a closed period refuses an opening-balance save.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClosedPeriodConflictReason {
    /// The target `ledger_start_date` falls inside this closed period.
    StartDateInClosedPeriod,
    /// The existing opening entry belongs to this closed period and would be reversed/replaced.
    ExistingOpeningInClosedPeriod,
    /// Cumulative balances as of this closed period's `end_date` would change.
    BalancesWouldChange,
}

/// First closed period that would be altered by an opening-balance save.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClosedPeriodConflict {
    pub period: ClosedPeriodInfo,
    pub reason: ClosedPeriodConflictReason,
}

/// Checks whether saving opening balances on `new_start_date` with `new_lines`
/// would post into or alter the balances of any closed period.
///
/// Refuses when:
/// 1. `new_start_date` falls inside a closed period;
/// 2. an existing opening entry belongs to (or falls inside) a closed period; or
/// 3. any closed period's cumulative balances as of `period.end_date` would
///    change (`-existing_lines` if `existing_date <= end_date` plus
///    `+new_lines` if `new_start_date <= end_date` is non-zero for any account).
pub fn check_closed_period_conflict(
    closed_periods: &[ClosedPeriodInfo],
    existing_opening: Option<(Uuid, NaiveDate, &[JournalLine])>,
    new_start_date: NaiveDate,
    new_lines: &[JournalLine],
) -> Result<Option<ClosedPeriodConflict>, LedgerError> {
    for period in closed_periods {
        if period.contains(new_start_date) {
            return Ok(Some(ClosedPeriodConflict {
                period: period.clone(),
                reason: ClosedPeriodConflictReason::StartDateInClosedPeriod,
            }));
        }
    }

    if let Some((existing_period_id, existing_date, _)) = existing_opening {
        for period in closed_periods {
            if existing_period_id == period.id || period.contains(existing_date) {
                return Ok(Some(ClosedPeriodConflict {
                    period: period.clone(),
                    reason: ClosedPeriodConflictReason::ExistingOpeningInClosedPeriod,
                }));
            }
        }
    }

    for period in closed_periods {
        let mut delta: BTreeMap<Uuid, Cents> = BTreeMap::new();
        if let Some((_, existing_date, existing_lines)) = existing_opening
            && existing_date <= period.end_date
        {
            for line in existing_lines {
                // Removing/reversing the old opening entry flips its sign.
                let signed = match line.side {
                    Side::Debit => Cents::ZERO
                        .checked_sub(line.amount)
                        .ok_or(LedgerError::AmountOverflow)?,
                    Side::Credit => line.amount,
                };
                let entry = delta.entry(line.account_id).or_insert(Cents::ZERO);
                *entry = entry.checked_add(signed).ok_or(LedgerError::AmountOverflow)?;
            }
        }
        if new_start_date <= period.end_date {
            for line in new_lines {
                let signed = match line.side {
                    Side::Debit => line.amount,
                    Side::Credit => Cents::ZERO
                        .checked_sub(line.amount)
                        .ok_or(LedgerError::AmountOverflow)?,
                };
                let entry = delta.entry(line.account_id).or_insert(Cents::ZERO);
                *entry = entry.checked_add(signed).ok_or(LedgerError::AmountOverflow)?;
            }
        }
        if delta.values().any(|d| !d.is_zero()) {
            return Ok(Some(ClosedPeriodConflict {
                period: period.clone(),
                reason: ClosedPeriodConflictReason::BalancesWouldChange,
            }));
        }
    }

    Ok(None)
}

/// Returns `true` when changing opening balances at `ledger_start_date` (or
/// modifying `existing_opening`) is blocked by a closed period covering or
/// following that date.
pub fn has_blocking_closed_period(
    closed_periods: &[ClosedPeriodInfo],
    ledger_start_date: Option<NaiveDate>,
    existing_opening: Option<(Uuid, NaiveDate)>,
) -> bool {
    closed_periods.iter().any(|p| {
        let blocks_start = ledger_start_date.is_some_and(|start| p.end_date >= start);
        let blocks_existing = existing_opening.is_some_and(|(pid, date)| p.id == pid || p.end_date >= date);
        blocks_start || blocks_existing
    })
}

/// Account metadata needed to compute per-account opening-balance changes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpeningBalanceAccount {
    pub id: Uuid,
    pub number: String,
    pub name: String,
    pub normal_balance: NormalBalance,
}

/// Per-account balance effect of an opening-balance save, signed in each
/// account's normal direction (`debit - credit` for debit-normal accounts,
/// `credit - debit` for credit-normal accounts).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountBalanceChange {
    pub account_id: Uuid,
    pub account_number: String,
    pub account_name: String,
    pub normal_balance: NormalBalance,
    pub before: Cents,
    pub after: Cents,
    pub delta: Cents,
}

/// Computes the per-account balance changes between `before_totals` and
/// `after_totals`, returning only accounts whose balance moved (`delta != 0`),
/// sorted deterministically by `(account_number, account_id)`.
pub fn compute_balance_changes(
    before_totals: &BTreeMap<Uuid, AccountTotals>,
    after_totals: &BTreeMap<Uuid, AccountTotals>,
    accounts: &[OpeningBalanceAccount],
) -> Result<Vec<AccountBalanceChange>, LedgerError> {
    let by_id: HashMap<Uuid, &OpeningBalanceAccount> = accounts.iter().map(|a| (a.id, a)).collect();

    let mut ids: BTreeSet<Uuid> = BTreeSet::new();
    ids.extend(before_totals.keys().copied());
    ids.extend(after_totals.keys().copied());

    let mut changes = Vec::new();
    for account_id in ids {
        let before_t = before_totals.get(&account_id).copied().unwrap_or(AccountTotals {
            account_id,
            debit: Cents::ZERO,
            credit: Cents::ZERO,
        });
        let after_t = after_totals.get(&account_id).copied().unwrap_or(AccountTotals {
            account_id,
            debit: Cents::ZERO,
            credit: Cents::ZERO,
        });

        let acct = by_id
            .get(&account_id)
            .ok_or(LedgerError::UnknownAccount { account_id })?;
        let before = acct.normal_balance.signed_balance(before_t.debit, before_t.credit);
        let after = acct.normal_balance.signed_balance(after_t.debit, after_t.credit);
        let delta = after.checked_sub(before).ok_or(LedgerError::AmountOverflow)?;
        if delta.is_zero() {
            continue;
        }
        changes.push(AccountBalanceChange {
            account_id,
            account_number: acct.number.clone(),
            account_name: acct.name.clone(),
            normal_balance: acct.normal_balance,
            before,
            after,
            delta,
        });
    }

    changes.sort_by(|a, b| {
        a.account_number
            .cmp(&b.account_number)
            .then_with(|| a.account_id.cmp(&b.account_id))
    });

    Ok(changes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::{JournalEntry, validate_entry};
    use proptest::prelude::*;

    fn d(y: i32, m: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, day).unwrap()
    }

    #[test]
    fn source_and_lifecycle_round_trip() {
        for s in [
            OpeningBalanceSource::Manual,
            OpeningBalanceSource::CsvImport,
            OpeningBalanceSource::QboCutover,
            OpeningBalanceSource::Legacy,
        ] {
            assert_eq!(OpeningBalanceSource::parse(s.as_str()), Some(s));
            assert_eq!(s.as_str().parse::<OpeningBalanceSource>().unwrap(), s);
        }
        assert_eq!(OpeningBalanceSource::parse("bogus"), None);

        for st in [
            VersionLifecycleStatus::Active,
            VersionLifecycleStatus::Superseded,
            VersionLifecycleStatus::Reset,
        ] {
            assert_eq!(VersionLifecycleStatus::parse(st.as_str()), Some(st));
            assert_eq!(st.as_str().parse::<VersionLifecycleStatus>().unwrap(), st);
        }
        assert!(VersionLifecycleStatus::Active.is_active());
        assert!(!VersionLifecycleStatus::Active.is_terminal());
        assert!(VersionLifecycleStatus::Superseded.is_terminal());
        assert!(VersionLifecycleStatus::Reset.is_terminal());
        assert_eq!(VersionLifecycleStatus::parse("bogus"), None);
    }

    #[test]
    fn plugs_credit_offset_to_opening_equity() {
        let cash = Uuid::new_v4();
        let ar = Uuid::new_v4();
        let ap = Uuid::new_v4();
        let oe = Uuid::new_v4();

        let prepared = build_opening_lines(
            &[
                RawOpeningLine {
                    account_id: cash,
                    debit: Cents(50_000),
                    credit: Cents::ZERO,
                    memo: None,
                },
                RawOpeningLine {
                    account_id: ar,
                    debit: Cents(12_000),
                    credit: Cents::ZERO,
                    memo: None,
                },
                RawOpeningLine {
                    account_id: ap,
                    debit: Cents::ZERO,
                    credit: Cents(8_000),
                    memo: None,
                },
            ],
            Some(oe),
        )
        .unwrap();

        assert!(!prepared.is_start_fresh());
        assert_eq!(
            prepared.plug,
            Some(PlugLine {
                side: Side::Credit,
                amount: Cents(54_000),
            })
        );
        assert_eq!(prepared.total_debits, Cents(62_000));
        assert_eq!(prepared.total_credits, Cents(62_000));

        let lines = prepared.into_journal_lines(Some(oe));
        assert_eq!(lines.len(), 4);
        assert_eq!(lines[3].account_id, oe);
        assert_eq!(lines[3].side, Side::Credit);
        assert_eq!(lines[3].amount, Cents(54_000));
    }

    #[test]
    fn plugs_debit_offset_when_credits_exceed_debits() {
        let ap = Uuid::new_v4();
        let oe = Uuid::new_v4();

        let prepared = build_opening_lines(
            &[RawOpeningLine {
                account_id: ap,
                debit: Cents::ZERO,
                credit: Cents(25_000),
                memo: None,
            }],
            Some(oe),
        )
        .unwrap();

        assert_eq!(
            prepared.plug,
            Some(PlugLine {
                side: Side::Debit,
                amount: Cents(25_000),
            })
        );
        let lines = prepared.into_journal_lines(Some(oe));
        assert_eq!(lines.len(), 2);
        let entry = JournalEntry::new(d(2026, 1, 1), None, lines);
        assert!(validate_entry(&entry).is_ok());
    }

    #[test]
    fn skips_zero_lines_and_user_supplied_opening_equity() {
        let cash = Uuid::new_v4();
        let ap = Uuid::new_v4();
        let oe = Uuid::new_v4();

        let prepared = build_opening_lines(
            &[
                RawOpeningLine {
                    account_id: cash,
                    debit: Cents(10_000),
                    credit: Cents::ZERO,
                    memo: None,
                },
                RawOpeningLine {
                    account_id: oe,
                    debit: Cents::ZERO,
                    credit: Cents(99_999),
                    memo: None,
                },
                RawOpeningLine {
                    account_id: Uuid::new_v4(),
                    debit: Cents::ZERO,
                    credit: Cents::ZERO,
                    memo: None,
                },
                RawOpeningLine {
                    account_id: ap,
                    debit: Cents::ZERO,
                    credit: Cents(5_000),
                    memo: None,
                },
            ],
            Some(oe),
        )
        .unwrap();

        assert_eq!(prepared.lines.len(), 2);
        assert_eq!(
            prepared.plug,
            Some(PlugLine {
                side: Side::Credit,
                amount: Cents(5_000),
            })
        );
    }

    #[test]
    fn balanced_lines_need_no_plug_and_empty_is_start_fresh() {
        let cash = Uuid::new_v4();
        let ap = Uuid::new_v4();
        let oe = Uuid::new_v4();

        let balanced = build_opening_lines(
            &[
                RawOpeningLine {
                    account_id: cash,
                    debit: Cents(10_000),
                    credit: Cents::ZERO,
                    memo: None,
                },
                RawOpeningLine {
                    account_id: ap,
                    debit: Cents::ZERO,
                    credit: Cents(10_000),
                    memo: None,
                },
            ],
            Some(oe),
        )
        .unwrap();
        assert_eq!(balanced.plug, None);
        assert!(!balanced.is_start_fresh());
        assert_eq!(balanced.into_journal_lines(None).len(), 2);

        let only_oe_and_zero = build_opening_lines(
            &[
                RawOpeningLine {
                    account_id: oe,
                    debit: Cents::ZERO,
                    credit: Cents(10_000),
                    memo: None,
                },
                RawOpeningLine {
                    account_id: cash,
                    debit: Cents::ZERO,
                    credit: Cents::ZERO,
                    memo: None,
                },
            ],
            Some(oe),
        )
        .unwrap();
        assert!(only_oe_and_zero.is_start_fresh());
        assert_eq!(only_oe_and_zero.plug, None);
    }

    #[test]
    fn refuses_negative_and_both_sides_and_overflow() {
        let a = Uuid::new_v4();
        assert_eq!(
            build_opening_lines(
                &[RawOpeningLine {
                    account_id: a,
                    debit: Cents(-1),
                    credit: Cents::ZERO,
                    memo: None,
                }],
                None,
            )
            .unwrap_err(),
            LedgerError::NegativeAmount {
                line: 0,
                amount: Cents(-1),
            }
        );

        assert_eq!(
            build_opening_lines(
                &[RawOpeningLine {
                    account_id: a,
                    debit: Cents(100),
                    credit: Cents(50),
                    memo: None,
                }],
                None,
            )
            .unwrap_err(),
            LedgerError::BothDebitAndCredit { line: 0 }
        );

        assert_eq!(
            build_opening_lines(
                &[
                    RawOpeningLine {
                        account_id: a,
                        debit: Cents(i64::MAX),
                        credit: Cents::ZERO,
                        memo: None,
                    },
                    RawOpeningLine {
                        account_id: a,
                        debit: Cents(1),
                        credit: Cents::ZERO,
                        memo: None,
                    },
                ],
                None,
            )
            .unwrap_err(),
            LedgerError::AmountOverflow
        );
    }

    #[test]
    fn csv_amount_maps_to_normal_side() {
        assert_eq!(amount_to_debit_credit(NormalBalance::Debit, Cents::ZERO).unwrap(), None);
        assert_eq!(
            amount_to_debit_credit(NormalBalance::Debit, Cents(500)).unwrap(),
            Some((Cents(500), Cents::ZERO))
        );
        assert_eq!(
            amount_to_debit_credit(NormalBalance::Debit, Cents(-500)).unwrap(),
            Some((Cents::ZERO, Cents(500)))
        );
        assert_eq!(
            amount_to_debit_credit(NormalBalance::Credit, Cents(500)).unwrap(),
            Some((Cents::ZERO, Cents(500)))
        );
        assert_eq!(
            amount_to_debit_credit(NormalBalance::Credit, Cents(-500)).unwrap(),
            Some((Cents(500), Cents::ZERO))
        );
        assert_eq!(
            amount_to_debit_credit(NormalBalance::Debit, Cents(i64::MIN)).unwrap_err(),
            LedgerError::AmountOverflow
        );
    }

    #[test]
    fn forward_start_date_shift_detection() {
        assert_eq!(forward_start_date_shift(None, d(2026, 1, 1)), None);
        assert_eq!(forward_start_date_shift(Some(d(2026, 1, 1)), d(2026, 1, 1)), None);
        assert_eq!(forward_start_date_shift(Some(d(2026, 1, 1)), d(2025, 12, 1)), None);
        assert_eq!(
            forward_start_date_shift(Some(d(2026, 1, 1)), d(2026, 2, 1)),
            Some((d(2026, 1, 1), d(2026, 2, 1)))
        );
    }

    #[test]
    fn no_change_detects_identical_balances_and_dates() {
        let cash = Uuid::from_u128(1);
        let ap = Uuid::from_u128(2);
        let oe = Uuid::from_u128(3);

        let lines_a = vec![
            JournalLine::debit(cash, Cents(50_000), None),
            JournalLine::credit(ap, Cents(8_000), None),
            JournalLine::credit(oe, Cents(42_000), None),
        ];
        // Same net balances in a different order.
        let lines_a_reordered = vec![
            JournalLine::credit(ap, Cents(8_000), None),
            JournalLine::debit(cash, Cents(50_000), None),
            JournalLine::credit(oe, Cents(42_000), None),
        ];
        let lines_b = vec![
            JournalLine::debit(cash, Cents(60_000), None),
            JournalLine::credit(ap, Cents(8_000), None),
            JournalLine::credit(oe, Cents(52_000), None),
        ];

        // First-ever save (even start-fresh) is never no_change.
        assert!(!is_no_change(None, d(2026, 1, 1), &[], &[]).unwrap());
        // Repeating start-fresh on the same date is no_change.
        assert!(is_no_change(Some(d(2026, 1, 1)), d(2026, 1, 1), &[], &[]).unwrap());
        // Moving start-fresh date is a change.
        assert!(!is_no_change(Some(d(2026, 1, 1)), d(2025, 12, 1), &[], &[]).unwrap());
        // Identical balances on same date (even reordered) -> no_change.
        assert!(is_no_change(Some(d(2026, 1, 1)), d(2026, 1, 1), &lines_a, &lines_a_reordered).unwrap());
        // Different date -> change.
        assert!(!is_no_change(Some(d(2026, 1, 1)), d(2025, 12, 1), &lines_a, &lines_a).unwrap());
        // Different amounts -> change.
        assert!(!is_no_change(Some(d(2026, 1, 1)), d(2026, 1, 1), &lines_a, &lines_b).unwrap());
    }

    #[test]
    fn closed_period_conflict_detects_start_date_existing_and_downstream_periods() {
        let cash = Uuid::from_u128(1);
        let oe = Uuid::from_u128(2);
        let dec = ClosedPeriodInfo {
            id: Uuid::from_u128(10),
            name: "December 2025".into(),
            start_date: d(2025, 12, 1),
            end_date: d(2025, 12, 31),
        };
        let jan = ClosedPeriodInfo {
            id: Uuid::from_u128(11),
            name: "January 2026".into(),
            start_date: d(2026, 1, 1),
            end_date: d(2026, 1, 31),
        };
        let feb = ClosedPeriodInfo {
            id: Uuid::from_u128(12),
            name: "February 2026".into(),
            start_date: d(2026, 2, 1),
            end_date: d(2026, 2, 28),
        };

        let old_lines = vec![
            JournalLine::debit(cash, Cents(50_000), None),
            JournalLine::credit(oe, Cents(50_000), None),
        ];
        let new_lines = vec![
            JournalLine::debit(cash, Cents(60_000), None),
            JournalLine::credit(oe, Cents(60_000), None),
        ];

        // Start date falls in closed Jan 2026.
        let c = check_closed_period_conflict(
            std::slice::from_ref(&jan),
            Some((jan.id, d(2026, 1, 1), &old_lines)),
            d(2026, 1, 1),
            &new_lines,
        )
        .unwrap()
        .unwrap();
        assert_eq!(c.period.id, jan.id);
        assert_eq!(c.reason, ClosedPeriodConflictReason::StartDateInClosedPeriod);

        // Moving start date to open Dec 2025 while existing entry is in closed Jan 2026 -> refused.
        let c = check_closed_period_conflict(
            std::slice::from_ref(&jan),
            Some((jan.id, d(2026, 1, 1), &old_lines)),
            d(2025, 12, 1),
            &new_lines,
        )
        .unwrap()
        .unwrap();
        assert_eq!(c.period.id, jan.id);
        assert_eq!(c.reason, ClosedPeriodConflictReason::ExistingOpeningInClosedPeriod);

        // Jan 2026 is open, Feb 2026 is closed: changing balances alters Feb 2026 -> refused.
        let c = check_closed_period_conflict(
            std::slice::from_ref(&feb),
            Some((jan.id, d(2026, 1, 1), &old_lines)),
            d(2026, 1, 1),
            &new_lines,
        )
        .unwrap()
        .unwrap();
        assert_eq!(c.period.id, feb.id);
        assert_eq!(c.reason, ClosedPeriodConflictReason::BalancesWouldChange);

        // Only earlier Dec 2025 is closed; Jan 2026 is open -> allowed.
        assert_eq!(
            check_closed_period_conflict(
                std::slice::from_ref(&dec),
                Some((jan.id, d(2026, 1, 1), &old_lines)),
                d(2026, 1, 1),
                &new_lines,
            )
            .unwrap(),
            None
        );

        // has_blocking_closed_period agrees with the above.
        assert!(has_blocking_closed_period(
            std::slice::from_ref(&jan),
            Some(d(2026, 1, 1)),
            Some((jan.id, d(2026, 1, 1))),
        ));
        assert!(has_blocking_closed_period(
            std::slice::from_ref(&feb),
            Some(d(2026, 1, 1)),
            Some((jan.id, d(2026, 1, 1))),
        ));
        assert!(!has_blocking_closed_period(
            std::slice::from_ref(&dec),
            Some(d(2026, 1, 1)),
            Some((jan.id, d(2026, 1, 1))),
        ));
    }

    #[test]
    fn compute_balance_changes_signs_by_normal_side_and_omits_unchanged() {
        let cash = Uuid::from_u128(1);
        let ap = Uuid::from_u128(2);
        let oe = Uuid::from_u128(3);
        let rev = Uuid::from_u128(4);

        let accts = vec![
            OpeningBalanceAccount {
                id: cash,
                number: "1010".into(),
                name: "Cash".into(),
                normal_balance: NormalBalance::Debit,
            },
            OpeningBalanceAccount {
                id: ap,
                number: "2000".into(),
                name: "Accounts Payable".into(),
                normal_balance: NormalBalance::Credit,
            },
            OpeningBalanceAccount {
                id: oe,
                number: "3010".into(),
                name: "Opening Equity".into(),
                normal_balance: NormalBalance::Credit,
            },
            OpeningBalanceAccount {
                id: rev,
                number: "4000".into(),
                name: "Revenue".into(),
                normal_balance: NormalBalance::Credit,
            },
        ];

        let mut before = BTreeMap::new();
        before.insert(
            cash,
            AccountTotals {
                account_id: cash,
                debit: Cents(60_000),
                credit: Cents::ZERO,
            },
        );
        before.insert(
            ap,
            AccountTotals {
                account_id: ap,
                debit: Cents::ZERO,
                credit: Cents(8_000),
            },
        );
        before.insert(
            oe,
            AccountTotals {
                account_id: oe,
                debit: Cents::ZERO,
                credit: Cents(42_000),
            },
        );
        before.insert(
            rev,
            AccountTotals {
                account_id: rev,
                debit: Cents::ZERO,
                credit: Cents(10_000),
            },
        );

        let mut after = before.clone();
        // Reverse old opening (Cash -50k, AP -8k, OE -42k) and post new (Cash +70k, AP +5k, OE +65k).
        after.get_mut(&cash).unwrap().debit = Cents(130_000);
        after.get_mut(&cash).unwrap().credit = Cents(50_000);
        after.get_mut(&ap).unwrap().debit = Cents(8_000);
        after.get_mut(&ap).unwrap().credit = Cents(13_000);
        after.get_mut(&oe).unwrap().debit = Cents(42_000);
        after.get_mut(&oe).unwrap().credit = Cents(107_000);

        let changes = compute_balance_changes(&before, &after, &accts).unwrap();
        assert_eq!(changes.len(), 3);
        assert_eq!(changes[0].account_id, cash);
        assert_eq!(changes[0].before, Cents(60_000));
        assert_eq!(changes[0].after, Cents(80_000));
        assert_eq!(changes[0].delta, Cents(20_000));

        assert_eq!(changes[1].account_id, ap);
        assert_eq!(changes[1].before, Cents(8_000));
        assert_eq!(changes[1].after, Cents(5_000));
        assert_eq!(changes[1].delta, Cents(-3_000));

        assert_eq!(changes[2].account_id, oe);
        assert_eq!(changes[2].before, Cents(42_000));
        assert_eq!(changes[2].after, Cents(65_000));
        assert_eq!(changes[2].delta, Cents(23_000));
    }

    proptest! {
        #[test]
        fn built_opening_lines_are_always_start_fresh_or_valid_balanced_entry(
            raw in prop::collection::vec((0u8..5, prop::bool::ANY, 0i64..1_000_000_000i64), 0..25)
        ) {
            let accounts = [
                Uuid::from_u128(1),
                Uuid::from_u128(2),
                Uuid::from_u128(3),
                Uuid::from_u128(4),
                Uuid::from_u128(5), // Opening Equity
            ];
            let oe = accounts[4];

            let inputs: Vec<RawOpeningLine> = raw
                .into_iter()
                .map(|(acct_idx, is_debit, amt)| RawOpeningLine {
                    account_id: accounts[acct_idx as usize],
                    debit: if is_debit { Cents(amt) } else { Cents::ZERO },
                    credit: if is_debit { Cents::ZERO } else { Cents(amt) },
                    memo: None,
                })
                .collect();

            let prepared = build_opening_lines(&inputs, Some(oe)).unwrap();
            prop_assert_eq!(prepared.total_debits, prepared.total_credits);

            if prepared.is_start_fresh() {
                prop_assert!(prepared.plug.is_none());
                prop_assert_eq!(prepared.total_debits, Cents::ZERO);
            } else {
                let total = prepared.total_debits;
                let lines = prepared.into_journal_lines(Some(oe));
                prop_assert!(lines.len() >= 2);
                let entry = JournalEntry::new(d(2026, 1, 1), None, lines);
                let validated = validate_entry(&entry).unwrap();
                prop_assert_eq!(validated.debits, total);
                prop_assert_eq!(validated.credits, total);
            }
        }

        #[test]
        fn balance_changes_preserve_double_entry_zero_net_debit_delta(
            old_raw in prop::collection::vec((0u8..4, prop::bool::ANY, 0i64..100_000i64), 0..10),
            new_raw in prop::collection::vec((0u8..4, prop::bool::ANY, 0i64..100_000i64), 0..10),
        ) {
            let accts = vec![
                OpeningBalanceAccount {
                    id: Uuid::from_u128(1),
                    number: "1010".into(),
                    name: "Cash".into(),
                    normal_balance: NormalBalance::Debit,
                },
                OpeningBalanceAccount {
                    id: Uuid::from_u128(2),
                    number: "1100".into(),
                    name: "AR".into(),
                    normal_balance: NormalBalance::Debit,
                },
                OpeningBalanceAccount {
                    id: Uuid::from_u128(3),
                    number: "2000".into(),
                    name: "AP".into(),
                    normal_balance: NormalBalance::Credit,
                },
                OpeningBalanceAccount {
                    id: Uuid::from_u128(4),
                    number: "2100".into(),
                    name: "Loan".into(),
                    normal_balance: NormalBalance::Credit,
                },
                OpeningBalanceAccount {
                    id: Uuid::from_u128(5),
                    number: "3010".into(),
                    name: "Opening Equity".into(),
                    normal_balance: NormalBalance::Credit,
                },
            ];
            let oe = accts[4].id;

            let to_raw = |v: Vec<(u8, bool, i64)>| -> Vec<RawOpeningLine> {
                v.into_iter()
                    .map(|(i, is_dr, amt)| RawOpeningLine {
                        account_id: accts[i as usize].id,
                        debit: if is_dr { Cents(amt) } else { Cents::ZERO },
                        credit: if is_dr { Cents::ZERO } else { Cents(amt) },
                        memo: None,
                    })
                    .collect()
            };

            let old_lines = build_opening_lines(&to_raw(old_raw), Some(oe))
                .unwrap()
                .into_journal_lines(Some(oe));
            let new_lines = build_opening_lines(&to_raw(new_raw), Some(oe))
                .unwrap()
                .into_journal_lines(Some(oe));

            let mut before: BTreeMap<Uuid, AccountTotals> = BTreeMap::new();
            for l in &old_lines {
                let t = before.entry(l.account_id).or_insert(AccountTotals {
                    account_id: l.account_id,
                    debit: Cents::ZERO,
                    credit: Cents::ZERO,
                });
                match l.side {
                    Side::Debit => t.debit += l.amount,
                    Side::Credit => t.credit += l.amount,
                }
            }

            // Simulate reversal of old_lines + posting of new_lines.
            let mut after = before.clone();
            for l in &old_lines {
                let t = after.entry(l.account_id).or_insert(AccountTotals {
                    account_id: l.account_id,
                    debit: Cents::ZERO,
                    credit: Cents::ZERO,
                });
                match l.side {
                    Side::Debit => t.credit += l.amount,
                    Side::Credit => t.debit += l.amount,
                }
            }
            for l in &new_lines {
                let t = after.entry(l.account_id).or_insert(AccountTotals {
                    account_id: l.account_id,
                    debit: Cents::ZERO,
                    credit: Cents::ZERO,
                });
                match l.side {
                    Side::Debit => t.debit += l.amount,
                    Side::Credit => t.credit += l.amount,
                }
            }

            let changes = compute_balance_changes(&before, &after, &accts).unwrap();

            // Convert every normal-signed delta back to signed debit delta: must sum to 0!
            let net_debit_delta: i64 = changes
                .iter()
                .map(|c| match c.normal_balance {
                    NormalBalance::Debit => c.delta.0,
                    NormalBalance::Credit => -c.delta.0,
                })
                .sum();
            prop_assert_eq!(net_debit_delta, 0);

            // is_no_change matches changes.is_empty() when dates are equal.
            let same = is_no_change(Some(d(2026, 1, 1)), d(2026, 1, 1), &old_lines, &new_lines).unwrap();
            prop_assert_eq!(same, changes.is_empty());
        }
    }
}
