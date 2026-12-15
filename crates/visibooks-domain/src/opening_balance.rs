//! Opening balances and opening balance version lineage rules.
//!
//! Pure domain rules with no I/O, no clock, and no database.

use std::fmt;
use std::str::FromStr;

use chrono::NaiveDate;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::Cents;
use crate::account::NormalBalance;
use crate::ledger::{JournalLine, LedgerError, Side};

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
    }
}
