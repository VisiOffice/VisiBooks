//! Profit & Loss (Income Statement) calculation, grouping, reconciliation, and
//! period comparison rules.
//!
//! Pure rules with no I/O, no clock, and no database. Uses VisiBooks' single
//! ledger-wide inclusion rule: posted and reversed entries (`EntryStatus::Posted`
//! and `EntryStatus::Reversed`) across `Standard`, `Adjusting`, and `Reversing`
//! entry types are each counted on their own `date`, while `Draft` and `Closing`
//! entries are excluded.

use std::collections::{BTreeMap, HashMap};

use chrono::{Datelike, NaiveDate, TimeDelta};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::Cents;
use crate::account::{AccountSubType, AccountType, NormalBalance};
use crate::ledger::{EntryStatus, EntryType, LedgerError, PostedLine, Side, TrialBalanceAccount};

/// Display label used for lines without a segment or contact assignment in
/// grouped P&L views.
pub const UNASSIGNED_LABEL: &str = "Unassigned";

/// Supported grouping dimensions for `report.profit_loss`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProfitLossGroupBy {
    SegmentType,
    Contact,
}

/// Supported server-side comparison modes for `report.profit_loss`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProfitLossCompare {
    PriorPeriod,
}

/// Account metadata required to compute a Profit & Loss report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfitLossAccount {
    pub id: Uuid,
    pub number: String,
    pub name: String,
    pub account_type: AccountType,
    pub sub_type: Option<AccountSubType>,
    pub normal_balance: NormalBalance,
    pub active: bool,
}

impl From<&TrialBalanceAccount> for ProfitLossAccount {
    fn from(a: &TrialBalanceAccount) -> Self {
        Self {
            id: a.id,
            number: a.number.clone(),
            name: a.name.clone(),
            account_type: a.account_type,
            sub_type: None,
            normal_balance: a.normal_balance,
            active: a.active,
        }
    }
}

/// A posted line paired with an optional grouping key (`segment_id` for a
/// chosen segment type, or `contact_id` from the journal entry).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupedPostedLine {
    pub line: PostedLine,
    pub group_id: Option<Uuid>,
}

/// One revenue or expense account line in a [`ProfitLoss`] report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfitLossLine {
    pub account_id: Uuid,
    pub account_number: String,
    pub account_name: String,
    pub account_type: AccountType,
    pub sub_type: Option<AccountSubType>,
    pub active: bool,
    /// Section-signed balance: revenue is credit-positive (`credit - debit`),
    /// expense is debit-positive (`debit - credit`), so contra accounts carry a
    /// negative sign and reduce their section total.
    pub balance: Cents,
}

/// Ungrouped accrual Profit & Loss report over `from..=to` (inclusive).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfitLoss {
    pub from: NaiveDate,
    pub to: NaiveDate,
    pub revenue: Vec<ProfitLossLine>,
    pub revenue_total: Cents,
    pub expenses: Vec<ProfitLossLine>,
    pub expense_total: Cents,
    pub net_income: Cents,
}

/// One `(account, segment)` row in a segment-grouped [`ProfitLossBySegment`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfitLossSegmentLine {
    #[serde(flatten)]
    pub line: ProfitLossLine,
    pub segment_id: Option<Uuid>,
    pub segment_name: String,
}

/// Per-segment totals inside [`ProfitLossBySegment`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfitLossSegmentSummary {
    pub segment_id: Option<Uuid>,
    pub segment_name: String,
    pub revenue: Cents,
    pub expenses: Cents,
    pub net_income: Cents,
}

/// Segment-grouped Profit & Loss report for one segment type over `from..=to`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfitLossBySegment {
    pub from: NaiveDate,
    pub to: NaiveDate,
    pub segment_type_id: Uuid,
    pub segment_type_name: String,
    pub segment_summaries: Vec<ProfitLossSegmentSummary>,
    pub revenue: Vec<ProfitLossSegmentLine>,
    pub revenue_total: Cents,
    pub expenses: Vec<ProfitLossSegmentLine>,
    pub expense_total: Cents,
    pub net_income: Cents,
    pub warnings: Vec<String>,
    /// `true` when `require_full_classification` is enabled and non-zero
    /// unassigned revenue or expense amounts are present.
    pub classification_incomplete: bool,
    /// Number of eligible P&L lines in `from..=to` missing an assignment for
    /// this segment type (reported when `classification_incomplete` is `true`).
    pub unassigned_count: usize,
}

/// One `(account, contact)` row in a contact-grouped [`ProfitLossByContact`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfitLossContactLine {
    #[serde(flatten)]
    pub line: ProfitLossLine,
    pub contact_id: Option<Uuid>,
    pub contact_name: String,
}

/// Per-contact totals inside [`ProfitLossByContact`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfitLossContactSummary {
    pub contact_id: Option<Uuid>,
    pub contact_name: String,
    pub revenue: Cents,
    pub expenses: Cents,
    pub net_income: Cents,
}

/// Contact-grouped Profit & Loss report keyed by `journal_entries.contact_id`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfitLossByContact {
    pub from: NaiveDate,
    pub to: NaiveDate,
    pub contact_summaries: Vec<ProfitLossContactSummary>,
    pub revenue: Vec<ProfitLossContactLine>,
    pub revenue_total: Cents,
    pub expenses: Vec<ProfitLossContactLine>,
    pub expense_total: Cents,
    pub net_income: Cents,
    pub warnings: Vec<String>,
}

/// Period-over-period variance (`current - prior`) for P&L totals.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfitLossVariance {
    pub revenue: Cents,
    pub expenses: Cents,
    pub net_income: Cents,
}

/// Minimal summary totals passed into [`check_group_reconciliation`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GroupSummaryTotals {
    pub revenue: Cents,
    pub expenses: Cents,
    pub net_income: Cents,
}

/// Default P&L date range for `today`: first day of `today`'s month through
/// `today` inclusive.
pub fn default_date_range(today: NaiveDate) -> (NaiveDate, NaiveDate) {
    let from = NaiveDate::from_ymd_opt(today.year(), today.month(), 1).expect("day 1 of any valid month is valid");
    (from, today)
}

/// Computes the immediately preceding comparison range of the exact same
/// inclusive length, ending the day before `from`.
///
/// Examples:
/// - `2026-02-01..=2026-02-28` (28 days) -> `2026-01-04..=2026-01-31` (28 days)
/// - `2026-03-15..=2026-03-15` (1 day)   -> `2026-03-14..=2026-03-14` (1 day)
/// - `2026-01-01..=2026-12-31` (365 days)-> `2025-01-01..=2025-12-31` (365 days)
pub fn prior_period_range(from: NaiveDate, to: NaiveDate) -> Result<(NaiveDate, NaiveDate), LedgerError> {
    if to < from {
        return Err(LedgerError::InvalidPeriodRange {
            start_date: from,
            end_date: to,
        });
    }
    let span = to.signed_duration_since(from);
    let prior_to = from
        .checked_sub_signed(TimeDelta::days(1))
        .ok_or(LedgerError::InvalidPeriodRange {
            start_date: from,
            end_date: to,
        })?;
    let prior_from = prior_to
        .checked_sub_signed(span)
        .ok_or(LedgerError::InvalidPeriodRange {
            start_date: from,
            end_date: to,
        })?;
    Ok((prior_from, prior_to))
}

/// Computes signed period-over-period variances (`current - prior`).
pub fn compute_variance(
    current_revenue: Cents,
    current_expenses: Cents,
    current_net_income: Cents,
    prior_revenue: Cents,
    prior_expenses: Cents,
    prior_net_income: Cents,
) -> Result<ProfitLossVariance, LedgerError> {
    Ok(ProfitLossVariance {
        revenue: current_revenue
            .checked_sub(prior_revenue)
            .ok_or(LedgerError::AmountOverflow)?,
        expenses: current_expenses
            .checked_sub(prior_expenses)
            .ok_or(LedgerError::AmountOverflow)?,
        net_income: current_net_income
            .checked_sub(prior_net_income)
            .ok_or(LedgerError::AmountOverflow)?,
    })
}

/// Self-check verifying that the sum of group summary buckets equals the
/// report's top-level totals. Returns one warning message per mismatch (empty
/// when reconciled).
pub fn check_group_reconciliation(
    dimension_label: &str,
    summaries: &[GroupSummaryTotals],
    report_revenue: Cents,
    report_expenses: Cents,
    report_net_income: Cents,
) -> Result<Vec<String>, LedgerError> {
    let mut sum_rev = Cents::ZERO;
    let mut sum_exp = Cents::ZERO;
    let mut sum_net = Cents::ZERO;

    for s in summaries {
        sum_rev = sum_rev.checked_add(s.revenue).ok_or(LedgerError::AmountOverflow)?;
        sum_exp = sum_exp.checked_add(s.expenses).ok_or(LedgerError::AmountOverflow)?;
        sum_net = sum_net.checked_add(s.net_income).ok_or(LedgerError::AmountOverflow)?;
    }

    let mut warnings = Vec::new();
    if sum_rev != report_revenue {
        warnings.push(format!(
            "{dimension_label} revenue sum {} != report total {}",
            sum_rev.0, report_revenue.0
        ));
    }
    if sum_exp != report_expenses {
        warnings.push(format!(
            "{dimension_label} expense sum {} != report total {}",
            sum_exp.0, report_expenses.0
        ));
    }
    if sum_net != report_net_income {
        warnings.push(format!(
            "{dimension_label} net income sum {} != report total {}",
            sum_net.0, report_net_income.0
        ));
    }
    Ok(warnings)
}

fn section_balance(account_type: AccountType, debits: Cents, credits: Cents) -> Result<Cents, LedgerError> {
    match account_type {
        AccountType::Revenue => credits.checked_sub(debits),
        AccountType::Expense => debits.checked_sub(credits),
        AccountType::Asset | AccountType::Liability | AccountType::Equity => Some(Cents::ZERO),
    }
    .ok_or(LedgerError::AmountOverflow)
}

fn is_eligible_pl_line(line: &PostedLine, from: NaiveDate, to: NaiveDate) -> bool {
    line.date >= from && line.date <= to && line.status != EntryStatus::Draft && line.entry_type != EntryType::Closing
}

/// Computes the ungrouped accrual Profit & Loss report over `from..=to`
/// (inclusive on both ends).
///
/// Inclusion rules:
/// - Lines outside `from..=to`, draft lines (`EntryStatus::Draft`), and closing
///   entries (`EntryType::Closing`) are excluded.
/// - Posted and reversed entries (`EntryStatus::Posted | EntryStatus::Reversed`)
///   and reversing entries (`EntryType::Reversing`) are each counted on their
///   own `date`.
/// - Inactive revenue and expense accounts with eligible activity in `from..=to`
///   are included (never silently dropped).
/// - Revenue lines are credit-positive (`credit - debit`) and expense lines are
///   debit-positive (`debit - credit`), so contra accounts reduce their section
///   total.
/// - Rows are sorted deterministically by `(account_number, account_id)`.
pub fn profit_loss(
    lines: &[PostedLine],
    accounts: &[ProfitLossAccount],
    from: NaiveDate,
    to: NaiveDate,
) -> Result<ProfitLoss, LedgerError> {
    if to < from {
        return Err(LedgerError::InvalidPeriodRange {
            start_date: from,
            end_date: to,
        });
    }

    let account_by_id: HashMap<Uuid, &ProfitLossAccount> = accounts.iter().map(|a| (a.id, a)).collect();
    let mut by_account: BTreeMap<Uuid, (Cents, Cents)> = BTreeMap::new();

    for (line_idx, line) in lines.iter().enumerate() {
        if !is_eligible_pl_line(line, from, to) {
            continue;
        }
        if line.amount.is_zero() {
            return Err(LedgerError::ZeroAmount { line: line_idx });
        }
        if line.amount.is_negative() {
            return Err(LedgerError::NegativeAmount {
                line: line_idx,
                amount: line.amount,
            });
        }
        let acct = account_by_id.get(&line.account_id).ok_or(LedgerError::UnknownAccount {
            account_id: line.account_id,
        })?;

        if !matches!(acct.account_type, AccountType::Revenue | AccountType::Expense) {
            continue;
        }

        let bucket = by_account.entry(line.account_id).or_insert((Cents::ZERO, Cents::ZERO));
        match line.side {
            Side::Debit => {
                bucket.0 = bucket.0.checked_add(line.amount).ok_or(LedgerError::AmountOverflow)?;
            }
            Side::Credit => {
                bucket.1 = bucket.1.checked_add(line.amount).ok_or(LedgerError::AmountOverflow)?;
            }
        }
    }

    let mut revenue = Vec::new();
    let mut expenses = Vec::new();
    let mut revenue_total = Cents::ZERO;
    let mut expense_total = Cents::ZERO;

    for (account_id, (debits, credits)) in by_account {
        let acct = account_by_id[&account_id];
        let balance = section_balance(acct.account_type, debits, credits)?;
        let row = ProfitLossLine {
            account_id,
            account_number: acct.number.clone(),
            account_name: acct.name.clone(),
            account_type: acct.account_type,
            sub_type: acct.sub_type,
            active: acct.active,
            balance,
        };
        match acct.account_type {
            AccountType::Revenue => {
                revenue_total = revenue_total.checked_add(balance).ok_or(LedgerError::AmountOverflow)?;
                revenue.push(row);
            }
            AccountType::Expense => {
                expense_total = expense_total.checked_add(balance).ok_or(LedgerError::AmountOverflow)?;
                expenses.push(row);
            }
            AccountType::Asset | AccountType::Liability | AccountType::Equity => {}
        }
    }

    let sort_lines = |a: &ProfitLossLine, b: &ProfitLossLine| {
        a.account_number
            .cmp(&b.account_number)
            .then_with(|| a.account_id.cmp(&b.account_id))
    };
    revenue.sort_by(sort_lines);
    expenses.sort_by(sort_lines);

    let net_income = revenue_total
        .checked_sub(expense_total)
        .ok_or(LedgerError::AmountOverflow)?;

    Ok(ProfitLoss {
        from,
        to,
        revenue,
        revenue_total,
        expenses,
        expense_total,
        net_income,
    })
}

struct GroupedLineRow {
    line: ProfitLossLine,
    group_id: Option<Uuid>,
    group_name: String,
}

struct GroupedSummaryRow {
    group_id: Option<Uuid>,
    group_name: String,
    revenue: Cents,
    expenses: Cents,
    net_income: Cents,
}

struct GroupedAggregation {
    summaries: Vec<GroupedSummaryRow>,
    revenue: Vec<GroupedLineRow>,
    revenue_total: Cents,
    expenses: Vec<GroupedLineRow>,
    expense_total: Cents,
    net_income: Cents,
    warnings: Vec<String>,
    unassigned_line_count: usize,
    has_unassigned_amount: bool,
}

fn resolve_group_name(group_id: Option<Uuid>, names: &HashMap<Uuid, String>) -> String {
    match group_id {
        None => UNASSIGNED_LABEL.to_owned(),
        Some(id) => names.get(&id).cloned().unwrap_or_else(|| id.to_string()),
    }
}

fn aggregate_grouped(
    dimension_label: &str,
    lines: &[GroupedPostedLine],
    accounts: &[ProfitLossAccount],
    group_names: &HashMap<Uuid, String>,
    from: NaiveDate,
    to: NaiveDate,
) -> Result<GroupedAggregation, LedgerError> {
    if to < from {
        return Err(LedgerError::InvalidPeriodRange {
            start_date: from,
            end_date: to,
        });
    }

    let account_by_id: HashMap<Uuid, &ProfitLossAccount> = accounts.iter().map(|a| (a.id, a)).collect();
    let mut by_key: BTreeMap<(Uuid, Option<Uuid>), (Cents, Cents)> = BTreeMap::new();
    let mut unassigned_line_count: usize = 0;

    for (line_idx, gl) in lines.iter().enumerate() {
        let line = &gl.line;
        if !is_eligible_pl_line(line, from, to) {
            continue;
        }
        if line.amount.is_zero() {
            return Err(LedgerError::ZeroAmount { line: line_idx });
        }
        if line.amount.is_negative() {
            return Err(LedgerError::NegativeAmount {
                line: line_idx,
                amount: line.amount,
            });
        }
        let acct = account_by_id.get(&line.account_id).ok_or(LedgerError::UnknownAccount {
            account_id: line.account_id,
        })?;

        if !matches!(acct.account_type, AccountType::Revenue | AccountType::Expense) {
            continue;
        }

        if gl.group_id.is_none() {
            unassigned_line_count += 1;
        }

        let bucket = by_key
            .entry((line.account_id, gl.group_id))
            .or_insert((Cents::ZERO, Cents::ZERO));
        match line.side {
            Side::Debit => {
                bucket.0 = bucket.0.checked_add(line.amount).ok_or(LedgerError::AmountOverflow)?;
            }
            Side::Credit => {
                bucket.1 = bucket.1.checked_add(line.amount).ok_or(LedgerError::AmountOverflow)?;
            }
        }
    }

    let mut revenue = Vec::new();
    let mut expenses = Vec::new();
    let mut revenue_total = Cents::ZERO;
    let mut expense_total = Cents::ZERO;
    let mut summary_buckets: BTreeMap<Option<Uuid>, (Cents, Cents)> = BTreeMap::new();

    for ((account_id, group_id), (debits, credits)) in by_key {
        let acct = account_by_id[&account_id];
        let balance = section_balance(acct.account_type, debits, credits)?;
        let group_name = resolve_group_name(group_id, group_names);
        let row = GroupedLineRow {
            line: ProfitLossLine {
                account_id,
                account_number: acct.number.clone(),
                account_name: acct.name.clone(),
                account_type: acct.account_type,
                sub_type: acct.sub_type,
                active: acct.active,
                balance,
            },
            group_id,
            group_name,
        };

        let summary = summary_buckets.entry(group_id).or_insert((Cents::ZERO, Cents::ZERO));
        match acct.account_type {
            AccountType::Revenue => {
                revenue_total = revenue_total.checked_add(balance).ok_or(LedgerError::AmountOverflow)?;
                summary.0 = summary.0.checked_add(balance).ok_or(LedgerError::AmountOverflow)?;
                revenue.push(row);
            }
            AccountType::Expense => {
                expense_total = expense_total.checked_add(balance).ok_or(LedgerError::AmountOverflow)?;
                summary.1 = summary.1.checked_add(balance).ok_or(LedgerError::AmountOverflow)?;
                expenses.push(row);
            }
            AccountType::Asset | AccountType::Liability | AccountType::Equity => {}
        }
    }

    let sort_grouped_lines = |a: &GroupedLineRow, b: &GroupedLineRow| {
        a.line
            .account_number
            .cmp(&b.line.account_number)
            .then_with(|| a.line.account_id.cmp(&b.line.account_id))
            .then_with(|| a.group_id.is_none().cmp(&b.group_id.is_none()))
            .then_with(|| a.group_name.to_lowercase().cmp(&b.group_name.to_lowercase()))
            .then_with(|| a.group_name.cmp(&b.group_name))
            .then_with(|| a.group_id.cmp(&b.group_id))
    };
    revenue.sort_by(sort_grouped_lines);
    expenses.sort_by(sort_grouped_lines);

    let mut summaries: Vec<GroupedSummaryRow> = Vec::with_capacity(summary_buckets.len());
    for (group_id, (rev, exp)) in summary_buckets {
        let net = rev.checked_sub(exp).ok_or(LedgerError::AmountOverflow)?;
        summaries.push(GroupedSummaryRow {
            group_id,
            group_name: resolve_group_name(group_id, group_names),
            revenue: rev,
            expenses: exp,
            net_income: net,
        });
    }

    // Named groups alphabetically (case-insensitive), Unassigned (`None`) last.
    summaries.sort_by(|a, b| {
        a.group_id
            .is_none()
            .cmp(&b.group_id.is_none())
            .then_with(|| a.group_name.to_lowercase().cmp(&b.group_name.to_lowercase()))
            .then_with(|| a.group_name.cmp(&b.group_name))
            .then_with(|| a.group_id.cmp(&b.group_id))
    });

    let net_income = revenue_total
        .checked_sub(expense_total)
        .ok_or(LedgerError::AmountOverflow)?;

    let summary_totals: Vec<GroupSummaryTotals> = summaries
        .iter()
        .map(|s| GroupSummaryTotals {
            revenue: s.revenue,
            expenses: s.expenses,
            net_income: s.net_income,
        })
        .collect();
    let warnings = check_group_reconciliation(
        dimension_label,
        &summary_totals,
        revenue_total,
        expense_total,
        net_income,
    )?;

    let has_unassigned_amount = summaries
        .iter()
        .any(|s| s.group_id.is_none() && (!s.revenue.is_zero() || !s.expenses.is_zero()));

    Ok(GroupedAggregation {
        summaries,
        revenue,
        revenue_total,
        expenses,
        expense_total,
        net_income,
        warnings,
        unassigned_line_count,
        has_unassigned_amount,
    })
}

/// Computes a Profit & Loss report grouped by one segment type over `from..=to`.
///
/// - Each line carries its `segment_id` and `segment_name` (`None` / `"Unassigned"`
///   when no segment of this type is attached).
/// - `segment_summaries` are ordered alphabetically by name (case-insensitive),
///   with `"Unassigned"` always last.
/// - Runs [`check_group_reconciliation`] so any sum mismatch surfaces in `warnings`.
/// - When `require_full_classification` is `true` and non-zero unassigned
///   revenue or expense amounts exist, sets `classification_incomplete = true`
///   and reports `unassigned_count`.
#[allow(clippy::too_many_arguments)]
pub fn profit_loss_by_segment(
    lines: &[GroupedPostedLine],
    accounts: &[ProfitLossAccount],
    segment_type_id: Uuid,
    segment_type_name: String,
    segment_names: &HashMap<Uuid, String>,
    require_full_classification: bool,
    from: NaiveDate,
    to: NaiveDate,
) -> Result<ProfitLossBySegment, LedgerError> {
    let agg = aggregate_grouped("segment", lines, accounts, segment_names, from, to)?;
    let classification_incomplete = require_full_classification && agg.has_unassigned_amount;
    let unassigned_count = if classification_incomplete {
        agg.unassigned_line_count
    } else {
        0
    };

    Ok(ProfitLossBySegment {
        from,
        to,
        segment_type_id,
        segment_type_name,
        segment_summaries: agg
            .summaries
            .into_iter()
            .map(|s| ProfitLossSegmentSummary {
                segment_id: s.group_id,
                segment_name: s.group_name,
                revenue: s.revenue,
                expenses: s.expenses,
                net_income: s.net_income,
            })
            .collect(),
        revenue: agg
            .revenue
            .into_iter()
            .map(|r| ProfitLossSegmentLine {
                line: r.line,
                segment_id: r.group_id,
                segment_name: r.group_name,
            })
            .collect(),
        revenue_total: agg.revenue_total,
        expenses: agg
            .expenses
            .into_iter()
            .map(|r| ProfitLossSegmentLine {
                line: r.line,
                segment_id: r.group_id,
                segment_name: r.group_name,
            })
            .collect(),
        expense_total: agg.expense_total,
        net_income: agg.net_income,
        warnings: agg.warnings,
        classification_incomplete,
        unassigned_count,
    })
}

/// Computes a Profit & Loss report grouped by `journal_entries.contact_id` over
/// `from..=to`.
///
/// - Each line carries its `contact_id` and `contact_name` (`None` / `"Unassigned"`
///   when the entry has no contact).
/// - `contact_summaries` are ordered alphabetically by name (case-insensitive),
///   with `"Unassigned"` always last.
/// - Runs [`check_group_reconciliation`] so any sum mismatch surfaces in `warnings`.
pub fn profit_loss_by_contact(
    lines: &[GroupedPostedLine],
    accounts: &[ProfitLossAccount],
    contact_names: &HashMap<Uuid, String>,
    from: NaiveDate,
    to: NaiveDate,
) -> Result<ProfitLossByContact, LedgerError> {
    let agg = aggregate_grouped("contact", lines, accounts, contact_names, from, to)?;

    Ok(ProfitLossByContact {
        from,
        to,
        contact_summaries: agg
            .summaries
            .into_iter()
            .map(|s| ProfitLossContactSummary {
                contact_id: s.group_id,
                contact_name: s.group_name,
                revenue: s.revenue,
                expenses: s.expenses,
                net_income: s.net_income,
            })
            .collect(),
        revenue: agg
            .revenue
            .into_iter()
            .map(|r| ProfitLossContactLine {
                line: r.line,
                contact_id: r.group_id,
                contact_name: r.group_name,
            })
            .collect(),
        revenue_total: agg.revenue_total,
        expenses: agg
            .expenses
            .into_iter()
            .map(|r| ProfitLossContactLine {
                line: r.line,
                contact_id: r.group_id,
                contact_name: r.group_name,
            })
            .collect(),
        expense_total: agg.expense_total,
        net_income: agg.net_income,
        warnings: agg.warnings,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn d(y: i32, m: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, day).unwrap()
    }

    fn uid(n: u128) -> Uuid {
        Uuid::from_u128(n)
    }

    fn make_acct(
        id: u128,
        number: &str,
        name: &str,
        account_type: AccountType,
        sub_type: Option<AccountSubType>,
        normal_balance: NormalBalance,
        active: bool,
    ) -> ProfitLossAccount {
        ProfitLossAccount {
            id: uid(id),
            number: number.to_owned(),
            name: name.to_owned(),
            account_type,
            sub_type,
            normal_balance,
            active,
        }
    }

    fn pl_line(account_id: u128, side: Side, amount: i64, date: NaiveDate) -> PostedLine {
        PostedLine {
            account_id: uid(account_id),
            side,
            amount: Cents(amount),
            date,
            status: EntryStatus::Posted,
            entry_type: EntryType::Standard,
        }
    }

    #[test]
    fn default_date_range_starts_at_first_of_month() {
        assert_eq!(default_date_range(d(2026, 3, 15)), (d(2026, 3, 1), d(2026, 3, 15)));
        assert_eq!(default_date_range(d(2026, 2, 1)), (d(2026, 2, 1), d(2026, 2, 1)));
        assert_eq!(default_date_range(d(2024, 2, 29)), (d(2024, 2, 1), d(2024, 2, 29)));
    }

    #[test]
    fn prior_period_range_matches_same_length_immediately_before() {
        // 28-day Feb 2026 -> Jan 4..=Jan 31 (28 days)
        assert_eq!(
            prior_period_range(d(2026, 2, 1), d(2026, 2, 28)).unwrap(),
            (d(2026, 1, 4), d(2026, 1, 31))
        );
        // 31-day Mar 2026 -> Jan 29..=Feb 28 (31 days)
        assert_eq!(
            prior_period_range(d(2026, 3, 1), d(2026, 3, 31)).unwrap(),
            (d(2026, 1, 29), d(2026, 2, 28))
        );
        // Leap year 31-day Mar 2024 -> Jan 30..=Feb 29 (31 days)
        assert_eq!(
            prior_period_range(d(2024, 3, 1), d(2024, 3, 31)).unwrap(),
            (d(2024, 1, 30), d(2024, 2, 29))
        );
        // Year boundary Jan 2026 (31 days) -> Dec 1..=Dec 31 2025 (31 days)
        assert_eq!(
            prior_period_range(d(2026, 1, 1), d(2026, 1, 31)).unwrap(),
            (d(2025, 12, 1), d(2025, 12, 31))
        );
        // Single day -> previous day
        assert_eq!(
            prior_period_range(d(2026, 3, 15), d(2026, 3, 15)).unwrap(),
            (d(2026, 3, 14), d(2026, 3, 14))
        );
        // Full non-leap year 2026 (365 days) -> full year 2025
        assert_eq!(
            prior_period_range(d(2026, 1, 1), d(2026, 12, 31)).unwrap(),
            (d(2025, 1, 1), d(2025, 12, 31))
        );
        // Invalid range refused
        assert_eq!(
            prior_period_range(d(2026, 2, 10), d(2026, 2, 1)),
            Err(LedgerError::InvalidPeriodRange {
                start_date: d(2026, 2, 10),
                end_date: d(2026, 2, 1),
            })
        );
    }

    #[test]
    fn ungrouped_includes_inactive_contra_reversals_and_excludes_closing_drafts() {
        let accounts = vec![
            make_acct(
                1,
                "1010",
                "Cash",
                AccountType::Asset,
                Some(AccountSubType::Cash),
                NormalBalance::Debit,
                true,
            ),
            make_acct(
                2,
                "4010",
                "Sales",
                AccountType::Revenue,
                Some(AccountSubType::Income),
                NormalBalance::Credit,
                true,
            ),
            make_acct(
                3,
                "4090",
                "Sales Discounts",
                AccountType::Revenue,
                Some(AccountSubType::Income),
                NormalBalance::Debit,
                true,
            ),
            make_acct(
                4,
                "4900",
                "Legacy Revenue",
                AccountType::Revenue,
                Some(AccountSubType::OtherIncome),
                NormalBalance::Credit,
                false,
            ),
            make_acct(
                5,
                "5010",
                "Rent",
                AccountType::Expense,
                Some(AccountSubType::Rent),
                NormalBalance::Debit,
                true,
            ),
            make_acct(
                6,
                "5090",
                "Expense Rebates",
                AccountType::Expense,
                Some(AccountSubType::OtherExpense),
                NormalBalance::Credit,
                true,
            ),
        ];

        let mut closing_rev = pl_line(2, Side::Debit, 99_900, d(2026, 2, 1));
        closing_rev.entry_type = EntryType::Closing;

        let mut draft_rev = pl_line(2, Side::Credit, 77_700, d(2026, 2, 15));
        draft_rev.status = EntryStatus::Draft;

        // Reversed original on Feb 10 + same-day reversing entry -> nets to 0
        let mut orig_reversed = pl_line(2, Side::Credit, 30_000, d(2026, 2, 10));
        orig_reversed.status = EntryStatus::Reversed;
        let mut reversing = pl_line(2, Side::Debit, 30_000, d(2026, 2, 10));
        reversing.entry_type = EntryType::Reversing;

        // Cross-period void reversal: original in Jan (status Reversed), void reversal in Feb
        let mut jan_voided = pl_line(5, Side::Debit, 10_000, d(2026, 1, 20));
        jan_voided.status = EntryStatus::Reversed;
        let mut feb_void_rev = pl_line(5, Side::Credit, 10_000, d(2026, 2, 5));
        feb_void_rev.entry_type = EntryType::Reversing;

        let lines = vec![
            // Outside range (before)
            pl_line(2, Side::Credit, 11_100, d(2026, 1, 31)),
            // On from boundary: Sales $1,000, Contra-revenue Discounts $150
            pl_line(1, Side::Debit, 100_000, d(2026, 2, 1)),
            pl_line(2, Side::Credit, 100_000, d(2026, 2, 1)),
            pl_line(3, Side::Debit, 15_000, d(2026, 2, 1)),
            // Inactive revenue account $200
            pl_line(4, Side::Credit, 20_000, d(2026, 2, 14)),
            // On to boundary: Rent $400, Contra-expense Rebate $50
            pl_line(5, Side::Debit, 40_000, d(2026, 2, 28)),
            pl_line(6, Side::Credit, 5_000, d(2026, 2, 28)),
            // Outside range (after)
            pl_line(2, Side::Credit, 44_400, d(2026, 3, 1)),
            // Closing + draft + reversals
            closing_rev,
            draft_rev,
            orig_reversed,
            reversing,
            jan_voided,
            feb_void_rev,
        ];

        let rep = profit_loss(&lines, &accounts, d(2026, 2, 1), d(2026, 2, 28)).unwrap();
        // Revenue: Sales 1000 + (300 - 300) = 1000; Discounts -150; Legacy (inactive) +200 => 1050
        assert_eq!(rep.revenue.len(), 3);
        assert_eq!(rep.revenue[0].account_number, "4010");
        assert_eq!(rep.revenue[0].balance, Cents(100_000));
        assert_eq!(rep.revenue[0].sub_type, Some(AccountSubType::Income));
        assert!(rep.revenue[0].active);
        assert_eq!(rep.revenue[1].account_number, "4090");
        assert_eq!(rep.revenue[1].balance, Cents(-15_000));
        assert_eq!(rep.revenue[2].account_number, "4900");
        assert_eq!(rep.revenue[2].balance, Cents(20_000));
        assert!(!rep.revenue[2].active);
        assert_eq!(rep.revenue_total, Cents(105_000));

        // Expenses: Rent 400 - 100 (Feb void reversal) = 300; Rebates -50 => 250
        assert_eq!(rep.expenses.len(), 2);
        assert_eq!(rep.expenses[0].account_number, "5010");
        assert_eq!(rep.expenses[0].balance, Cents(30_000));
        assert_eq!(rep.expenses[1].account_number, "5090");
        assert_eq!(rep.expenses[1].balance, Cents(-5_000));
        assert_eq!(rep.expense_total, Cents(25_000));
        assert_eq!(rep.net_income, Cents(80_000));

        // Jan P&L still preserves the original $100 expense on Jan 20
        let jan = profit_loss(&lines, &accounts, d(2026, 1, 1), d(2026, 1, 31)).unwrap();
        assert_eq!(jan.revenue_total, Cents(11_100));
        assert_eq!(jan.expense_total, Cents(10_000));
        assert_eq!(jan.net_income, Cents(1_100));
    }

    #[test]
    fn segment_grouping_ordering_classification_and_reconciliation() {
        let accounts = vec![
            make_acct(
                1,
                "1010",
                "Cash",
                AccountType::Asset,
                Some(AccountSubType::Cash),
                NormalBalance::Debit,
                true,
            ),
            make_acct(
                2,
                "4010",
                "Rent Income",
                AccountType::Revenue,
                Some(AccountSubType::Income),
                NormalBalance::Credit,
                true,
            ),
            make_acct(
                3,
                "5010",
                "Repairs",
                AccountType::Expense,
                Some(AccountSubType::OtherExpense),
                NormalBalance::Debit,
                true,
            ),
        ];

        let seg_type = uid(100);
        let seg_oak = uid(101);
        let seg_birch = uid(102);
        let seg_maple = uid(103);
        let seg_names = HashMap::from([
            (seg_oak, "Oak Plaza".to_owned()),
            (seg_birch, "birch Court".to_owned()), // lowercase tests case-insensitive sort
            (seg_maple, "Maple Row".to_owned()),
        ]);

        let lines = vec![
            // Balance sheet unassigned line: must NOT increment unassigned_count
            GroupedPostedLine {
                line: pl_line(1, Side::Debit, 50_000, d(2026, 2, 10)),
                group_id: None,
            },
            // Oak: +$500 rev, $120 exp
            GroupedPostedLine {
                line: pl_line(2, Side::Credit, 50_000, d(2026, 2, 10)),
                group_id: Some(seg_oak),
            },
            GroupedPostedLine {
                line: pl_line(3, Side::Debit, 12_000, d(2026, 2, 11)),
                group_id: Some(seg_oak),
            },
            // birch: +$300 rev
            GroupedPostedLine {
                line: pl_line(2, Side::Credit, 30_000, d(2026, 2, 12)),
                group_id: Some(seg_birch),
            },
            // Maple: $50 exp
            GroupedPostedLine {
                line: pl_line(3, Side::Debit, 5_000, d(2026, 2, 13)),
                group_id: Some(seg_maple),
            },
            // Unassigned: +$200 rev, $80 exp (2 unassigned P&L lines)
            GroupedPostedLine {
                line: pl_line(2, Side::Credit, 20_000, d(2026, 2, 14)),
                group_id: None,
            },
            GroupedPostedLine {
                line: pl_line(3, Side::Debit, 8_000, d(2026, 2, 15)),
                group_id: None,
            },
        ];

        let rep = profit_loss_by_segment(
            &lines,
            &accounts,
            seg_type,
            "Property".to_owned(),
            &seg_names,
            true,
            d(2026, 2, 1),
            d(2026, 2, 28),
        )
        .unwrap();

        assert!(rep.warnings.is_empty());
        assert_eq!(rep.revenue_total, Cents(100_000));
        assert_eq!(rep.expense_total, Cents(25_000));
        assert_eq!(rep.net_income, Cents(75_000));
        assert!(rep.classification_incomplete);
        assert_eq!(rep.unassigned_count, 2);

        // Alphabetical case-insensitive, Unassigned strictly last
        let names: Vec<&str> = rep.segment_summaries.iter().map(|s| s.segment_name.as_str()).collect();
        assert_eq!(names, vec!["birch Court", "Maple Row", "Oak Plaza", "Unassigned"]);
        assert_eq!(rep.segment_summaries[0].net_income, Cents(30_000));
        assert_eq!(rep.segment_summaries[1].net_income, Cents(-5_000));
        assert_eq!(rep.segment_summaries[2].net_income, Cents(38_000));
        assert_eq!(rep.segment_summaries[3].segment_id, None);
        assert_eq!(rep.segment_summaries[3].revenue, Cents(20_000));
        assert_eq!(rep.segment_summaries[3].expenses, Cents(8_000));
        assert_eq!(rep.segment_summaries[3].net_income, Cents(12_000));

        // When require_full_classification is false, classification_incomplete is false
        let rep_relaxed = profit_loss_by_segment(
            &lines,
            &accounts,
            seg_type,
            "Property".to_owned(),
            &seg_names,
            false,
            d(2026, 2, 1),
            d(2026, 2, 28),
        )
        .unwrap();
        assert!(!rep_relaxed.classification_incomplete);
        assert_eq!(rep_relaxed.unassigned_count, 0);
    }

    #[test]
    fn segment_grouping_zero_net_unassigned_reversal_is_not_incomplete() {
        let accounts = vec![make_acct(
            2,
            "4010",
            "Rent Income",
            AccountType::Revenue,
            Some(AccountSubType::Income),
            NormalBalance::Credit,
            true,
        )];
        let seg_type = uid(100);
        let seg_oak = uid(101);
        let seg_names = HashMap::from([(seg_oak, "Oak".to_owned())]);

        let mut orig_reversed = pl_line(2, Side::Credit, 15_000, d(2026, 2, 10));
        orig_reversed.status = EntryStatus::Reversed;
        let mut reversing = pl_line(2, Side::Debit, 15_000, d(2026, 2, 10));
        reversing.entry_type = EntryType::Reversing;

        let lines = vec![
            GroupedPostedLine {
                line: pl_line(2, Side::Credit, 50_000, d(2026, 2, 5)),
                group_id: Some(seg_oak),
            },
            GroupedPostedLine {
                line: orig_reversed,
                group_id: None,
            },
            GroupedPostedLine {
                line: reversing,
                group_id: None,
            },
        ];

        let rep = profit_loss_by_segment(
            &lines,
            &accounts,
            seg_type,
            "Property".to_owned(),
            &seg_names,
            true,
            d(2026, 2, 1),
            d(2026, 2, 28),
        )
        .unwrap();
        assert_eq!(rep.revenue_total, Cents(50_000));
        assert!(!rep.classification_incomplete);
        assert_eq!(rep.unassigned_count, 0);
    }

    #[test]
    fn contact_grouping_orders_named_alphabetically_with_unassigned_last() {
        let accounts = vec![
            make_acct(
                2,
                "4010",
                "Services",
                AccountType::Revenue,
                Some(AccountSubType::Income),
                NormalBalance::Credit,
                true,
            ),
            make_acct(
                3,
                "5010",
                "Supplies",
                AccountType::Expense,
                Some(AccountSubType::OtherExpense),
                NormalBalance::Debit,
                true,
            ),
        ];

        let c_zebra = uid(201);
        let c_acme = uid(202);
        let c_unnamed = uid(203);
        let names = HashMap::from([(c_zebra, "Zebra Co".to_owned()), (c_acme, "Acme LLC".to_owned())]);

        let lines = vec![
            GroupedPostedLine {
                line: pl_line(2, Side::Credit, 40_000, d(2026, 2, 5)),
                group_id: Some(c_zebra),
            },
            GroupedPostedLine {
                line: pl_line(2, Side::Credit, 60_000, d(2026, 2, 6)),
                group_id: Some(c_acme),
            },
            GroupedPostedLine {
                line: pl_line(3, Side::Debit, 10_000, d(2026, 2, 7)),
                group_id: Some(c_acme),
            },
            GroupedPostedLine {
                line: pl_line(3, Side::Debit, 5_000, d(2026, 2, 8)),
                group_id: Some(c_unnamed),
            },
            GroupedPostedLine {
                line: pl_line(2, Side::Credit, 2_500, d(2026, 2, 9)),
                group_id: None,
            },
        ];

        let rep = profit_loss_by_contact(&lines, &accounts, &names, d(2026, 2, 1), d(2026, 2, 28)).unwrap();
        assert!(rep.warnings.is_empty());
        assert_eq!(rep.revenue_total, Cents(102_500));
        assert_eq!(rep.expense_total, Cents(15_000));
        assert_eq!(rep.net_income, Cents(87_500));

        // Unassigned must be last; unnamed UUID falls back to UUID string (never "Unassigned")
        assert_eq!(rep.contact_summaries.last().unwrap().contact_id, None);
        assert_eq!(rep.contact_summaries.last().unwrap().contact_name, "Unassigned");
        let unnamed_summary = rep
            .contact_summaries
            .iter()
            .find(|s| s.contact_id == Some(c_unnamed))
            .unwrap();
        assert_eq!(unnamed_summary.contact_name, c_unnamed.to_string());

        let pos_acme = rep
            .contact_summaries
            .iter()
            .position(|s| s.contact_id == Some(c_acme))
            .unwrap();
        let pos_zebra = rep
            .contact_summaries
            .iter()
            .position(|s| s.contact_id == Some(c_zebra))
            .unwrap();
        assert!(pos_acme < pos_zebra);
    }

    #[test]
    fn check_group_reconciliation_detects_mismatches() {
        let summaries = vec![
            GroupSummaryTotals {
                revenue: Cents(40_000),
                expenses: Cents(10_000),
                net_income: Cents(30_000),
            },
            GroupSummaryTotals {
                revenue: Cents(50_000),
                expenses: Cents(20_000),
                net_income: Cents(30_000),
            },
        ];

        // Exact match -> no warnings
        assert!(
            check_group_reconciliation("segment", &summaries, Cents(90_000), Cents(30_000), Cents(60_000))
                .unwrap()
                .is_empty()
        );

        // Revenue, expense, and net mismatches all reported
        let warnings =
            check_group_reconciliation("segment", &summaries, Cents(95_000), Cents(31_000), Cents(64_000)).unwrap();
        assert_eq!(warnings.len(), 3);
        assert!(warnings[0].contains("segment revenue sum"));
        assert!(warnings[1].contains("segment expense sum"));
        assert!(warnings[2].contains("segment net income sum"));
    }

    proptest! {
        #[test]
        fn prior_period_preserves_length_and_abuts_from(
            year in 2000i32..=2050,
            month in 1u32..=12,
            day in 1u32..=28,
            span_days in 0i64..=400,
        ) {
            let from = d(year, month, day);
            let to = from + TimeDelta::days(span_days);
            let (prior_from, prior_to) = prior_period_range(from, to).unwrap();

            prop_assert_eq!(prior_to.succ_opt(), Some(from));
            prop_assert_eq!(prior_to.signed_duration_since(prior_from), to.signed_duration_since(from));
            prop_assert!(prior_from <= prior_to);
        }

        #[test]
        fn grouped_totals_always_reconcile_with_ungrouped_profit_loss(
            entries in prop::collection::vec(
                (
                    0usize..4,       // account idx (0..2 rev, 2..4 exp)
                    prop::bool::ANY, // debit or credit
                    1i64..=100_000,  // positive cents
                    0i64..=60,       // day offset from 2026-01-01
                    0u8..4,          // group bucket: 0=None, 1..=3=Some
                ),
                0..40,
            ),
            require_full in prop::bool::ANY,
        ) {
            let accounts = vec![
                make_acct(1, "4010", "Rev A", AccountType::Revenue, Some(AccountSubType::Income), NormalBalance::Credit, true),
                make_acct(2, "4020", "Rev B", AccountType::Revenue, Some(AccountSubType::OtherIncome), NormalBalance::Debit, false),
                make_acct(3, "5010", "Exp A", AccountType::Expense, Some(AccountSubType::Cogs), NormalBalance::Debit, true),
                make_acct(4, "5020", "Exp B", AccountType::Expense, Some(AccountSubType::OtherExpense), NormalBalance::Credit, false),
            ];
            let seg_ids = [uid(501), uid(502), uid(503)];
            let seg_names = HashMap::from([
                (seg_ids[0], "Alpha".to_owned()),
                (seg_ids[1], "Beta".to_owned()),
                (seg_ids[2], "Gamma".to_owned()),
            ]);

            let grouped_lines: Vec<GroupedPostedLine> = entries
                .into_iter()
                .map(|(acc_idx, is_debit, amt, day_off, grp)| {
                    let line = PostedLine {
                        account_id: accounts[acc_idx].id,
                        side: if is_debit { Side::Debit } else { Side::Credit },
                        amount: Cents(amt),
                        date: d(2026, 1, 1) + TimeDelta::days(day_off),
                        status: EntryStatus::Posted,
                        entry_type: EntryType::Standard,
                    };
                    let group_id = if grp == 0 { None } else { Some(seg_ids[(grp - 1) as usize]) };
                    GroupedPostedLine { line, group_id }
                })
                .collect();
            let plain_lines: Vec<PostedLine> = grouped_lines.iter().map(|g| g.line).collect();

            let from = d(2026, 1, 15);
            let to = d(2026, 2, 15);
            let ungrouped = profit_loss(&plain_lines, &accounts, from, to).unwrap();
            let by_seg = profit_loss_by_segment(
                &grouped_lines,
                &accounts,
                uid(500),
                "Dept".to_owned(),
                &seg_names,
                require_full,
                from,
                to,
            )
            .unwrap();
            let by_contact = profit_loss_by_contact(&grouped_lines, &accounts, &seg_names, from, to).unwrap();

            prop_assert!(by_seg.warnings.is_empty());
            prop_assert!(by_contact.warnings.is_empty());
            prop_assert_eq!(by_seg.revenue_total, ungrouped.revenue_total);
            prop_assert_eq!(by_seg.expense_total, ungrouped.expense_total);
            prop_assert_eq!(by_seg.net_income, ungrouped.net_income);
            prop_assert_eq!(by_contact.revenue_total, ungrouped.revenue_total);
            prop_assert_eq!(by_contact.expense_total, ungrouped.expense_total);
            prop_assert_eq!(by_contact.net_income, ungrouped.net_income);

            // Unassigned summary, if present, is always last
            if let Some(pos) = by_seg.segment_summaries.iter().position(|s| s.segment_id.is_none()) {
                prop_assert_eq!(pos, by_seg.segment_summaries.len() - 1);
            }
            if let Some(pos) = by_contact.contact_summaries.iter().position(|s| s.contact_id.is_none()) {
                prop_assert_eq!(pos, by_contact.contact_summaries.len() - 1);
            }
        }
    }
}
