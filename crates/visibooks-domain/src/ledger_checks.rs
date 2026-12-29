//! Pure ledger validation checks inspired by Beancount's validation plugins
//! (issue #287, Part 3).
//!
//! All checks in this module emit [`Severity::Warning`] findings so they advise
//! on books hygiene without blocking `period.close`. No I/O, no clock, and no
//! database.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use chrono::{DateTime, Datelike, Duration, NaiveDate, Utc};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::Cents;
use crate::account::AccountType;
use crate::invariants::{CheckFailure, CheckOutcome, Severity, format_dollars};
use crate::ledger::{EntryKind, EntryStatus, EntryType, Side};

/// Canonical invariant check names added by issue #287 Part 3.
pub const CHECK_LEAF_ONLY_POSTING: &str = "leaf_only_posting";
pub const CHECK_UNUSED_ACCOUNTS: &str = "unused_accounts";
pub const CHECK_DUPLICATE_TRANSACTIONS: &str = "duplicate_transactions";
pub const CHECK_ONE_CURRENCY_PER_ACCOUNT: &str = "one_currency_per_account";
pub const CHECK_YEAR_END_CLOSE_ZEROES_PL: &str = "year_end_close_zeroes_pl";

/// Active leaf accounts with zero posted lines are flagged as unused once older
/// than this many days, so freshly created charts of accounts are not flagged
/// during initial setup.
pub const UNUSED_ACCOUNT_MIN_AGE_DAYS: i64 = 90;

/// Maximum number of example groups/rows included in warning evidence payloads.
pub const MAX_EVIDENCE_ITEMS: usize = 25;

// ── 1. leaf_only_posting ─────────────────────────────────────────────────────

/// One parent (non-leaf) account that received posted or reversed journal lines.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParentAccountPostingInput {
    pub account_id: Uuid,
    pub number: String,
    pub name: String,
    pub child_count: i64,
    pub posted_line_count: i64,
}

/// `leaf_only_posting` (`Severity::Warning`): flags parent accounts (accounts
/// referenced as `parent_id` by at least one child account) that also have
/// posted or reversed journal lines directly on them.
pub fn check_leaf_only_posting(rows: &[ParentAccountPostingInput]) -> CheckOutcome {
    let mut violations: Vec<&ParentAccountPostingInput> = rows
        .iter()
        .filter(|r| r.child_count > 0 && r.posted_line_count > 0)
        .collect();
    if violations.is_empty() {
        return CheckOutcome::Passed;
    }

    violations.sort_by(|a, b| {
        a.number
            .cmp(&b.number)
            .then_with(|| a.name.cmp(&b.name))
            .then_with(|| a.account_id.cmp(&b.account_id))
    });

    let total = violations.len();
    let evidence_accounts: Vec<Value> = violations
        .iter()
        .take(MAX_EVIDENCE_ITEMS)
        .map(|r| {
            json!({
                "account_id": r.account_id,
                "account": format!("{} {}", r.number, r.name),
                "child_count": r.child_count,
                "posted_line_count": r.posted_line_count,
            })
        })
        .collect();

    CheckOutcome::failed(CheckFailure {
        check: CHECK_LEAF_ONLY_POSTING.to_owned(),
        severity: Severity::Warning,
        summary: format!(
            "{total} parent account(s) have direct postings instead of posting only to leaf accounts"
        ),
        evidence: json!({
            "total_accounts": total,
            "accounts": evidence_accounts,
        }),
        fix_hint: "Post activity to leaf sub-accounts rather than parent grouping accounts so rolled-up reports stay unambiguous."
            .to_owned(),
    })
}

// ── 2. unused_accounts ───────────────────────────────────────────────────────

/// One active leaf account candidate for `unused_accounts`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnusedAccountInput {
    pub account_id: Uuid,
    pub number: String,
    pub name: String,
    pub active: bool,
    pub has_children: bool,
    pub posted_line_count: i64,
    pub created_at: DateTime<Utc>,
}

/// `unused_accounts` (`Severity::Warning`): flags active leaf accounts with
/// zero posted/reversed journal lines that were created more than
/// [`UNUSED_ACCOUNT_MIN_AGE_DAYS`] days ago.
pub fn check_unused_accounts(accounts: &[UnusedAccountInput], now: DateTime<Utc>) -> CheckOutcome {
    let cutoff = now - Duration::days(UNUSED_ACCOUNT_MIN_AGE_DAYS);
    let mut unused: Vec<&UnusedAccountInput> = accounts
        .iter()
        .filter(|a| a.active && !a.has_children && a.posted_line_count == 0 && a.created_at < cutoff)
        .collect();
    if unused.is_empty() {
        return CheckOutcome::Passed;
    }

    unused.sort_by(|a, b| {
        a.number
            .cmp(&b.number)
            .then_with(|| a.name.cmp(&b.name))
            .then_with(|| a.account_id.cmp(&b.account_id))
    });

    let total = unused.len();
    let evidence_accounts: Vec<Value> = unused
        .iter()
        .take(MAX_EVIDENCE_ITEMS)
        .map(|a| {
            let age_days = (now.date_naive() - a.created_at.date_naive()).num_days().max(0);
            json!({
                "account_id": a.account_id,
                "account": format!("{} {}", a.number, a.name),
                "created_at": a.created_at,
                "age_days": age_days,
            })
        })
        .collect();

    CheckOutcome::failed(CheckFailure {
        check: CHECK_UNUSED_ACCOUNTS.to_owned(),
        severity: Severity::Warning,
        summary: format!("{total} active account(s) have never been used in over {UNUSED_ACCOUNT_MIN_AGE_DAYS} days"),
        evidence: json!({
            "total_accounts": total,
            "min_age_days": UNUSED_ACCOUNT_MIN_AGE_DAYS,
            "accounts": evidence_accounts,
        }),
        fix_hint:
            "Deactivate or delete unused accounts to keep the chart of accounts tidy and reduce miscategorization."
                .to_owned(),
    })
}

// ── 3. duplicate_transactions ────────────────────────────────────────────────

/// One posted journal entry and its canonical lines for duplicate detection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DuplicateCandidateEntry {
    pub entry_id: Uuid,
    pub entry_date: NaiveDate,
    pub memo: Option<String>,
    pub status: EntryStatus,
    pub entry_type: EntryType,
    pub kind: EntryKind,
    pub lines: Vec<(Uuid, Side, Cents)>,
}

/// `duplicate_transactions` (`Severity::Warning`): flags groups of two or more
/// active `posted` standard/adjusting normal entries on the exact same
/// `entry_date` with identical normalized line multisets
/// `(account_id, side, amount_cents)`.
///
/// Reversed entries, reversing entries, opening entries, and closing entries
/// are excluded so legitimate reversals and adjustments never false-positive.
pub fn check_duplicate_transactions(entries: &[DuplicateCandidateEntry]) -> CheckOutcome {
    #[derive(PartialEq, Eq, PartialOrd, Ord)]
    struct Signature {
        entry_date: NaiveDate,
        lines: Vec<(Uuid, Side, Cents)>,
    }

    let mut groups: BTreeMap<Signature, Vec<&DuplicateCandidateEntry>> = BTreeMap::new();
    for entry in entries {
        if entry.status != EntryStatus::Posted
            || entry.kind != EntryKind::Normal
            || matches!(entry.entry_type, EntryType::Reversing | EntryType::Closing)
            || entry.lines.is_empty()
        {
            continue;
        }
        let mut norm_lines = entry.lines.clone();
        norm_lines.sort_unstable();
        groups
            .entry(Signature {
                entry_date: entry.entry_date,
                lines: norm_lines,
            })
            .or_default()
            .push(entry);
    }

    let mut dup_groups: Vec<(NaiveDate, Cents, Vec<&DuplicateCandidateEntry>)> = groups
        .into_iter()
        .filter(|(_, list)| list.len() >= 2)
        .map(|(sig, mut list)| {
            list.sort_by_key(|e| e.entry_id);
            let total_debit: i64 = sig
                .lines
                .iter()
                .filter(|(_, side, _)| *side == Side::Debit)
                .map(|(_, _, amt)| amt.0)
                .sum();
            (sig.entry_date, Cents(total_debit), list)
        })
        .collect();

    if dup_groups.is_empty() {
        return CheckOutcome::Passed;
    }

    dup_groups.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));

    let total_groups = dup_groups.len();
    let total_extra_entries: usize = dup_groups.iter().map(|(_, _, g)| g.len() - 1).sum();
    let evidence_groups: Vec<Value> = dup_groups
        .iter()
        .take(MAX_EVIDENCE_ITEMS)
        .map(|(date, amount, list)| {
            json!({
                "entry_date": date,
                "amount_minor": amount,
                "count": list.len(),
                "journal_entry_ids": list.iter().map(|e| e.entry_id).collect::<Vec<_>>(),
                "memos": list.iter().map(|e| e.memo.clone()).collect::<Vec<_>>(),
            })
        })
        .collect();

    CheckOutcome::failed(CheckFailure {
        check: CHECK_DUPLICATE_TRANSACTIONS.to_owned(),
        severity: Severity::Warning,
        summary: format!(
            "Found {total_groups} potential duplicate transaction group(s) ({total_extra_entries} extra posted entry/entries)"
        ),
        evidence: json!({
            "group_count": total_groups,
            "groups": evidence_groups,
        }),
        fix_hint:
            "Inspect entries with identical dates, accounts, and amounts; reverse any accidental duplicate posting."
                .to_owned(),
    })
}

// ── 4. one_currency_per_account ──────────────────────────────────────────────

/// Currencies observed on posted/reversed journal lines for one GL account.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountCurrenciesInput {
    pub account_id: Uuid,
    pub number: String,
    pub name: String,
    pub currencies: BTreeSet<String>,
}

/// `one_currency_per_account` (`Severity::Warning`): flags any GL account whose
/// posted/reversed entries originate from more than one distinct currency.
pub fn check_one_currency_per_account(rows: &[AccountCurrenciesInput]) -> CheckOutcome {
    let mut mixed: Vec<(&AccountCurrenciesInput, Vec<String>)> = rows
        .iter()
        .filter_map(|r| {
            let norm: BTreeSet<String> = r
                .currencies
                .iter()
                .map(|c| c.trim().to_ascii_uppercase())
                .filter(|c| !c.is_empty())
                .collect();
            (norm.len() > 1).then(|| (r, norm.into_iter().collect()))
        })
        .collect();

    if mixed.is_empty() {
        return CheckOutcome::Passed;
    }

    mixed.sort_by(|a, b| {
        a.0.number
            .cmp(&b.0.number)
            .then_with(|| a.0.name.cmp(&b.0.name))
            .then_with(|| a.0.account_id.cmp(&b.0.account_id))
    });

    let total = mixed.len();
    let evidence_accounts: Vec<Value> = mixed
        .iter()
        .take(MAX_EVIDENCE_ITEMS)
        .map(|(r, curs)| {
            json!({
                "account_id": r.account_id,
                "account": format!("{} {}", r.number, r.name),
                "currencies": curs,
            })
        })
        .collect();

    CheckOutcome::failed(CheckFailure {
        check: CHECK_ONE_CURRENCY_PER_ACCOUNT.to_owned(),
        severity: Severity::Warning,
        summary: format!("{total} account(s) have postings originating from multiple currencies"),
        evidence: json!({
            "total_accounts": total,
            "accounts": evidence_accounts,
        }),
        fix_hint: "Use one currency per GL account (or separate per-currency sub-accounts) so balances never mix different currencies."
            .to_owned(),
    })
}

// ── 5. year_end_close_zeroes_pl ──────────────────────────────────────────────

/// One posted closing entry (`entry_type = 'closing'`, `status = 'posted'`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PostedClosingEntry {
    pub entry_id: Uuid,
    pub entry_date: NaiveDate,
}

/// Minimal account metadata for [`check_year_end_close_zeroes_pl`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CloseCheckAccount {
    pub id: Uuid,
    pub number: String,
    pub name: String,
    pub account_type: AccountType,
}

/// Minimal posted/reversed line for [`check_year_end_close_zeroes_pl`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CloseCheckLine {
    pub account_id: Uuid,
    pub side: Side,
    pub amount: Cents,
    pub date: NaiveDate,
    pub entry_type: EntryType,
}

/// Computes the fiscal-year close cutoff date corresponding to a posted
/// closing entry dated `closing_entry_date`.
///
/// In VisiBooks, closing entries are dated either on the last day of the fiscal
/// year (e.g. `2025-12-31`) or on the first day of the next fiscal year (e.g.
/// `2026-01-01`, the default closing entry date). When `closing_entry_date` is
/// day 1 of `fiscal_year_start_month`, it closes the prior day (`fy_end`);
/// otherwise it closes through `closing_entry_date`.
pub fn closing_cutoff_date(closing_entry_date: NaiveDate, fiscal_year_start_month: u32) -> NaiveDate {
    let start_month = fiscal_year_start_month.clamp(1, 12);
    if closing_entry_date.month() == start_month && closing_entry_date.day() == 1 {
        closing_entry_date.pred_opt().unwrap_or(closing_entry_date)
    } else {
        closing_entry_date
    }
}

/// `year_end_close_zeroes_pl` (`Severity::Warning`): for every posted
/// (non-reversed) year-end closing entry, proves that after closing:
/// 1. The post-close trial balance ties (`debits == credits`), and
/// 2. Every Revenue and Expense account nets to zero across all non-closing
///    lines through `close_date` plus all closing lines through
///    `closing_entry.entry_date`.
///
/// Catches backdated P&L postings added after a year-end close or incomplete
/// closing entries.
pub fn check_year_end_close_zeroes_pl(
    fiscal_year_start_month: u32,
    closing_entries: &[PostedClosingEntry],
    accounts: &[CloseCheckAccount],
    lines: &[CloseCheckLine],
) -> CheckOutcome {
    if closing_entries.is_empty() {
        return CheckOutcome::Passed;
    }

    let accounts_by_id: HashMap<Uuid, &CloseCheckAccount> = accounts.iter().map(|a| (a.id, a)).collect();

    let mut ordered_closings = closing_entries.to_vec();
    ordered_closings.sort_by(|a, b| {
        a.entry_date
            .cmp(&b.entry_date)
            .then_with(|| a.entry_id.cmp(&b.entry_id))
    });

    let mut failed_closes: Vec<Value> = Vec::new();
    for close in &ordered_closings {
        let close_date = closing_cutoff_date(close.entry_date, fiscal_year_start_month);
        let mut debits_total: i128 = 0;
        let mut credits_total: i128 = 0;
        let mut pl_net_debit: HashMap<Uuid, i64> = HashMap::new();

        for line in lines {
            let included = if line.entry_type == EntryType::Closing {
                line.date <= close.entry_date
            } else {
                line.date <= close_date
            };
            if !included {
                continue;
            }
            match line.side {
                Side::Debit => debits_total += i128::from(line.amount.0),
                Side::Credit => credits_total += i128::from(line.amount.0),
            }
            if let Some(acct) = accounts_by_id.get(&line.account_id)
                && matches!(acct.account_type, AccountType::Revenue | AccountType::Expense)
            {
                let slot = pl_net_debit.entry(acct.id).or_insert(0);
                match line.side {
                    Side::Debit => *slot = slot.saturating_add(line.amount.0),
                    Side::Credit => *slot = slot.saturating_sub(line.amount.0),
                }
            }
        }

        let unbalanced_diff = debits_total - credits_total;
        let mut residual_accounts: Vec<(&CloseCheckAccount, Cents)> = pl_net_debit
            .into_iter()
            .filter(|(_, net)| *net != 0)
            .filter_map(|(id, net)| accounts_by_id.get(&id).copied().map(|a| (a, Cents(net))))
            .collect();
        residual_accounts.sort_by(|a, b| a.0.number.cmp(&b.0.number).then_with(|| a.0.id.cmp(&b.0.id)));

        if unbalanced_diff != 0 || !residual_accounts.is_empty() {
            let residual_json: Vec<Value> = residual_accounts
                .iter()
                .take(MAX_EVIDENCE_ITEMS)
                .map(|(a, net)| {
                    json!({
                        "account_id": a.id,
                        "account": format!("{} {}", a.number, a.name),
                        "account_type": a.account_type.as_str(),
                        "residual_net_debit_minor": net,
                        "residual_formatted": format_dollars(*net),
                    })
                })
                .collect();
            failed_closes.push(json!({
                "closing_entry_id": close.entry_id,
                "closing_entry_date": close.entry_date,
                "close_date": close_date,
                "unbalanced_difference_minor": unbalanced_diff as i64,
                "non_zero_pl_account_count": residual_accounts.len(),
                "non_zero_pl_accounts": residual_json,
            }));
        }
    }

    if failed_closes.is_empty() {
        return CheckOutcome::Passed;
    }

    CheckOutcome::failed(CheckFailure {
        check: CHECK_YEAR_END_CLOSE_ZEROES_PL.to_owned(),
        severity: Severity::Warning,
        summary: format!(
            "{} year-end close(s) leave non-zero P&L balances or an unbalanced post-close trial balance",
            failed_closes.len()
        ),
        evidence: json!({ "closes": failed_closes }),
        fix_hint: "A posting was added after the year-end closing entry or the closing entry was incomplete. Reverse and re-generate the closing entry for that fiscal year."
            .to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn uid(n: u128) -> Uuid {
        Uuid::from_u128(n)
    }

    fn d(y: i32, m: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, day).unwrap()
    }

    fn ts(y: i32, m: u32, day: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(y, m, day, 12, 0, 0).unwrap()
    }

    #[test]
    fn leaf_only_posting_flags_parent_accounts_with_direct_postings() {
        assert_eq!(check_leaf_only_posting(&[]), CheckOutcome::Passed);

        let rows = vec![
            ParentAccountPostingInput {
                account_id: uid(1),
                number: "1000".into(),
                name: "Bank".into(),
                child_count: 2,
                posted_line_count: 0,
            },
            ParentAccountPostingInput {
                account_id: uid(2),
                number: "5000".into(),
                name: "Operating Expenses".into(),
                child_count: 3,
                posted_line_count: 4,
            },
        ];
        let CheckOutcome::Failed(failures) = check_leaf_only_posting(&rows) else {
            panic!("expected parent posting warning");
        };
        assert_eq!(failures[0].check, CHECK_LEAF_ONLY_POSTING);
        assert_eq!(failures[0].severity, Severity::Warning);
        assert_eq!(failures[0].evidence["total_accounts"], 1);
        assert_eq!(
            failures[0].evidence["accounts"][0]["account"],
            "5000 Operating Expenses"
        );
    }

    #[test]
    fn unused_accounts_flags_only_old_active_leaf_accounts() {
        let now = ts(2026, 6, 15);
        let rows = vec![
            // Fresh account (< 90 days) -> ignored
            UnusedAccountInput {
                account_id: uid(1),
                number: "5010".into(),
                name: "Fresh Expense".into(),
                active: true,
                has_children: false,
                posted_line_count: 0,
                created_at: ts(2026, 5, 1),
            },
            // Old parent account -> ignored (parents aren't expected to receive postings)
            UnusedAccountInput {
                account_id: uid(2),
                number: "5000".into(),
                name: "Parent Expense".into(),
                active: true,
                has_children: true,
                posted_line_count: 0,
                created_at: ts(2025, 1, 1),
            },
            // Old inactive account -> ignored
            UnusedAccountInput {
                account_id: uid(3),
                number: "5020".into(),
                name: "Inactive Expense".into(),
                active: false,
                has_children: false,
                posted_line_count: 0,
                created_at: ts(2025, 1, 1),
            },
            // Old active leaf with zero postings -> flagged!
            UnusedAccountInput {
                account_id: uid(4),
                number: "5030".into(),
                name: "Dormant Travel".into(),
                active: true,
                has_children: false,
                posted_line_count: 0,
                created_at: ts(2025, 12, 1),
            },
        ];

        let CheckOutcome::Failed(failures) = check_unused_accounts(&rows, now) else {
            panic!("expected unused account warning");
        };
        assert_eq!(failures[0].check, CHECK_UNUSED_ACCOUNTS);
        assert_eq!(failures[0].severity, Severity::Warning);
        assert_eq!(failures[0].evidence["total_accounts"], 1);
        assert_eq!(failures[0].evidence["accounts"][0]["account"], "5030 Dormant Travel");
    }

    #[test]
    fn duplicate_transactions_detects_identical_posted_entries_and_ignores_reversals() {
        let a1 = uid(1);
        let a2 = uid(2);
        let entries = vec![
            DuplicateCandidateEntry {
                entry_id: uid(10),
                entry_date: d(2026, 3, 10),
                memo: Some("Software".into()),
                status: EntryStatus::Posted,
                entry_type: EntryType::Standard,
                kind: EntryKind::Normal,
                lines: vec![(a1, Side::Debit, Cents(5_000)), (a2, Side::Credit, Cents(5_000))],
            },
            DuplicateCandidateEntry {
                entry_id: uid(11),
                entry_date: d(2026, 3, 10),
                memo: Some("Software".into()),
                status: EntryStatus::Posted,
                entry_type: EntryType::Standard,
                kind: EntryKind::Normal,
                lines: vec![(a2, Side::Credit, Cents(5_000)), (a1, Side::Debit, Cents(5_000))],
            },
            // Reversed entry with same lines should NOT count.
            DuplicateCandidateEntry {
                entry_id: uid(12),
                entry_date: d(2026, 3, 10),
                memo: Some("Reversed".into()),
                status: EntryStatus::Reversed,
                entry_type: EntryType::Standard,
                kind: EntryKind::Normal,
                lines: vec![(a1, Side::Debit, Cents(5_000)), (a2, Side::Credit, Cents(5_000))],
            },
        ];

        let CheckOutcome::Failed(failures) = check_duplicate_transactions(&entries) else {
            panic!("expected duplicate warning");
        };
        assert_eq!(failures[0].check, CHECK_DUPLICATE_TRANSACTIONS);
        assert_eq!(failures[0].severity, Severity::Warning);
        assert_eq!(failures[0].evidence["group_count"], 1);
        assert_eq!(failures[0].evidence["groups"][0]["count"], 2);
    }

    #[test]
    fn one_currency_per_account_flags_mixed_currencies_only() {
        let single = vec![AccountCurrenciesInput {
            account_id: uid(1),
            number: "1100".into(),
            name: "AR".into(),
            currencies: BTreeSet::from(["USD".to_owned()]),
        }];
        assert_eq!(check_one_currency_per_account(&single), CheckOutcome::Passed);

        let mixed = vec![AccountCurrenciesInput {
            account_id: uid(1),
            number: "1100".into(),
            name: "AR".into(),
            currencies: BTreeSet::from(["USD".to_owned(), "EUR".to_owned()]),
        }];
        let CheckOutcome::Failed(failures) = check_one_currency_per_account(&mixed) else {
            panic!("expected multi-currency warning");
        };
        assert_eq!(failures[0].check, CHECK_ONE_CURRENCY_PER_ACCOUNT);
        assert_eq!(failures[0].severity, Severity::Warning);
        assert_eq!(failures[0].evidence["accounts"][0]["currencies"], json!(["EUR", "USD"]));
    }

    #[test]
    fn year_end_close_zeroes_pl_passes_clean_close_and_flags_backdated_posting() {
        let cash = uid(1);
        let rev = uid(2);
        let equity = uid(3);
        let accounts = vec![
            CloseCheckAccount {
                id: cash,
                number: "1010".into(),
                name: "Cash".into(),
                account_type: AccountType::Asset,
            },
            CloseCheckAccount {
                id: rev,
                number: "4000".into(),
                name: "Sales".into(),
                account_type: AccountType::Revenue,
            },
            CloseCheckAccount {
                id: equity,
                number: "3200".into(),
                name: "Retained Earnings".into(),
                account_type: AccountType::Equity,
            },
        ];
        let closings = vec![PostedClosingEntry {
            entry_id: uid(99),
            entry_date: d(2026, 1, 1),
        }];
        let mut lines = vec![
            CloseCheckLine {
                account_id: cash,
                side: Side::Debit,
                amount: Cents(10_000),
                date: d(2025, 12, 15),
                entry_type: EntryType::Standard,
            },
            CloseCheckLine {
                account_id: rev,
                side: Side::Credit,
                amount: Cents(10_000),
                date: d(2025, 12, 15),
                entry_type: EntryType::Standard,
            },
            // Closing entry dated 2026-01-01 zeroing 2025 revenue into retained earnings.
            CloseCheckLine {
                account_id: rev,
                side: Side::Debit,
                amount: Cents(10_000),
                date: d(2026, 1, 1),
                entry_type: EntryType::Closing,
            },
            CloseCheckLine {
                account_id: equity,
                side: Side::Credit,
                amount: Cents(10_000),
                date: d(2026, 1, 1),
                entry_type: EntryType::Closing,
            },
            // New-year 2026-01-01 revenue must NOT break 2025's close!
            CloseCheckLine {
                account_id: cash,
                side: Side::Debit,
                amount: Cents(25_000),
                date: d(2026, 1, 1),
                entry_type: EntryType::Standard,
            },
            CloseCheckLine {
                account_id: rev,
                side: Side::Credit,
                amount: Cents(25_000),
                date: d(2026, 1, 1),
                entry_type: EntryType::Standard,
            },
        ];

        assert_eq!(
            check_year_end_close_zeroes_pl(1, &closings, &accounts, &lines),
            CheckOutcome::Passed
        );

        // Backdated 2025 revenue posted after close -> flagged!
        lines.push(CloseCheckLine {
            account_id: cash,
            side: Side::Debit,
            amount: Cents(2_000),
            date: d(2025, 12, 28),
            entry_type: EntryType::Adjusting,
        });
        lines.push(CloseCheckLine {
            account_id: rev,
            side: Side::Credit,
            amount: Cents(2_000),
            date: d(2025, 12, 28),
            entry_type: EntryType::Adjusting,
        });

        let CheckOutcome::Failed(failures) = check_year_end_close_zeroes_pl(1, &closings, &accounts, &lines) else {
            panic!("expected residual P&L warning after backdated posting");
        };
        assert_eq!(failures[0].check, CHECK_YEAR_END_CLOSE_ZEROES_PL);
        assert_eq!(failures[0].severity, Severity::Warning);
        assert_eq!(failures[0].evidence["closes"][0]["close_date"], "2025-12-31");
        assert_eq!(failures[0].evidence["closes"][0]["non_zero_pl_account_count"], 1);
    }
}
