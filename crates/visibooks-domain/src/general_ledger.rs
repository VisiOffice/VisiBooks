//! Pure general ledger and account activity calculations (issue #31).
//!
//! No I/O, no clock, and no database. Every running balance, memo resolution,
//! truncation check, cursor encoding, and line-cap check lives here and is
//! tested independently of Postgres.

use std::collections::HashMap;
use std::fmt;

use chrono::NaiveDate;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::Cents;
use crate::account::{AccountType, NormalBalance};
use crate::cash_basis::CashBasisLineage;
use crate::ledger::{AccountTotals, EntryStatus, EntryType, LedgerError, Side, TrialBalanceAccount};

/// Maximum number of lines returned by an all-accounts `report.general_ledger`
/// call. Above this cap, the command refuses with `report_too_large` rather
/// than returning a partial ledger.
pub const GENERAL_LEDGER_MAX_LINES: usize = 200_000;

/// Default and maximum number of lines returned per page of
/// `report.account_activity`.
pub const ACCOUNT_ACTIVITY_DEFAULT_LIMIT: usize = 500;
pub const ACCOUNT_ACTIVITY_MAX_LIMIT: usize = 500;

/// Maximum Unicode character length of memos returned by
/// `report.account_activity`.
pub const ACCOUNT_ACTIVITY_MEMO_MAX_CHARS: usize = 80;

/// Raw posted (or reversed) journal line loaded by the store for general ledger
/// and account activity calculations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PostedDetailLine {
    pub id: Uuid,
    pub journal_entry_id: Uuid,
    pub account_id: Uuid,
    pub entry_date: NaiveDate,
    pub side: Side,
    pub amount: Cents,
    pub status: EntryStatus,
    pub entry_type: EntryType,
    pub line_memo: Option<String>,
    pub entry_memo: Option<String>,
    pub entry_contact_id: Option<Uuid>,
    pub position: i32,
}

impl PostedDetailLine {
    pub fn debit(&self) -> Cents {
        match self.side {
            Side::Debit => self.amount,
            Side::Credit => Cents::ZERO,
        }
    }

    pub fn credit(&self) -> Cents {
        match self.side {
            Side::Debit => Cents::ZERO,
            Side::Credit => self.amount,
        }
    }
}

/// Resolves the display memo for a journal line: non-blank line memo wins,
/// otherwise falls back to non-blank entry memo.
pub fn effective_line_memo(line_memo: Option<&str>, entry_memo: Option<&str>) -> Option<String> {
    line_memo
        .filter(|s| !s.trim().is_empty())
        .or_else(|| entry_memo.filter(|s| !s.trim().is_empty()))
        .map(str::to_owned)
}

/// Truncates `text` to at most `max_chars` Unicode scalar values, appending
/// `"..."` when truncated (matching ActiveSupport `String#truncate`).
pub fn truncate_memo(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    if max_chars <= 3 {
        return text.chars().take(max_chars).collect();
    }
    let mut out: String = text.chars().take(max_chars - 3).collect();
    out.push_str("...");
    out
}

/// Account metadata header included in single-account reports.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReportAccountSummary {
    pub id: Uuid,
    pub number: String,
    pub name: String,
    pub account_type: AccountType,
    pub normal_balance: NormalBalance,
    pub active: bool,
}

impl From<&TrialBalanceAccount> for ReportAccountSummary {
    fn from(a: &TrialBalanceAccount) -> Self {
        Self {
            id: a.id,
            number: a.number.clone(),
            name: a.name.clone(),
            account_type: a.account_type,
            normal_balance: a.normal_balance,
            active: a.active,
        }
    }
}

/// One line in a single-account [`AccountGeneralLedger`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GeneralLedgerLine {
    pub id: Uuid,
    pub journal_entry_id: Uuid,
    pub entry_date: NaiveDate,
    pub entry_type: EntryType,
    pub status: EntryStatus,
    pub memo: Option<String>,
    pub debit: Cents,
    pub credit: Cents,
    /// Running balance after this line, signed in the account's normal
    /// direction.
    pub running_balance: Cents,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_journal_line_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cash_basis_event: Option<CashBasisLineage>,
}

/// Single-account general ledger for `from..=to`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountGeneralLedger {
    pub account: ReportAccountSummary,
    pub from: NaiveDate,
    pub to: NaiveDate,
    pub exclude_closing: bool,
    pub opening_balance: Cents,
    pub closing_balance: Cents,
    pub line_count: usize,
    pub lines: Vec<GeneralLedgerLine>,
}

/// Computes a single-account general ledger over `from..=to` (inclusive).
///
/// Inclusion rules (matching [`crate::ledger::trial_balance`] and
/// [`crate::ledger::profit_loss_totals`]):
/// - Draft lines (`EntryStatus::Draft`) and lines outside `from..=to` or for
///   other accounts are ignored.
/// - Posted and reversed entries (`Posted | Reversed`) of every entry type are
///   included on their own date, except that when `exclude_closing` is `true`
///   (P&L drill-down), `EntryType::Closing` entries are excluded and
///   `opening_balance` is forced to `Cents::ZERO`.
/// - Output lines are sorted deterministically by `(entry_date ASC, id ASC)`.
/// - Running, opening, and closing balances are signed to `account.normal_balance`.
pub fn account_general_ledger(
    account: &TrialBalanceAccount,
    opening_totals: AccountTotals,
    lines: &[PostedDetailLine],
    from: NaiveDate,
    to: NaiveDate,
    exclude_closing: bool,
) -> Result<AccountGeneralLedger, LedgerError> {
    if to < from {
        return Err(LedgerError::InvalidPeriodRange {
            start_date: from,
            end_date: to,
        });
    }

    let opening_balance = if exclude_closing {
        Cents::ZERO
    } else {
        checked_signed_balance(account.normal_balance, opening_totals.debit, opening_totals.credit)?
    };

    let mut eligible: Vec<&PostedDetailLine> = Vec::new();
    for (idx, line) in lines.iter().enumerate() {
        if line.account_id != account.id || line.date_outside(from, to) || line.status == EntryStatus::Draft {
            continue;
        }
        if exclude_closing && line.entry_type == EntryType::Closing {
            continue;
        }
        validate_detail_line_amount(idx, line.amount)?;
        eligible.push(line);
    }

    eligible.sort_by(|a, b| a.entry_date.cmp(&b.entry_date).then_with(|| a.id.cmp(&b.id)));

    let mut running = opening_balance;
    let mut out_lines = Vec::with_capacity(eligible.len());

    for line in eligible {
        let debit = line.debit();
        let credit = line.credit();
        let delta = checked_signed_balance(account.normal_balance, debit, credit)?;
        running = running.checked_add(delta).ok_or(LedgerError::AmountOverflow)?;
        out_lines.push(GeneralLedgerLine {
            id: line.id,
            journal_entry_id: line.journal_entry_id,
            entry_date: line.entry_date,
            entry_type: line.entry_type,
            status: line.status,
            memo: effective_line_memo(line.line_memo.as_deref(), line.entry_memo.as_deref()),
            debit,
            credit,
            running_balance: running,
            source_journal_line_id: None,
            cash_basis_event: None,
        });
    }

    let line_count = out_lines.len();
    Ok(AccountGeneralLedger {
        account: ReportAccountSummary::from(account),
        from,
        to,
        exclude_closing,
        opening_balance,
        closing_balance: running,
        line_count,
        lines: out_lines,
    })
}

/// One flat line in an all-accounts [`AllAccountsGeneralLedger`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AllAccountsGeneralLedgerLine {
    pub id: Uuid,
    pub journal_entry_id: Uuid,
    pub entry_date: NaiveDate,
    pub entry_type: EntryType,
    pub status: EntryStatus,
    pub account_id: Uuid,
    pub account_number: String,
    pub account_name: String,
    pub account_type: AccountType,
    pub memo: Option<String>,
    /// The parent journal entry's `contact_id`, when set.
    /// Seam: `contact_name` will be populated once the `contacts` table lands.
    pub contact_id: Option<Uuid>,
    pub debit: Cents,
    pub credit: Cents,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_journal_line_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cash_basis_event: Option<CashBasisLineage>,
}

/// All-accounts flat general ledger for `from..=to`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AllAccountsGeneralLedger {
    pub from: NaiveDate,
    pub to: NaiveDate,
    pub exclude_closing: bool,
    pub line_count: usize,
    pub max_lines: usize,
    pub lines: Vec<AllAccountsGeneralLedgerLine>,
}

/// Errors specific to all-accounts general ledger generation.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum GeneralLedgerError {
    #[error(
        "general ledger has {count} lines in {from}..={to}, exceeding the maximum of {cap} lines per call; narrow the date range or filter to a single account"
    )]
    ReportTooLarge {
        count: usize,
        cap: usize,
        from: NaiveDate,
        to: NaiveDate,
    },
    #[error(transparent)]
    Ledger(#[from] LedgerError),
}

impl GeneralLedgerError {
    pub fn code(&self) -> &'static str {
        match self {
            GeneralLedgerError::ReportTooLarge { .. } => "report_too_large",
            GeneralLedgerError::Ledger(e) => e.code(),
        }
    }
}

/// Builds the flat all-accounts general ledger over `from..=to` (inclusive),
/// refusing with [`GeneralLedgerError::ReportTooLarge`] if more than `max_lines`
/// eligible lines fall in range.
///
/// Output lines are ordered deterministically by
/// `(entry_date ASC, journal_entry_id ASC, position ASC, id ASC)` so lines of
/// each journal entry remain grouped together.
pub fn all_accounts_general_ledger(
    accounts: &[TrialBalanceAccount],
    lines: &[PostedDetailLine],
    from: NaiveDate,
    to: NaiveDate,
    exclude_closing: bool,
    max_lines: usize,
) -> Result<AllAccountsGeneralLedger, GeneralLedgerError> {
    if to < from {
        return Err(LedgerError::InvalidPeriodRange {
            start_date: from,
            end_date: to,
        }
        .into());
    }

    let account_by_id: HashMap<Uuid, &TrialBalanceAccount> = accounts.iter().map(|a| (a.id, a)).collect();

    let mut eligible: Vec<(&PostedDetailLine, &TrialBalanceAccount)> = Vec::new();
    for (idx, line) in lines.iter().enumerate() {
        if line.date_outside(from, to) || line.status == EntryStatus::Draft {
            continue;
        }
        if exclude_closing && line.entry_type == EntryType::Closing {
            continue;
        }
        validate_detail_line_amount(idx, line.amount)?;
        let acct = account_by_id
            .get(&line.account_id)
            .copied()
            .ok_or(LedgerError::UnknownAccount {
                account_id: line.account_id,
            })?;
        eligible.push((line, acct));
    }

    if eligible.len() > max_lines {
        return Err(GeneralLedgerError::ReportTooLarge {
            count: eligible.len(),
            cap: max_lines,
            from,
            to,
        });
    }

    eligible.sort_by(|(a, _), (b, _)| {
        a.entry_date
            .cmp(&b.entry_date)
            .then_with(|| a.journal_entry_id.cmp(&b.journal_entry_id))
            .then_with(|| a.position.cmp(&b.position))
            .then_with(|| a.id.cmp(&b.id))
    });

    let out_lines: Vec<AllAccountsGeneralLedgerLine> = eligible
        .into_iter()
        .map(|(line, acct)| AllAccountsGeneralLedgerLine {
            id: line.id,
            journal_entry_id: line.journal_entry_id,
            entry_date: line.entry_date,
            entry_type: line.entry_type,
            status: line.status,
            account_id: acct.id,
            account_number: acct.number.clone(),
            account_name: acct.name.clone(),
            account_type: acct.account_type,
            memo: effective_line_memo(line.line_memo.as_deref(), line.entry_memo.as_deref()),
            contact_id: line.entry_contact_id,
            debit: line.debit(),
            credit: line.credit(),
            source_journal_line_id: None,
            cash_basis_event: None,
        })
        .collect();

    let line_count = out_lines.len();
    Ok(AllAccountsGeneralLedger {
        from,
        to,
        exclude_closing,
        line_count,
        max_lines,
        lines: out_lines,
    })
}

/// Keyset pagination cursor for `report.account_activity`, pinning the
/// `(entry_date, line_id)` position of the last returned line in
/// `(entry_date ASC, id ASC)` order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ActivityCursor {
    pub entry_date: NaiveDate,
    pub line_id: Uuid,
}

impl ActivityCursor {
    pub fn encode(self) -> String {
        format!("{}:{}", self.entry_date, self.line_id)
    }

    pub fn decode(raw: &str) -> Result<Self, CursorError> {
        let (date_str, id_str) = raw.trim().split_once(':').ok_or(CursorError)?;
        let entry_date = NaiveDate::parse_from_str(date_str, "%Y-%m-%d").map_err(|_| CursorError)?;
        let line_id = Uuid::parse_str(id_str).map_err(|_| CursorError)?;
        Ok(Self { entry_date, line_id })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CursorError;

impl fmt::Display for CursorError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("invalid continuation cursor")
    }
}

impl std::error::Error for CursorError {}

/// One compact line in [`AccountActivity`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountActivityLine {
    pub id: Uuid,
    pub journal_entry_id: Uuid,
    pub entry_date: NaiveDate,
    pub entry_type: EntryType,
    pub status: EntryStatus,
    pub memo: Option<String>,
    pub debit: Cents,
    pub credit: Cents,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_journal_line_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cash_basis_event: Option<CashBasisLineage>,
}

/// One page of compact account activity over `from..=to`.
///
/// Never truncates silently: when more lines exist beyond `limit`, `truncated`
/// is `true` and `next_cursor` carries the continuation cursor for the next
/// page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountActivity {
    pub account: ReportAccountSummary,
    pub from: NaiveDate,
    pub to: NaiveDate,
    pub line_count: usize,
    /// Net change across the returned lines on this page, signed in the
    /// account's normal direction.
    pub net_change: Cents,
    pub truncated: bool,
    pub next_cursor: Option<String>,
    pub lines: Vec<AccountActivityLine>,
}

/// Computes one page of [`AccountActivity`] from lines already filtered (or
/// unfiltered) for `account` in `from..=to`.
///
/// Callers querying Postgres fetch `limit + 1` rows after `cursor` so this
/// function sees whether additional rows remain without a separate count query;
/// callers passing a full slice get exact pagination after `cursor` too.
pub fn account_activity(
    account: &TrialBalanceAccount,
    lines: &[PostedDetailLine],
    from: NaiveDate,
    to: NaiveDate,
    cursor: Option<ActivityCursor>,
    limit: usize,
) -> Result<AccountActivity, LedgerError> {
    if to < from {
        return Err(LedgerError::InvalidPeriodRange {
            start_date: from,
            end_date: to,
        });
    }

    let mut eligible: Vec<&PostedDetailLine> = Vec::new();
    for (idx, line) in lines.iter().enumerate() {
        if line.account_id != account.id || line.date_outside(from, to) || line.status == EntryStatus::Draft {
            continue;
        }
        if let Some(c) = cursor
            && (line.entry_date < c.entry_date || (line.entry_date == c.entry_date && line.id <= c.line_id))
        {
            continue;
        }
        validate_detail_line_amount(idx, line.amount)?;
        eligible.push(line);
    }

    eligible.sort_by(|a, b| a.entry_date.cmp(&b.entry_date).then_with(|| a.id.cmp(&b.id)));

    let truncated = eligible.len() > limit;
    let page = if truncated { &eligible[..limit] } else { &eligible[..] };

    let mut debit_total = Cents::ZERO;
    let mut credit_total = Cents::ZERO;
    let mut out_lines = Vec::with_capacity(page.len());

    for line in page {
        let debit = line.debit();
        let credit = line.credit();
        debit_total = debit_total.checked_add(debit).ok_or(LedgerError::AmountOverflow)?;
        credit_total = credit_total.checked_add(credit).ok_or(LedgerError::AmountOverflow)?;
        let memo = effective_line_memo(line.line_memo.as_deref(), line.entry_memo.as_deref())
            .map(|m| truncate_memo(&m, ACCOUNT_ACTIVITY_MEMO_MAX_CHARS));
        out_lines.push(AccountActivityLine {
            id: line.id,
            journal_entry_id: line.journal_entry_id,
            entry_date: line.entry_date,
            entry_type: line.entry_type,
            status: line.status,
            memo,
            debit,
            credit,
            source_journal_line_id: None,
            cash_basis_event: None,
        });
    }

    let net_change = checked_signed_balance(account.normal_balance, debit_total, credit_total)?;
    let next_cursor = if truncated {
        out_lines.last().map(|last| {
            ActivityCursor {
                entry_date: last.entry_date,
                line_id: last.id,
            }
            .encode()
        })
    } else {
        None
    };

    let line_count = out_lines.len();
    Ok(AccountActivity {
        account: ReportAccountSummary::from(account),
        from,
        to,
        line_count,
        net_change,
        truncated,
        next_cursor,
        lines: out_lines,
    })
}

impl PostedDetailLine {
    fn date_outside(&self, from: NaiveDate, to: NaiveDate) -> bool {
        self.entry_date < from || self.entry_date > to
    }
}

fn validate_detail_line_amount(line_idx: usize, amount: Cents) -> Result<(), LedgerError> {
    if amount.is_zero() {
        return Err(LedgerError::ZeroAmount { line: line_idx });
    }
    if amount.is_negative() {
        return Err(LedgerError::NegativeAmount { line: line_idx, amount });
    }
    Ok(())
}

fn checked_signed_balance(normal_balance: NormalBalance, debit: Cents, credit: Cents) -> Result<Cents, LedgerError> {
    match normal_balance {
        NormalBalance::Debit => debit.checked_sub(credit),
        NormalBalance::Credit => credit.checked_sub(debit),
    }
    .ok_or(LedgerError::AmountOverflow)
}

impl AccountGeneralLedger {
    /// Attaches synthetic cash-basis lineage (`source_journal_line_id` and
    /// `cash_basis_event`) to any synthetic line produced by
    /// [`crate::cash_basis::transform_to_cash_basis`].
    pub fn attach_cash_basis_lineage(&mut self, lookup: impl Fn(Uuid) -> Option<CashBasisLineage>) {
        for line in &mut self.lines {
            if let Some(lineage) = lookup(line.id) {
                line.source_journal_line_id = Some(lineage.source_journal_line_id);
                line.cash_basis_event = Some(lineage);
            }
        }
    }
}

impl AllAccountsGeneralLedger {
    /// Attaches synthetic cash-basis lineage (`source_journal_line_id` and
    /// `cash_basis_event`) to any synthetic line produced by
    /// [`crate::cash_basis::transform_to_cash_basis`].
    pub fn attach_cash_basis_lineage(&mut self, lookup: impl Fn(Uuid) -> Option<CashBasisLineage>) {
        for line in &mut self.lines {
            if let Some(lineage) = lookup(line.id) {
                line.source_journal_line_id = Some(lineage.source_journal_line_id);
                line.cash_basis_event = Some(lineage);
            }
        }
    }
}

impl AccountActivity {
    /// Attaches synthetic cash-basis lineage (`source_journal_line_id` and
    /// `cash_basis_event`) to any synthetic line produced by
    /// [`crate::cash_basis::transform_to_cash_basis`].
    pub fn attach_cash_basis_lineage(&mut self, lookup: impl Fn(Uuid) -> Option<CashBasisLineage>) {
        for line in &mut self.lines {
            if let Some(lineage) = lookup(line.id) {
                line.source_journal_line_id = Some(lineage.source_journal_line_id);
                line.cash_basis_event = Some(lineage);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::{PostedLine, balance_sheet, profit_loss_totals, trial_balance};
    use proptest::prelude::*;

    fn d(y: i32, m: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, day).unwrap()
    }

    fn uid(n: u128) -> Uuid {
        Uuid::from_u128(n)
    }

    fn acct(id: u128, number: &str, name: &str, ty: AccountType, nb: NormalBalance) -> TrialBalanceAccount {
        TrialBalanceAccount {
            id: uid(id),
            number: number.into(),
            name: name.into(),
            account_type: ty,
            normal_balance: nb,
            active: true,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn line(
        id: u128,
        entry_id: u128,
        account_id: u128,
        date: NaiveDate,
        side: Side,
        amount: i64,
        status: EntryStatus,
        entry_type: EntryType,
        line_memo: Option<&str>,
        entry_memo: Option<&str>,
    ) -> PostedDetailLine {
        PostedDetailLine {
            id: uid(id),
            journal_entry_id: uid(entry_id),
            account_id: uid(account_id),
            entry_date: date,
            side,
            amount: Cents(amount),
            status,
            entry_type,
            line_memo: line_memo.map(str::to_owned),
            entry_memo: entry_memo.map(str::to_owned),
            entry_contact_id: None,
            position: 1,
        }
    }

    #[test]
    fn memo_resolution_and_truncation_handle_blank_and_unicode() {
        assert_eq!(
            effective_line_memo(Some("Line"), Some("Entry")).as_deref(),
            Some("Line")
        );
        assert_eq!(
            effective_line_memo(Some("   "), Some("Entry")).as_deref(),
            Some("Entry")
        );
        assert_eq!(effective_line_memo(None, Some("Entry")).as_deref(), Some("Entry"));
        assert_eq!(effective_line_memo(None, Some("   ")), None);
        assert_eq!(effective_line_memo(None, None), None);

        let exact = "a".repeat(80);
        assert_eq!(truncate_memo(&exact, 80), exact);

        let over = "a".repeat(81);
        let truncated = truncate_memo(&over, 80);
        assert_eq!(truncated.chars().count(), 80);
        assert!(truncated.ends_with("..."));

        let unicode = "é".repeat(90);
        let truncated_u = truncate_memo(&unicode, 80);
        assert_eq!(truncated_u.chars().count(), 80);
        assert!(truncated_u.ends_with("..."));
    }

    #[test]
    fn cursor_round_trips_and_rejects_malformed_input() {
        let c = ActivityCursor {
            entry_date: d(2026, 2, 15),
            line_id: uid(42),
        };
        let encoded = c.encode();
        assert_eq!(ActivityCursor::decode(&encoded).unwrap(), c);

        assert!(ActivityCursor::decode("").is_err());
        assert!(ActivityCursor::decode("not-a-cursor").is_err());
        assert!(ActivityCursor::decode("2026-02-30:00000000-0000-0000-0000-000000000001").is_err());
        assert!(ActivityCursor::decode("2026-02-15:not-a-uuid").is_err());
    }

    #[test]
    fn single_account_gl_computes_opening_running_closing_and_memo_fallback() {
        let cash = acct(1, "1010", "Cash", AccountType::Asset, NormalBalance::Debit);
        let opening = AccountTotals {
            account_id: cash.id,
            debit: Cents(100_000),
            credit: Cents::ZERO,
        };
        let lines = vec![
            // Out of order on purpose to verify deterministic (date, id) sort.
            line(
                20,
                2,
                1,
                d(2026, 2, 15),
                Side::Credit,
                30_000,
                EntryStatus::Posted,
                EntryType::Standard,
                None,
                Some("Rent payment"),
            ),
            line(
                10,
                1,
                1,
                d(2026, 2, 1),
                Side::Debit,
                50_000,
                EntryStatus::Posted,
                EntryType::Standard,
                Some("Wire deposit"),
                Some("Customer invoice"),
            ),
            // Draft must be excluded.
            line(
                15,
                3,
                1,
                d(2026, 2, 10),
                Side::Debit,
                99_999,
                EntryStatus::Draft,
                EntryType::Standard,
                None,
                Some("Draft"),
            ),
        ];

        let gl = account_general_ledger(&cash, opening, &lines, d(2026, 2, 1), d(2026, 2, 28), false).unwrap();
        assert_eq!(gl.opening_balance, Cents(100_000));
        assert_eq!(gl.closing_balance, Cents(120_000));
        assert_eq!(gl.line_count, 2);
        assert_eq!(gl.lines[0].id, uid(10));
        assert_eq!(gl.lines[0].memo.as_deref(), Some("Wire deposit"));
        assert_eq!(gl.lines[0].debit, Cents(50_000));
        assert_eq!(gl.lines[0].credit, Cents::ZERO);
        assert_eq!(gl.lines[0].running_balance, Cents(150_000));

        assert_eq!(gl.lines[1].id, uid(20));
        assert_eq!(gl.lines[1].memo.as_deref(), Some("Rent payment"));
        assert_eq!(gl.lines[1].debit, Cents::ZERO);
        assert_eq!(gl.lines[1].credit, Cents(30_000));
        assert_eq!(gl.lines[1].running_balance, Cents(120_000));
    }

    #[test]
    fn single_account_gl_credit_normal_and_pnl_exclude_closing() {
        let rev = acct(4, "4010", "Sales", AccountType::Revenue, NormalBalance::Credit);
        let opening = AccountTotals {
            account_id: rev.id,
            debit: Cents::ZERO,
            credit: Cents(10_000),
        };
        let lines = vec![
            line(
                1,
                10,
                4,
                d(2026, 2, 5),
                Side::Credit,
                25_000,
                EntryStatus::Posted,
                EntryType::Standard,
                None,
                Some("Feb sale"),
            ),
            line(
                2,
                11,
                4,
                d(2026, 2, 28),
                Side::Debit,
                35_000,
                EntryStatus::Posted,
                EntryType::Closing,
                None,
                Some("Year-end close"),
            ),
        ];

        // Standard GL: includes opening + closing -> closes to 0.
        let std_gl = account_general_ledger(&rev, opening, &lines, d(2026, 2, 1), d(2026, 2, 28), false).unwrap();
        assert_eq!(std_gl.opening_balance, Cents(10_000));
        assert_eq!(std_gl.line_count, 2);
        assert_eq!(std_gl.lines[0].running_balance, Cents(35_000));
        assert_eq!(std_gl.closing_balance, Cents::ZERO);

        // P&L drill-down (exclude_closing = true): opening forced to 0, closing excluded -> 25_000.
        let pnl_gl = account_general_ledger(&rev, opening, &lines, d(2026, 2, 1), d(2026, 2, 28), true).unwrap();
        assert_eq!(pnl_gl.opening_balance, Cents::ZERO);
        assert_eq!(pnl_gl.line_count, 1);
        assert_eq!(pnl_gl.lines[0].journal_entry_id, uid(10));
        assert_eq!(pnl_gl.closing_balance, Cents(25_000));
    }

    #[test]
    fn all_accounts_gl_enforces_cap_and_preserves_entry_order() {
        let cash = acct(1, "1010", "Cash", AccountType::Asset, NormalBalance::Debit);
        let rev = acct(4, "4010", "Sales", AccountType::Revenue, NormalBalance::Credit);
        let accounts = vec![cash, rev];
        let mut l1 = line(
            10,
            100,
            1,
            d(2026, 1, 5),
            Side::Debit,
            10_000,
            EntryStatus::Posted,
            EntryType::Standard,
            None,
            Some("Sale"),
        );
        l1.position = 1;
        l1.entry_contact_id = Some(uid(999));
        let mut l2 = line(
            11,
            100,
            4,
            d(2026, 1, 5),
            Side::Credit,
            10_000,
            EntryStatus::Posted,
            EntryType::Standard,
            None,
            Some("Sale"),
        );
        l2.position = 2;
        l2.entry_contact_id = Some(uid(999));

        let err = all_accounts_general_ledger(
            &accounts,
            &[l1.clone(), l2.clone()],
            d(2026, 1, 1),
            d(2026, 1, 31),
            false,
            1,
        )
        .unwrap_err();
        assert_eq!(err.code(), "report_too_large");

        let ok = all_accounts_general_ledger(&accounts, &[l2, l1], d(2026, 1, 1), d(2026, 1, 31), false, 2).unwrap();
        assert_eq!(ok.line_count, 2);
        assert_eq!(ok.lines[0].account_number, "1010");
        assert_eq!(ok.lines[0].contact_id, Some(uid(999)));
        assert_eq!(ok.lines[1].account_number, "4010");
        assert_eq!(ok.lines[1].contact_id, Some(uid(999)));
    }

    #[test]
    fn account_activity_paginates_with_cursor_and_truncation_flag() {
        let cash = acct(1, "1010", "Cash", AccountType::Asset, NormalBalance::Debit);
        let lines = vec![
            line(
                1,
                10,
                1,
                d(2026, 1, 5),
                Side::Debit,
                1_000,
                EntryStatus::Posted,
                EntryType::Standard,
                None,
                Some("A"),
            ),
            line(
                2,
                11,
                1,
                d(2026, 1, 10),
                Side::Debit,
                2_000,
                EntryStatus::Posted,
                EntryType::Standard,
                None,
                Some("B"),
            ),
            line(
                3,
                12,
                1,
                d(2026, 1, 10),
                Side::Credit,
                500,
                EntryStatus::Posted,
                EntryType::Standard,
                None,
                Some("C"),
            ),
            line(
                4,
                13,
                1,
                d(2026, 1, 20),
                Side::Debit,
                3_000,
                EntryStatus::Posted,
                EntryType::Standard,
                None,
                Some("D"),
            ),
        ];

        let p1 = account_activity(&cash, &lines, d(2026, 1, 1), d(2026, 1, 31), None, 2).unwrap();
        assert_eq!(p1.line_count, 2);
        assert_eq!(p1.net_change, Cents(3_000));
        assert!(p1.truncated);
        let c1 = ActivityCursor::decode(p1.next_cursor.as_deref().unwrap()).unwrap();
        assert_eq!(c1.line_id, uid(2));

        let p2 = account_activity(&cash, &lines, d(2026, 1, 1), d(2026, 1, 31), Some(c1), 2).unwrap();
        assert_eq!(p2.line_count, 2);
        assert_eq!(p2.net_change, Cents(2_500));
        assert!(!p2.truncated);
        assert!(p2.next_cursor.is_none());

        assert_eq!(p1.net_change + p2.net_change, Cents(5_500));
    }

    #[test]
    fn account_activity_default_500_cap_sets_truncated_and_continues_cleanly() {
        let cash = acct(1, "1010", "Cash", AccountType::Asset, NormalBalance::Debit);
        let lines: Vec<PostedDetailLine> = (1u128..=501)
            .map(|i| {
                line(
                    i,
                    1000 + i,
                    1,
                    d(2026, 1, 15),
                    Side::Debit,
                    100,
                    EntryStatus::Posted,
                    EntryType::Standard,
                    None,
                    Some("Line"),
                )
            })
            .collect();

        let p1 = account_activity(
            &cash,
            &lines,
            d(2026, 1, 1),
            d(2026, 1, 31),
            None,
            ACCOUNT_ACTIVITY_DEFAULT_LIMIT,
        )
        .unwrap();
        assert_eq!(p1.line_count, 500);
        assert_eq!(p1.net_change, Cents(50_000));
        assert!(p1.truncated);
        let cursor = ActivityCursor::decode(p1.next_cursor.as_deref().unwrap()).unwrap();
        assert_eq!(cursor.line_id, uid(500));

        let p2 = account_activity(
            &cash,
            &lines,
            d(2026, 1, 1),
            d(2026, 1, 31),
            Some(cursor),
            ACCOUNT_ACTIVITY_DEFAULT_LIMIT,
        )
        .unwrap();
        assert_eq!(p2.line_count, 1);
        assert_eq!(p2.net_change, Cents(100));
        assert!(!p2.truncated);
        assert!(p2.next_cursor.is_none());
        assert_eq!(p2.lines[0].id, uid(501));
    }

    fn arb_date() -> impl Strategy<Value = NaiveDate> {
        (0u32..90).prop_map(|offset| d(2026, 1, 1) + chrono::Days::new(u64::from(offset)))
    }

    proptest! {
        /// Property: for any set of balanced posted/reversed/closing entries,
        /// every account's GL closing balance ties to `trial_balance` and
        /// `balance_sheet`, P&L drill-downs (`exclude_closing = true`) sum to
        /// `profit_loss_totals`, and paginated `account_activity` covers every
        /// in-range line exactly once with matching net change.
        #[test]
        fn gl_and_activity_always_tie_to_trial_balance_balance_sheet_and_pnl(
            entries in prop::collection::vec(
                (arb_date(), 0usize..5, 0usize..5, 1i64..100_000i64, 0u8..4),
                1..40,
            ),
            from_offset in 0u32..45,
            span in 0u32..45,
        ) {
            let accounts = vec![
                acct(1, "1010", "Cash", AccountType::Asset, NormalBalance::Debit),
                acct(2, "2010", "AP", AccountType::Liability, NormalBalance::Credit),
                acct(3, "3010", "Equity", AccountType::Equity, NormalBalance::Credit),
                acct(4, "4010", "Revenue", AccountType::Revenue, NormalBalance::Credit),
                acct(5, "5010", "Expense", AccountType::Expense, NormalBalance::Debit),
            ];

            let from = d(2026, 1, 1) + chrono::Days::new(u64::from(from_offset));
            let to = from + chrono::Days::new(u64::from(span));

            let mut detail_lines = Vec::new();
            let mut posted_lines = Vec::new();
            let mut next_line_id: u128 = 1;

            for (entry_idx, (date, dr_idx, cr_idx, amt, kind)) in entries.into_iter().enumerate() {
                let entry_id = uid(1000 + entry_idx as u128);
                let (status, entry_type) = match kind {
                    0 => (EntryStatus::Posted, EntryType::Standard),
                    1 => (EntryStatus::Reversed, EntryType::Standard),
                    2 => (EntryStatus::Posted, EntryType::Reversing),
                    _ => (EntryStatus::Posted, EntryType::Closing),
                };
                for (pos, (idx, side)) in [(dr_idx, Side::Debit), (cr_idx, Side::Credit)].into_iter().enumerate() {
                    let account_id = accounts[idx].id;
                    detail_lines.push(PostedDetailLine {
                        id: uid(next_line_id),
                        journal_entry_id: entry_id,
                        account_id,
                        entry_date: date,
                        side,
                        amount: Cents(amt),
                        status,
                        entry_type,
                        line_memo: None,
                        entry_memo: Some(format!("E{entry_idx}")),
                        entry_contact_id: None,
                        position: (pos + 1) as i32,
                    });
                    next_line_id += 1;
                    posted_lines.push(PostedLine {
                        account_id,
                        side,
                        amount: Cents(amt),
                        date,
                        status,
                        entry_type,
                    });
                }
            }

            let tb = trial_balance(&posted_lines, &accounts, to).unwrap();
            let bs = balance_sheet(&posted_lines, &accounts, to).unwrap();
            let pl = profit_loss_totals(&posted_lines, &accounts, from, to).unwrap();

            let mut pnl_rev_sum = Cents::ZERO;
            let mut pnl_exp_sum = Cents::ZERO;

            for account in &accounts {
                let mut open_dr = Cents::ZERO;
                let mut open_cr = Cents::ZERO;
                for l in &detail_lines {
                    if l.account_id == account.id && l.entry_date < from {
                        open_dr += l.debit();
                        open_cr += l.credit();
                    }
                }
                let opening = AccountTotals {
                    account_id: account.id,
                    debit: open_dr,
                    credit: open_cr,
                };

                let gl = account_general_ledger(account, opening, &detail_lines, from, to, false).unwrap();
                let tb_bal = tb.account(account.id).map(|r| r.balance).unwrap_or(Cents::ZERO);
                prop_assert_eq!(gl.closing_balance, tb_bal);

                // Ties to balance sheet for B/S accounts (all standard normal balances here).
                match account.account_type {
                    AccountType::Asset => {
                        let bs_bal = bs.assets.iter().find(|r| r.account_id == account.id).map(|r| r.balance).unwrap_or(Cents::ZERO);
                        prop_assert_eq!(gl.closing_balance, bs_bal);
                    }
                    AccountType::Liability => {
                        let bs_bal = bs.liabilities.iter().find(|r| r.account_id == account.id).map(|r| r.balance).unwrap_or(Cents::ZERO);
                        prop_assert_eq!(gl.closing_balance, bs_bal);
                    }
                    AccountType::Equity => {
                        let bs_bal = bs.equity.iter().find(|r| r.account_id == account.id).map(|r| r.balance).unwrap_or(Cents::ZERO);
                        prop_assert_eq!(gl.closing_balance, bs_bal);
                    }
                    AccountType::Revenue => {
                        let pnl_gl = account_general_ledger(account, opening, &detail_lines, from, to, true).unwrap();
                        prop_assert_eq!(pnl_gl.opening_balance, Cents::ZERO);
                        pnl_rev_sum += pnl_gl.closing_balance;
                    }
                    AccountType::Expense => {
                        let pnl_gl = account_general_ledger(account, opening, &detail_lines, from, to, true).unwrap();
                        prop_assert_eq!(pnl_gl.opening_balance, Cents::ZERO);
                        pnl_exp_sum += pnl_gl.closing_balance;
                    }
                }

                // Paginated account_activity with page size 3 visits every GL line once
                // and sums to gl.closing_balance - gl.opening_balance.
                let mut cursor = None;
                let mut seen_ids = Vec::new();
                let mut total_net = Cents::ZERO;
                loop {
                    let page = account_activity(account, &detail_lines, from, to, cursor, 3).unwrap();
                    seen_ids.extend(page.lines.iter().map(|l| l.id));
                    total_net += page.net_change;
                    if !page.truncated {
                        prop_assert!(page.next_cursor.is_none());
                        break;
                    }
                    cursor = Some(ActivityCursor::decode(page.next_cursor.as_deref().unwrap()).unwrap());
                }
                let expected_ids: Vec<Uuid> = gl.lines.iter().map(|l| l.id).collect();
                prop_assert_eq!(seen_ids, expected_ids);
                prop_assert_eq!(total_net, gl.closing_balance - gl.opening_balance);
            }

            prop_assert_eq!(pnl_rev_sum, pl.revenue);
            prop_assert_eq!(pnl_exp_sum, pl.expenses);

            // All-accounts GL balances to zero across the range.
            let all_gl = all_accounts_general_ledger(&accounts, &detail_lines, from, to, false, GENERAL_LEDGER_MAX_LINES).unwrap();
            let sum_dr: i64 = all_gl.lines.iter().map(|l| l.debit.0).sum();
            let sum_cr: i64 = all_gl.lines.iter().map(|l| l.credit.0).sum();
            prop_assert_eq!(sum_dr, sum_cr);
        }
    }
}
