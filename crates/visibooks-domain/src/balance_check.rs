//! Pure rules for recorded statement / feed-sync balance checks (issue #287).
//!
//! No I/O, no clock, and no database. A balance check records an external
//! closing balance observation `(account, check_date, expected_cents, source)`
//! without ever posting to the ledger. Expected balances use each account's
//! normal-balance sign convention (matching `account.get`, `report.trial_balance`,
//! `report.general_ledger`, and `reconciliation.ending_balance_cents`: positive
//! cash balance on a bank asset; positive amount owed on a credit-card
//! liability).

use std::collections::HashMap;
use std::fmt;

use chrono::NaiveDate;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::Cents;
use crate::account::NormalBalance;
use crate::feed_csv::FingerprintedRow;
use crate::invariants::{CheckFailure, CheckOutcome, Severity, format_dollars};
use crate::ledger::{EntryStatus, PostedLine, Side};

/// Canonical invariant check name for recorded statement/feed balance checks.
pub const CHECK_STATEMENT_BALANCE_CHECKS: &str = "statement_balance_checks";

/// Guidance strings shared between invariant failures and `report.exceptions`.
pub const WHY_BALANCE_CHECK_MISMATCH: &str = "A recorded statement or feed closing balance does not equal the posted ledger balance on that date. \
     Transactions may be missing, duplicated, misdated, or still sitting in the bank inbox.";
pub const NEXT_STEP_BALANCE_CHECK_MISMATCH: &str = "Compare account activity through the check date against the statement, post or fix missing entries, \
     or dismiss the check if the difference is an explained timing item.";

/// Origin of a recorded balance check.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BalanceCheckSource {
    #[default]
    Statement,
    FeedSync,
    CsvUpload,
}

impl BalanceCheckSource {
    pub const fn as_str(self) -> &'static str {
        match self {
            BalanceCheckSource::Statement => "statement",
            BalanceCheckSource::FeedSync => "feed_sync",
            BalanceCheckSource::CsvUpload => "csv_upload",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "statement" => Some(BalanceCheckSource::Statement),
            "feed_sync" => Some(BalanceCheckSource::FeedSync),
            "csv_upload" => Some(BalanceCheckSource::CsvUpload),
            _ => None,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            BalanceCheckSource::Statement => "statement",
            BalanceCheckSource::FeedSync => "feed sync",
            BalanceCheckSource::CsvUpload => "CSV statement",
        }
    }
}

impl fmt::Display for BalanceCheckSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Pure input describing one recorded balance check alongside its GL account metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BalanceCheckRecordInput {
    pub id: Uuid,
    pub account_id: Uuid,
    pub account_number: String,
    pub account_name: String,
    pub normal_balance: NormalBalance,
    pub check_date: NaiveDate,
    pub expected_cents: Cents,
    pub source: BalanceCheckSource,
    pub source_id: Option<Uuid>,
    pub feed_account_id: Option<Uuid>,
    pub note: Option<String>,
}

/// Evaluated comparison of one balance check against the posted ledger balance
/// through `check_date`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BalanceCheckEvaluation {
    pub id: Uuid,
    pub account_id: Uuid,
    pub account_number: String,
    pub account_name: String,
    pub account: String,
    pub check_date: NaiveDate,
    pub expected_cents: Cents,
    pub ledger_balance_cents: Cents,
    /// `ledger_balance_cents - expected_cents`. Zero when the check matches.
    pub difference_cents: Cents,
    pub difference_abs_cents: Cents,
    pub matches: bool,
    pub source: BalanceCheckSource,
    pub source_id: Option<Uuid>,
    pub feed_account_id: Option<Uuid>,
    pub note: Option<String>,
    pub title: String,
}

/// Computes the signed ledger balance (in `normal_balance` convention) for
/// `account_id` through `as_of` (inclusive), using VisiBooks' single report
/// inclusion rule (`status != Draft`, every `entry_type`, `date <= as_of`).
pub fn ledger_balance_as_of(
    lines: &[PostedLine],
    account_id: Uuid,
    normal_balance: NormalBalance,
    as_of: NaiveDate,
) -> Cents {
    let mut debits: i64 = 0;
    let mut credits: i64 = 0;
    for line in lines {
        if line.account_id != account_id || line.status == EntryStatus::Draft || line.date > as_of {
            continue;
        }
        match line.side {
            Side::Debit => debits = debits.saturating_add(line.amount.0),
            Side::Credit => credits = credits.saturating_add(line.amount.0),
        }
    }
    normal_balance.signed_balance(Cents(debits), Cents(credits))
}

/// Evaluates every recorded balance check against `posted_lines`, returning all
/// evaluations sorted deterministically by `(check_date DESC, account_number ASC, id ASC)`.
pub fn evaluate_all_balance_checks(
    checks: &[BalanceCheckRecordInput],
    posted_lines: &[PostedLine],
) -> Vec<BalanceCheckEvaluation> {
    if checks.is_empty() {
        return Vec::new();
    }

    // Group lines by account_id once so evaluating many checks stays fast.
    let mut lines_by_account: HashMap<Uuid, Vec<&PostedLine>> = HashMap::new();
    for line in posted_lines {
        if line.status != EntryStatus::Draft {
            lines_by_account.entry(line.account_id).or_default().push(line);
        }
    }

    let mut out = Vec::with_capacity(checks.len());
    for c in checks {
        let mut debits: i64 = 0;
        let mut credits: i64 = 0;
        if let Some(acct_lines) = lines_by_account.get(&c.account_id) {
            for line in acct_lines {
                if line.date <= c.check_date {
                    match line.side {
                        Side::Debit => debits = debits.saturating_add(line.amount.0),
                        Side::Credit => credits = credits.saturating_add(line.amount.0),
                    }
                }
            }
        }
        let ledger_balance_cents = c.normal_balance.signed_balance(Cents(debits), Cents(credits));
        let difference_cents = Cents(ledger_balance_cents.0.saturating_sub(c.expected_cents.0));
        let difference_abs_cents = difference_cents.abs();
        let matches = difference_cents.is_zero();
        let account = format!("{} {}", c.account_number, c.account_name);
        let title = if matches {
            format!("{account} balance matches {} on {}", c.source.label(), c.check_date)
        } else {
            format!(
                "{account} balance on {} is off by {} vs {}",
                c.check_date,
                format_dollars(difference_abs_cents),
                c.source.label()
            )
        };

        out.push(BalanceCheckEvaluation {
            id: c.id,
            account_id: c.account_id,
            account_number: c.account_number.clone(),
            account_name: c.account_name.clone(),
            account,
            check_date: c.check_date,
            expected_cents: c.expected_cents,
            ledger_balance_cents,
            difference_cents,
            difference_abs_cents,
            matches,
            source: c.source,
            source_id: c.source_id,
            feed_account_id: c.feed_account_id,
            note: c.note.clone(),
            title,
        });
    }

    out.sort_by(|a, b| {
        b.check_date
            .cmp(&a.check_date)
            .then_with(|| a.account_number.cmp(&b.account_number))
            .then_with(|| a.id.cmp(&b.id))
    });
    out
}

/// Returns only mismatching balance checks (`!matches`), sorted by largest
/// absolute difference descending, then date descending, then account and ID.
pub fn evaluate_balance_check_mismatches(
    checks: &[BalanceCheckRecordInput],
    posted_lines: &[PostedLine],
) -> Vec<BalanceCheckEvaluation> {
    let mut mismatches: Vec<BalanceCheckEvaluation> = evaluate_all_balance_checks(checks, posted_lines)
        .into_iter()
        .filter(|e| !e.matches)
        .collect();
    mismatches.sort_by(|a, b| {
        b.difference_abs_cents
            .cmp(&a.difference_abs_cents)
            .then_with(|| b.check_date.cmp(&a.check_date))
            .then_with(|| a.account_number.cmp(&b.account_number))
            .then_with(|| a.id.cmp(&b.id))
    });
    mismatches
}

/// Invariant check `statement_balance_checks` (`Severity::Warning`): compares
/// every recorded balance check against the posted ledger balance on its
/// `check_date` and reports mismatches.
pub fn check_statement_balance_checks(checks: &[BalanceCheckRecordInput], posted_lines: &[PostedLine]) -> CheckOutcome {
    let mismatches = evaluate_balance_check_mismatches(checks, posted_lines);
    if mismatches.is_empty() {
        return CheckOutcome::Passed;
    }

    let summary = if mismatches.len() == 1 {
        mismatches[0].title.clone()
    } else {
        format!(
            "{} recorded balance check(s) disagree with the ledger",
            mismatches.len()
        )
    };

    let evidence_checks: Vec<Value> = mismatches
        .iter()
        .map(|m| {
            json!({
                "balance_check_id": m.id,
                "account_id": m.account_id,
                "account": m.account,
                "check_date": m.check_date,
                "expected_minor": m.expected_cents,
                "ledger_balance_minor": m.ledger_balance_cents,
                "difference_minor": m.difference_cents,
                "source": m.source,
                "source_id": m.source_id,
                "feed_account_id": m.feed_account_id,
            })
        })
        .collect();

    CheckOutcome::failed(CheckFailure {
        check: CHECK_STATEMENT_BALANCE_CHECKS.to_owned(),
        severity: Severity::Warning,
        summary,
        evidence: json!({ "mismatches": evidence_checks }),
        fix_hint: NEXT_STEP_BALANCE_CHECK_MISMATCH.to_owned(),
    })
}

/// Extracts the closing `(date, balance_cents)` from selected bank CSV rows
/// when a running balance column is present.
///
/// Handles both chronological (oldest-first) and reverse-chronological
/// (newest-first) bank CSV exports:
/// - Always selects from rows carrying the maximum `date` that have a parsed
///   `balance_cents`.
/// - When multiple rows share the maximum `date`, uses the overall file date
///   direction to pick the end-of-day balance (first row on that date if the
///   file is newest-first; last row on that date if oldest-first).
pub fn extract_csv_closing_balance(selected_rows: &[&FingerprintedRow]) -> Option<(NaiveDate, Cents)> {
    let dated_balances: Vec<(usize, NaiveDate, Cents)> = selected_rows
        .iter()
        .enumerate()
        .filter_map(|(idx, r)| Some((idx, r.date?, r.balance_cents?)))
        .collect();
    if dated_balances.is_empty() {
        return None;
    }

    let first_date = dated_balances.first()?.1;
    let last_date = dated_balances.last()?.1;
    let reverse_chronological = first_date > last_date;

    let max_date = dated_balances.iter().map(|(_, d, _)| *d).max()?;
    let chosen = if reverse_chronological {
        dated_balances.iter().find(|(_, d, _)| *d == max_date)?
    } else {
        dated_balances.iter().rev().find(|(_, d, _)| *d == max_date)?
    };
    Some((chosen.1, chosen.2))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::EntryType;
    use std::collections::BTreeMap;

    fn uid(n: u128) -> Uuid {
        Uuid::from_u128(n)
    }

    fn d(y: i32, m: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, day).unwrap()
    }

    fn check_input(
        id: Uuid,
        account_id: Uuid,
        nb: NormalBalance,
        date: NaiveDate,
        expected: i64,
        source: BalanceCheckSource,
    ) -> BalanceCheckRecordInput {
        BalanceCheckRecordInput {
            id,
            account_id,
            account_number: "1010".into(),
            account_name: "Operating Checking".into(),
            normal_balance: nb,
            check_date: date,
            expected_cents: Cents(expected),
            source,
            source_id: None,
            feed_account_id: None,
            note: None,
        }
    }

    #[test]
    fn matches_and_mismatches_respect_as_of_date_and_normal_balance() {
        let bank = uid(1);
        let card = uid(2);
        let lines = vec![
            PostedLine {
                account_id: bank,
                side: Side::Debit,
                amount: Cents(100_000),
                date: d(2026, 3, 1),
                status: EntryStatus::Posted,
                entry_type: EntryType::Standard,
            },
            PostedLine {
                account_id: bank,
                side: Side::Credit,
                amount: Cents(25_000),
                date: d(2026, 3, 15),
                status: EntryStatus::Posted,
                entry_type: EntryType::Standard,
            },
            // Later transaction after check_date must not affect March 31 balance check.
            PostedLine {
                account_id: bank,
                side: Side::Debit,
                amount: Cents(50_000),
                date: d(2026, 4, 2),
                status: EntryStatus::Posted,
                entry_type: EntryType::Standard,
            },
            // Credit card charge of $40.00 -> credit-normal balance +4_000.
            PostedLine {
                account_id: card,
                side: Side::Credit,
                amount: Cents(4_000),
                date: d(2026, 3, 20),
                status: EntryStatus::Posted,
                entry_type: EntryType::Standard,
            },
        ];

        // Exact matches pass.
        let matching = vec![
            check_input(
                uid(10),
                bank,
                NormalBalance::Debit,
                d(2026, 3, 31),
                75_000,
                BalanceCheckSource::Statement,
            ),
            check_input(
                uid(11),
                card,
                NormalBalance::Credit,
                d(2026, 3, 31),
                4_000,
                BalanceCheckSource::FeedSync,
            ),
        ];
        assert_eq!(check_statement_balance_checks(&matching, &lines), CheckOutcome::Passed);

        // Mismatch reports Warning with exact evidence.
        let off = vec![check_input(
            uid(12),
            bank,
            NormalBalance::Debit,
            d(2026, 3, 31),
            80_000,
            BalanceCheckSource::Statement,
        )];
        let CheckOutcome::Failed(failures) = check_statement_balance_checks(&off, &lines) else {
            panic!("expected mismatch failure");
        };
        assert_eq!(failures.len(), 1);
        assert_eq!(failures[0].check, CHECK_STATEMENT_BALANCE_CHECKS);
        assert_eq!(failures[0].severity, Severity::Warning);
        assert_eq!(failures[0].evidence["mismatches"][0]["expected_minor"], 80_000);
        assert_eq!(failures[0].evidence["mismatches"][0]["ledger_balance_minor"], 75_000);
        assert_eq!(failures[0].evidence["mismatches"][0]["difference_minor"], -5_000);
    }

    #[test]
    fn extract_csv_closing_balance_handles_ascending_and_descending_order() {
        let mk = |row_number: usize, date: NaiveDate, bal: i64| FingerprintedRow {
            row_number,
            date: Some(date),
            description: Some("Txn".into()),
            amount_cents: Some(Cents(1_000)),
            txn_id: None,
            balance_cents: Some(Cents(bal)),
            mapped_values: BTreeMap::new(),
            fingerprint: Some(format!("fp-{row_number}")),
            dedupe_kind: None,
            errors: vec![],
        };

        // Ascending (oldest first): last row on max date is closing balance.
        let asc = [
            mk(2, d(2026, 3, 1), 10_000),
            mk(3, d(2026, 3, 31), 12_000),
            mk(4, d(2026, 3, 31), 15_000),
        ];
        let asc_refs: Vec<&FingerprintedRow> = asc.iter().collect();
        assert_eq!(
            extract_csv_closing_balance(&asc_refs),
            Some((d(2026, 3, 31), Cents(15_000)))
        );

        // Descending (newest first): first row on max date is closing balance.
        let desc = [
            mk(2, d(2026, 3, 31), 15_000),
            mk(3, d(2026, 3, 31), 12_000),
            mk(4, d(2026, 3, 1), 10_000),
        ];
        let desc_refs: Vec<&FingerprintedRow> = desc.iter().collect();
        assert_eq!(
            extract_csv_closing_balance(&desc_refs),
            Some((d(2026, 3, 31), Cents(15_000)))
        );
    }
}
