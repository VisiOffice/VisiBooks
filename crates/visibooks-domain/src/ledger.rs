//! Double-entry ledger invariants, entry validation, reversal construction, and
//! trial balance calculation.
//!
//! Pure rules with no I/O, no clock, and no database. Every entry posted to the
//! ledger must satisfy these invariants (enforced here and again in Postgres).

use std::collections::BTreeMap;

use chrono::NaiveDate;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::Cents;

/// Which side of a double-entry ledger a line posts to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Side {
    Debit,
    Credit,
}

impl Side {
    /// Returns the opposite side (`Debit` <-> `Credit`).
    pub fn flip(self) -> Side {
        match self {
            Side::Debit => Side::Credit,
            Side::Credit => Side::Debit,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Side::Debit => "debit",
            Side::Credit => "credit",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "debit" => Side::Debit,
            "credit" => Side::Credit,
            _ => return None,
        })
    }
}

/// Lifecycle status of a journal entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntryStatus {
    Draft,
    Posted,
    Reversed,
}

impl EntryStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            EntryStatus::Draft => "draft",
            EntryStatus::Posted => "posted",
            EntryStatus::Reversed => "reversed",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "draft" => EntryStatus::Draft,
            "posted" => EntryStatus::Posted,
            "reversed" => EntryStatus::Reversed,
            _ => return None,
        })
    }
}

/// Classification of a journal entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntryType {
    Standard,
    Adjusting,
    Closing,
    Reversing,
}

impl EntryType {
    pub fn as_str(self) -> &'static str {
        match self {
            EntryType::Standard => "standard",
            EntryType::Adjusting => "adjusting",
            EntryType::Closing => "closing",
            EntryType::Reversing => "reversing",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "standard" => EntryType::Standard,
            "adjusting" => EntryType::Adjusting,
            "closing" => EntryType::Closing,
            "reversing" => EntryType::Reversing,
            _ => return None,
        })
    }
}

/// Entry types allowed when a caller creates or edits a manual draft.
///
/// `closing` and `reversing` are derived only by dedicated workflows, never
/// accepted from client input on manual drafts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ManualEntryType {
    #[default]
    Standard,
    Adjusting,
}

impl From<ManualEntryType> for EntryType {
    fn from(value: ManualEntryType) -> Self {
        match value {
            ManualEntryType::Standard => EntryType::Standard,
            ManualEntryType::Adjusting => EntryType::Adjusting,
        }
    }
}

/// Where a journal entry originated. Derived by the command, never accepted
/// from client input on manual drafts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntrySource {
    Manual,
    Import,
    Rule,
    OwnerAllocation,
}

impl EntrySource {
    pub fn as_str(self) -> &'static str {
        match self {
            EntrySource::Manual => "manual",
            EntrySource::Import => "import",
            EntrySource::Rule => "rule",
            EntrySource::OwnerAllocation => "owner_allocation",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "manual" => EntrySource::Manual,
            "import" => EntrySource::Import,
            "rule" => EntrySource::Rule,
            "owner_allocation" => EntrySource::OwnerAllocation,
            _ => return None,
        })
    }
}

/// Normal vs opening-balance entry kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntryKind {
    Normal,
    Opening,
}

impl EntryKind {
    pub fn as_str(self) -> &'static str {
        match self {
            EntryKind::Normal => "normal",
            EntryKind::Opening => "opening",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "normal" => EntryKind::Normal,
            "opening" => EntryKind::Opening,
            _ => return None,
        })
    }
}

/// Status of an accounting period. Only `Open` accepts new postings or edits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PeriodStatus {
    Open,
    Closed,
    Locked,
}

impl PeriodStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            PeriodStatus::Open => "open",
            PeriodStatus::Closed => "closed",
            PeriodStatus::Locked => "locked",
        }
    }

    /// Whether postings and draft edits are permitted in this period status.
    pub fn accepts_postings(self) -> bool {
        matches!(self, PeriodStatus::Open)
    }
}

impl From<crate::period::PeriodStatus> for PeriodStatus {
    fn from(status: crate::period::PeriodStatus) -> Self {
        match status {
            crate::period::PeriodStatus::Open => PeriodStatus::Open,
            crate::period::PeriodStatus::Closed => PeriodStatus::Closed,
        }
    }
}

/// Inclusive date bounds and status of an accounting period.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeriodWindow {
    pub start_date: NaiveDate,
    pub end_date: NaiveDate,
    pub status: PeriodStatus,
}

impl PeriodWindow {
    pub fn validate(&self) -> Result<(), LedgerError> {
        if self.end_date < self.start_date {
            return Err(LedgerError::InvalidPeriodRange {
                start_date: self.start_date,
                end_date: self.end_date,
            });
        }
        Ok(())
    }

    /// Inclusive date membership check (`start_date <= date <= end_date`).
    pub fn contains(&self, date: NaiveDate) -> bool {
        date >= self.start_date && date <= self.end_date
    }

    pub fn accepts_postings(&self) -> bool {
        self.status.accepts_postings()
    }
}

/// One line of a journal entry: a positive amount on either the debit or credit
/// side of an account.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JournalLine {
    pub account_id: Uuid,
    pub side: Side,
    pub amount: Cents,
    pub memo: Option<String>,
}

impl JournalLine {
    pub fn debit(account_id: Uuid, amount: Cents, memo: Option<String>) -> Self {
        Self {
            account_id,
            side: Side::Debit,
            amount,
            memo,
        }
    }

    pub fn credit(account_id: Uuid, amount: Cents, memo: Option<String>) -> Self {
        Self {
            account_id,
            side: Side::Credit,
            amount,
            memo,
        }
    }

    /// Builds a line from separate debit and credit amounts (as stored in SQL
    /// rows or Rails-shaped input), enforcing that both are non-negative and
    /// strictly one side is positive.
    pub fn from_amounts(
        account_id: Uuid,
        debit: Cents,
        credit: Cents,
        memo: Option<String>,
    ) -> Result<Self, LedgerError> {
        if debit.is_negative() {
            return Err(LedgerError::NegativeAmount { line: 0, amount: debit });
        }
        if credit.is_negative() {
            return Err(LedgerError::NegativeAmount {
                line: 0,
                amount: credit,
            });
        }
        match (debit.is_positive(), credit.is_positive()) {
            (true, true) => Err(LedgerError::BothDebitAndCredit { line: 0 }),
            (false, false) => Err(LedgerError::ZeroAmount { line: 0 }),
            (true, false) => Ok(Self::debit(account_id, debit, memo)),
            (false, true) => Ok(Self::credit(account_id, credit, memo)),
        }
    }

    pub fn debit_amount(&self) -> Cents {
        match self.side {
            Side::Debit => self.amount,
            Side::Credit => Cents::ZERO,
        }
    }

    pub fn credit_amount(&self) -> Cents {
        match self.side {
            Side::Debit => Cents::ZERO,
            Side::Credit => self.amount,
        }
    }

    /// Returns a copy of this line on the opposite side (`Debit` <-> `Credit`).
    pub fn reversed(&self) -> Self {
        Self {
            account_id: self.account_id,
            side: self.side.flip(),
            amount: self.amount,
            memo: self.memo.clone(),
        }
    }
}

/// A journal entry with its posting date, optional memo, lines, and optional
/// link to the entry it reverses.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JournalEntry {
    pub date: NaiveDate,
    pub memo: Option<String>,
    pub lines: Vec<JournalLine>,
    /// Set when this entry reverses a previously posted entry.
    pub reversal_of: Option<Uuid>,
}

impl JournalEntry {
    pub fn new(date: NaiveDate, memo: Option<String>, lines: Vec<JournalLine>) -> Self {
        Self {
            date,
            memo,
            lines,
            reversal_of: None,
        }
    }

    /// Validates all double-entry invariants on this entry.
    pub fn validate(&self) -> Result<EntryTotals, LedgerError> {
        validate_entry(self)
    }

    /// Projects this entry's lines into [`PostedLine`]s carrying `self.date`.
    /// Validates the entry first so an invalid entry cannot be projected.
    pub fn to_posted_lines(&self) -> Result<Vec<PostedLine>, LedgerError> {
        self.validate()?;
        Ok(self
            .lines
            .iter()
            .map(|l| PostedLine {
                account_id: l.account_id,
                side: l.side,
                amount: l.amount,
                date: self.date,
            })
            .collect())
    }
}

/// Balanced totals returned when an entry passes validation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct EntryTotals {
    pub debits: Cents,
    pub credits: Cents,
}

impl EntryTotals {
    /// Total amount on each side (equal to both `debits` and `credits`).
    pub fn total(self) -> Cents {
        self.debits
    }
}

/// Context needed to check whether a journal entry may be posted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PostingContext {
    pub status: EntryStatus,
    pub kind: EntryKind,
    pub period: PeriodWindow,
    /// When `Some`, normal entries must be on or after this date, and opening
    /// entries must be on this exact date.
    pub ledger_start_date: Option<NaiveDate>,
    /// When `true` (company books), normal entries cannot post until a ledger
    /// start date has been configured via opening balances.
    pub require_ledger_start_date: bool,
}

/// Rule violations returned by ledger validation, reversal, and trial balance
/// functions.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LedgerError {
    #[error("journal entry has no lines (at least 2 required)")]
    NoLines,

    #[error("journal entry has only 1 line (at least 2 required)")]
    SingleLine,

    #[error("line {} must have a non-zero amount", .line + 1)]
    ZeroAmount { line: usize },

    #[error("line {} has negative amount {amount} (amounts must be positive)", .line + 1)]
    NegativeAmount { line: usize, amount: Cents },

    #[error("line {} cannot have both debit and credit amounts", .line + 1)]
    BothDebitAndCredit { line: usize },

    #[error("line amounts overflow supported range")]
    AmountOverflow,

    #[error("journal entry is unbalanced: debits {debits}, credits {credits}, difference {difference}")]
    Unbalanced {
        debits: Cents,
        credits: Cents,
        /// `debits - credits`: positive when debits exceed credits, negative
        /// when credits exceed debits.
        difference: Cents,
    },

    #[error("entry must be a draft (current status: {})", .status.as_str())]
    EntryNotDraft { status: EntryStatus },

    #[error("entry is immutable once {}", .status.as_str())]
    EntryImmutable { status: EntryStatus },

    #[error("only posted entries can be reversed (current status: {})", .status.as_str())]
    EntryNotPosted { status: EntryStatus },

    #[error("entry has already been reversed")]
    EntryAlreadyReversed,

    #[error("cannot reverse a reversing entry")]
    CannotReverseReversal,

    #[error("period is {} and does not accept postings", .status.as_str())]
    PeriodNotOpen { status: PeriodStatus },

    #[error("entry date {entry_date} is outside period {start_date}..={end_date}")]
    DateOutsidePeriod {
        entry_date: NaiveDate,
        start_date: NaiveDate,
        end_date: NaiveDate,
    },

    #[error("period end date {end_date} is before start date {start_date}")]
    InvalidPeriodRange { start_date: NaiveDate, end_date: NaiveDate },

    #[error("opening balances must be set before posting entries")]
    LedgerStartDateMissing,

    #[error("entry date {entry_date} cannot be before ledger start date {ledger_start_date}")]
    DateBeforeLedgerStart {
        entry_date: NaiveDate,
        ledger_start_date: NaiveDate,
    },

    #[error("opening entry date {entry_date} must equal ledger start date {ledger_start_date}")]
    OpeningDateMismatch {
        entry_date: NaiveDate,
        ledger_start_date: NaiveDate,
    },
}

impl LedgerError {
    /// Stable machine-readable error code for command refusals.
    pub fn code(&self) -> &'static str {
        match self {
            LedgerError::NoLines => "no_lines",
            LedgerError::SingleLine => "single_line",
            LedgerError::ZeroAmount { .. } => "zero_amount",
            LedgerError::NegativeAmount { .. } => "negative_amount",
            LedgerError::BothDebitAndCredit { .. } => "both_debit_and_credit",
            LedgerError::AmountOverflow => "amount_overflow",
            LedgerError::Unbalanced { .. } => "unbalanced",
            LedgerError::EntryNotDraft { .. } => "entry_not_draft",
            LedgerError::EntryImmutable { .. } => "entry_immutable",
            LedgerError::EntryNotPosted { .. } => "entry_not_posted",
            LedgerError::EntryAlreadyReversed => "entry_already_reversed",
            LedgerError::CannotReverseReversal => "cannot_reverse_reversal",
            LedgerError::PeriodNotOpen { .. } => "period_not_open",
            LedgerError::DateOutsidePeriod { .. } => "date_outside_period",
            LedgerError::InvalidPeriodRange { .. } => "invalid_period_range",
            LedgerError::LedgerStartDateMissing => "ledger_start_date_missing",
            LedgerError::DateBeforeLedgerStart { .. } => "date_before_ledger_start",
            LedgerError::OpeningDateMismatch { .. } => "opening_date_mismatch",
        }
    }
}

/// Validates a journal entry's structural and double-entry invariants:
///
/// - At least 2 lines (`NoLines`, `SingleLine`).
/// - Every line has a strictly positive `Cents` amount (`ZeroAmount`, `NegativeAmount`).
/// - Running totals do not overflow `i64` (`AmountOverflow`).
/// - Total debits equal total credits (`Unbalanced`, reporting the signed difference `debits - credits`).
pub fn validate_entry(entry: &JournalEntry) -> Result<EntryTotals, LedgerError> {
    match entry.lines.len() {
        0 => return Err(LedgerError::NoLines),
        1 => return Err(LedgerError::SingleLine),
        _ => {}
    }

    let mut debits = Cents::ZERO;
    let mut credits = Cents::ZERO;

    for (line_idx, line) in entry.lines.iter().enumerate() {
        if line.amount.is_zero() {
            return Err(LedgerError::ZeroAmount { line: line_idx });
        }
        if line.amount.is_negative() {
            return Err(LedgerError::NegativeAmount {
                line: line_idx,
                amount: line.amount,
            });
        }
        match line.side {
            Side::Debit => {
                debits = debits.checked_add(line.amount).ok_or(LedgerError::AmountOverflow)?;
            }
            Side::Credit => {
                credits = credits.checked_add(line.amount).ok_or(LedgerError::AmountOverflow)?;
            }
        }
    }

    if debits != credits {
        // Both debits and credits are in 0..=i64::MAX, so debits - credits
        // always fits in i64 without overflow.
        let difference = debits - credits;
        return Err(LedgerError::Unbalanced {
            debits,
            credits,
            difference,
        });
    }

    debug_assert!(debits.is_positive(), "validated entry always has positive total");
    Ok(EntryTotals { debits, credits })
}

/// Validates a draft entry against its target period (must be open and contain
/// `entry.date`) and double-entry line invariants.
pub fn validate_draft(entry: &JournalEntry, period: PeriodWindow) -> Result<EntryTotals, LedgerError> {
    period.validate()?;
    if !period.accepts_postings() {
        return Err(LedgerError::PeriodNotOpen { status: period.status });
    }
    if !period.contains(entry.date) {
        return Err(LedgerError::DateOutsidePeriod {
            entry_date: entry.date,
            start_date: period.start_date,
            end_date: period.end_date,
        });
    }
    validate_entry(entry)
}

/// Formats the opaque optimistic-concurrency version token for a journal entry.
pub fn format_edit_version(id: Uuid, edit_revision: i64) -> String {
    format!("je-{id}-{edit_revision}")
}

/// Computes the `EntryType` for a duplicated manual draft.
///
/// Reversing and closing entries duplicate as `Standard` so manual drafts never
/// carry workflow-only entry types; `Standard` and `Adjusting` are preserved.
pub fn duplicate_entry_type(original: EntryType) -> EntryType {
    match original {
        EntryType::Standard => EntryType::Standard,
        EntryType::Adjusting => EntryType::Adjusting,
        EntryType::Closing | EntryType::Reversing => EntryType::Standard,
    }
}

/// Validates that an entry may be posted given its current status, target
/// period, and ledger start date rules.
pub fn validate_for_posting(entry: &JournalEntry, ctx: PostingContext) -> Result<EntryTotals, LedgerError> {
    if ctx.status != EntryStatus::Draft {
        return Err(LedgerError::EntryNotDraft { status: ctx.status });
    }
    ctx.period.validate()?;
    if !ctx.period.accepts_postings() {
        return Err(LedgerError::PeriodNotOpen {
            status: ctx.period.status,
        });
    }
    if !ctx.period.contains(entry.date) {
        return Err(LedgerError::DateOutsidePeriod {
            entry_date: entry.date,
            start_date: ctx.period.start_date,
            end_date: ctx.period.end_date,
        });
    }
    match ctx.kind {
        EntryKind::Normal => {
            if ctx.require_ledger_start_date && ctx.ledger_start_date.is_none() {
                return Err(LedgerError::LedgerStartDateMissing);
            }
            if let Some(start) = ctx.ledger_start_date
                && entry.date < start
            {
                return Err(LedgerError::DateBeforeLedgerStart {
                    entry_date: entry.date,
                    ledger_start_date: start,
                });
            }
        }
        EntryKind::Opening => {
            if let Some(start) = ctx.ledger_start_date
                && entry.date != start
            {
                return Err(LedgerError::OpeningDateMismatch {
                    entry_date: entry.date,
                    ledger_start_date: start,
                });
            }
        }
    }

    validate_entry(entry)
}

/// Posted and reversed entries never change; only drafts may be edited or
/// deleted.
pub fn ensure_mutable(status: EntryStatus) -> Result<(), LedgerError> {
    match status {
        EntryStatus::Draft => Ok(()),
        other => Err(LedgerError::EntryImmutable { status: other }),
    }
}

/// Validates workflow preconditions for reversing an existing entry into
/// `target_period` on `reversal_date`:
///
/// - Entry must currently be `Posted` (not `Draft`, not already `Reversed`).
/// - Entry must not already have a reversal (`already_reversed == false`).
/// - A reversing entry cannot itself be reversed.
/// - `target_period` must be open and contain `reversal_date`.
pub fn validate_can_reverse(
    status: EntryStatus,
    entry_type: EntryType,
    already_reversed: bool,
    target_period: PeriodWindow,
    reversal_date: NaiveDate,
) -> Result<(), LedgerError> {
    match status {
        EntryStatus::Draft => return Err(LedgerError::EntryNotPosted { status }),
        EntryStatus::Reversed => return Err(LedgerError::EntryAlreadyReversed),
        EntryStatus::Posted => {}
    }
    if already_reversed {
        return Err(LedgerError::EntryAlreadyReversed);
    }
    if entry_type == EntryType::Reversing {
        return Err(LedgerError::CannotReverseReversal);
    }
    target_period.validate()?;
    if !target_period.accepts_postings() {
        return Err(LedgerError::PeriodNotOpen {
            status: target_period.status,
        });
    }
    if !target_period.contains(reversal_date) {
        return Err(LedgerError::DateOutsidePeriod {
            entry_date: reversal_date,
            start_date: target_period.start_date,
            end_date: target_period.end_date,
        });
    }
    Ok(())
}

/// Builds the reversal of a journal entry on the same date: every line keeps
/// its account, amount, memo, and position, with its side swapped
/// (`Debit` <-> `Credit`), and `reversal_of` linked to `original_id`.
///
/// Validates `entry` first; fails if `entry` itself is not a valid balanced
/// entry.
pub fn reverse_entry(original_id: Uuid, entry: &JournalEntry) -> Result<JournalEntry, LedgerError> {
    reverse_entry_on(original_id, entry, entry.date)
}

/// Builds the reversal of a journal entry posted on `reversal_date` (e.g. a
/// void-reversal posted in the current open period when the original entry sits
/// in a closed period).
pub fn reverse_entry_on(
    original_id: Uuid,
    entry: &JournalEntry,
    reversal_date: NaiveDate,
) -> Result<JournalEntry, LedgerError> {
    validate_entry(entry)?;

    let memo = match entry.memo.as_deref().map(str::trim) {
        Some(m) if !m.is_empty() => Some(format!("Reversal of: {m}")),
        _ => Some("Reversal".to_owned()),
    };

    Ok(JournalEntry {
        date: reversal_date,
        memo,
        lines: entry.lines.iter().map(JournalLine::reversed).collect(),
        reversal_of: Some(original_id),
    })
}

/// Builds the void reversal of a journal entry posted on `void_date` into a
/// chosen open period (used when voiding an entry whose original period is
/// closed).
///
/// Delegates validation and line flipping to [`reverse_entry_on`] and formats
/// the memo as `"Void reversal of: <memo>"` (or `"Void reversal"` when the
/// original entry has no memo).
pub fn void_reverse_entry(
    original_id: Uuid,
    entry: &JournalEntry,
    void_date: NaiveDate,
) -> Result<JournalEntry, LedgerError> {
    let mut rev = reverse_entry_on(original_id, entry, void_date)?;
    rev.memo = match entry.memo.as_deref().map(str::trim) {
        Some(m) if !m.is_empty() => Some(format!("Void reversal of: {m}")),
        _ => Some("Void reversal".to_owned()),
    };
    Ok(rev)
}

/// A posted journal line projected for trial balance and report calculations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PostedLine {
    pub account_id: Uuid,
    pub side: Side,
    pub amount: Cents,
    pub date: NaiveDate,
}

/// Per-account debit and credit totals in a [`TrialBalance`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountTotals {
    pub account_id: Uuid,
    pub debit: Cents,
    pub credit: Cents,
}

impl AccountTotals {
    /// Signed net amount (`debit - credit`): positive for net debit, negative
    /// for net credit, zero when debits and credits cancel.
    pub fn net_debit(&self) -> Cents {
        self.debit - self.credit
    }

    /// Signed net amount (`credit - debit`).
    pub fn net_credit(&self) -> Cents {
        self.credit - self.debit
    }

    /// Signed balance in the account's normal direction (`debit - credit` for
    /// debit-normal accounts, `credit - debit` for credit-normal accounts).
    pub fn balance(&self, normal_balance: Side) -> Cents {
        match normal_balance {
            Side::Debit => self.net_debit(),
            Side::Credit => self.net_credit(),
        }
    }
}

/// Trial balance as of an inclusive cutoff date (`entry_date <= as_of`).
///
/// [`trial_balance`] guarantees `total_debits == total_credits` before
/// returning `Ok`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrialBalance {
    pub as_of: NaiveDate,
    /// Per-account totals sorted by `account_id`, containing every account with
    /// at least one line on or before `as_of`.
    pub accounts: Vec<AccountTotals>,
    pub total_debits: Cents,
    pub total_credits: Cents,
}

impl TrialBalance {
    /// Looks up one account's totals, if it had activity on or before `as_of`.
    pub fn account(&self, account_id: Uuid) -> Option<&AccountTotals> {
        self.accounts
            .binary_search_by_key(&account_id, |a| a.account_id)
            .ok()
            .map(|idx| &self.accounts[idx])
    }

    pub fn is_balanced(&self) -> bool {
        self.total_debits == self.total_credits
    }
}

/// Computes the trial balance as of `as_of` (inclusive: `line.date <= as_of`)
/// from posted lines.
///
/// Returns per-account debit and credit totals sorted deterministically by
/// `account_id`, and verifies that `total_debits == total_credits` (returning
/// [`LedgerError::Unbalanced`] with the exact difference if the posted lines do
/// not balance).
pub fn trial_balance(lines: &[PostedLine], as_of: NaiveDate) -> Result<TrialBalance, LedgerError> {
    let mut by_account: BTreeMap<Uuid, (Cents, Cents)> = BTreeMap::new();
    let mut total_debits = Cents::ZERO;
    let mut total_credits = Cents::ZERO;

    for (line_idx, line) in lines.iter().enumerate() {
        if line.date > as_of {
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

        let entry = by_account.entry(line.account_id).or_insert((Cents::ZERO, Cents::ZERO));
        match line.side {
            Side::Debit => {
                entry.0 = entry.0.checked_add(line.amount).ok_or(LedgerError::AmountOverflow)?;
                total_debits = total_debits
                    .checked_add(line.amount)
                    .ok_or(LedgerError::AmountOverflow)?;
            }
            Side::Credit => {
                entry.1 = entry.1.checked_add(line.amount).ok_or(LedgerError::AmountOverflow)?;
                total_credits = total_credits
                    .checked_add(line.amount)
                    .ok_or(LedgerError::AmountOverflow)?;
            }
        }
    }

    if total_debits != total_credits {
        return Err(LedgerError::Unbalanced {
            debits: total_debits,
            credits: total_credits,
            difference: total_debits - total_credits,
        });
    }

    let accounts = by_account
        .into_iter()
        .map(|(account_id, (debit, credit))| AccountTotals {
            account_id,
            debit,
            credit,
        })
        .collect();

    debug_assert_eq!(total_debits, total_credits);

    Ok(TrialBalance {
        as_of,
        accounts,
        total_debits,
        total_credits,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn d(year: i32, month: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(year, month, day).unwrap()
    }

    fn acc(n: u128) -> Uuid {
        Uuid::from_u128(n)
    }

    fn jan_2026(status: PeriodStatus) -> PeriodWindow {
        PeriodWindow {
            start_date: d(2026, 1, 1),
            end_date: d(2026, 1, 31),
            status,
        }
    }

    fn simple_entry() -> JournalEntry {
        JournalEntry::new(
            d(2026, 1, 15),
            Some("Client payment".into()),
            vec![
                JournalLine::debit(acc(1000), Cents(50_000), Some("Cash in".into())),
                JournalLine::credit(acc(4000), Cents(50_000), Some("Service revenue".into())),
            ],
        )
    }

    // ── Line construction & validation ────────────────────────────────────────

    #[test]
    fn line_from_amounts_enforces_exactly_one_positive_side() {
        let dr = JournalLine::from_amounts(acc(1), Cents(100), Cents::ZERO, None).unwrap();
        assert_eq!(dr.side, Side::Debit);
        assert_eq!(dr.debit_amount(), Cents(100));
        assert_eq!(dr.credit_amount(), Cents::ZERO);

        let cr = JournalLine::from_amounts(acc(1), Cents::ZERO, Cents(250), None).unwrap();
        assert_eq!(cr.side, Side::Credit);
        assert_eq!(cr.debit_amount(), Cents::ZERO);
        assert_eq!(cr.credit_amount(), Cents(250));

        assert_eq!(
            JournalLine::from_amounts(acc(1), Cents(100), Cents(100), None),
            Err(LedgerError::BothDebitAndCredit { line: 0 })
        );
        assert_eq!(
            JournalLine::from_amounts(acc(1), Cents::ZERO, Cents::ZERO, None),
            Err(LedgerError::ZeroAmount { line: 0 })
        );
        assert_eq!(
            JournalLine::from_amounts(acc(1), Cents(-1), Cents::ZERO, None),
            Err(LedgerError::NegativeAmount {
                line: 0,
                amount: Cents(-1)
            })
        );
        assert_eq!(
            JournalLine::from_amounts(acc(1), Cents::ZERO, Cents(-5), None),
            Err(LedgerError::NegativeAmount {
                line: 0,
                amount: Cents(-5)
            })
        );
    }

    // ── Entry validation ──────────────────────────────────────────────────────

    #[test]
    fn validates_balanced_entry() {
        let totals = simple_entry().validate().unwrap();
        assert_eq!(
            totals,
            EntryTotals {
                debits: Cents(50_000),
                credits: Cents(50_000)
            }
        );
        assert_eq!(totals.total(), Cents(50_000));
    }

    #[test]
    fn validates_multi_line_split_and_repeated_accounts() {
        let entry = JournalEntry::new(
            d(2026, 1, 20),
            Some("Split expense".into()),
            vec![
                JournalLine::debit(acc(5010), Cents(30_000), Some("Part A".into())),
                JournalLine::debit(acc(5010), Cents(20_000), Some("Part B".into())),
                JournalLine::credit(acc(1010), Cents(40_000), None),
                JournalLine::credit(acc(2010), Cents(10_000), None),
            ],
        );
        assert_eq!(entry.validate().unwrap().total(), Cents(50_000));
    }

    #[test]
    fn rejects_no_lines_and_single_line() {
        let empty = JournalEntry::new(d(2026, 1, 15), None, vec![]);
        let err = empty.validate().unwrap_err();
        assert_eq!(err, LedgerError::NoLines);
        assert_eq!(err.code(), "no_lines");

        let single = JournalEntry::new(d(2026, 1, 15), None, vec![JournalLine::debit(acc(1), Cents(100), None)]);
        let err = single.validate().unwrap_err();
        assert_eq!(err, LedgerError::SingleLine);
        assert_eq!(err.code(), "single_line");
    }

    #[test]
    fn rejects_zero_and_negative_amounts_with_line_index() {
        let zero = JournalEntry::new(
            d(2026, 1, 15),
            None,
            vec![
                JournalLine::debit(acc(1), Cents(100), None),
                JournalLine::credit(acc(2), Cents::ZERO, None),
            ],
        );
        let err = zero.validate().unwrap_err();
        assert_eq!(err, LedgerError::ZeroAmount { line: 1 });
        assert_eq!(err.code(), "zero_amount");
        assert!(err.to_string().contains("line 2"));

        let neg = JournalEntry::new(
            d(2026, 1, 15),
            None,
            vec![
                JournalLine::debit(acc(1), Cents(-50), None),
                JournalLine::credit(acc(2), Cents(-50), None),
            ],
        );
        let err = neg.validate().unwrap_err();
        assert_eq!(
            err,
            LedgerError::NegativeAmount {
                line: 0,
                amount: Cents(-50),
            }
        );
        assert_eq!(err.code(), "negative_amount");
    }

    #[test]
    fn rejects_unbalanced_entry_with_exact_signed_difference() {
        let debit_heavy = JournalEntry::new(
            d(2026, 1, 15),
            None,
            vec![
                JournalLine::debit(acc(1), Cents(10_000), None),
                JournalLine::credit(acc(2), Cents(9_000), None),
            ],
        );
        assert_eq!(
            debit_heavy.validate(),
            Err(LedgerError::Unbalanced {
                debits: Cents(10_000),
                credits: Cents(9_000),
                difference: Cents(1_000),
            })
        );

        let credit_heavy = JournalEntry::new(
            d(2026, 1, 15),
            None,
            vec![
                JournalLine::debit(acc(1), Cents(4_500), None),
                JournalLine::credit(acc(2), Cents(7_000), None),
            ],
        );
        assert_eq!(
            credit_heavy.validate(),
            Err(LedgerError::Unbalanced {
                debits: Cents(4_500),
                credits: Cents(7_000),
                difference: Cents(-2_500),
            })
        );

        // Two debits with no credits is also unbalanced.
        let same_side = JournalEntry::new(
            d(2026, 1, 15),
            None,
            vec![
                JournalLine::debit(acc(1), Cents(100), None),
                JournalLine::debit(acc(2), Cents(100), None),
            ],
        );
        assert_eq!(
            same_side.validate(),
            Err(LedgerError::Unbalanced {
                debits: Cents(200),
                credits: Cents::ZERO,
                difference: Cents(200),
            })
        );
    }

    #[test]
    fn rejects_overflowing_totals_instead_of_panicking() {
        let huge = Cents(i64::MAX / 2 + 1);
        let entry = JournalEntry::new(
            d(2026, 1, 15),
            None,
            vec![
                JournalLine::debit(acc(1), huge, None),
                JournalLine::debit(acc(2), huge, None),
                JournalLine::credit(acc(3), huge, None),
                JournalLine::credit(acc(4), huge, None),
            ],
        );
        assert_eq!(entry.validate(), Err(LedgerError::AmountOverflow));
    }

    // ── Posting & immutability rules ──────────────────────────────────────────

    #[test]
    fn posting_checks_status_period_and_ledger_start_date() {
        let entry = simple_entry();
        let ok_ctx = PostingContext {
            status: EntryStatus::Draft,
            kind: EntryKind::Normal,
            period: jan_2026(PeriodStatus::Open),
            ledger_start_date: Some(d(2026, 1, 1)),
            require_ledger_start_date: true,
        };
        assert_eq!(validate_for_posting(&entry, ok_ctx).unwrap().total(), Cents(50_000));

        // Period closed or locked is refused.
        assert_eq!(
            validate_for_posting(
                &entry,
                PostingContext {
                    period: jan_2026(PeriodStatus::Closed),
                    ..ok_ctx
                }
            ),
            Err(LedgerError::PeriodNotOpen {
                status: PeriodStatus::Closed
            })
        );
        assert_eq!(
            validate_for_posting(
                &entry,
                PostingContext {
                    period: jan_2026(PeriodStatus::Locked),
                    ..ok_ctx
                }
            ),
            Err(LedgerError::PeriodNotOpen {
                status: PeriodStatus::Locked
            })
        );

        // Non-draft status is refused.
        assert_eq!(
            validate_for_posting(
                &entry,
                PostingContext {
                    status: EntryStatus::Posted,
                    ..ok_ctx
                }
            ),
            Err(LedgerError::EntryNotDraft {
                status: EntryStatus::Posted
            })
        );

        // Entry date outside period is refused; boundary dates are allowed.
        let mut on_start = entry.clone();
        on_start.date = d(2026, 1, 1);
        assert!(validate_for_posting(&on_start, ok_ctx).is_ok());

        let mut on_end = entry.clone();
        on_end.date = d(2026, 1, 31);
        assert!(validate_for_posting(&on_end, ok_ctx).is_ok());

        let mut outside = entry.clone();
        outside.date = d(2026, 2, 1);
        assert_eq!(
            validate_for_posting(&outside, ok_ctx),
            Err(LedgerError::DateOutsidePeriod {
                entry_date: d(2026, 2, 1),
                start_date: d(2026, 1, 1),
                end_date: d(2026, 1, 31),
            })
        );

        // Invalid period range (end < start).
        assert_eq!(
            validate_for_posting(
                &entry,
                PostingContext {
                    period: PeriodWindow {
                        start_date: d(2026, 1, 31),
                        end_date: d(2026, 1, 1),
                        status: PeriodStatus::Open,
                    },
                    ..ok_ctx
                }
            ),
            Err(LedgerError::InvalidPeriodRange {
                start_date: d(2026, 1, 31),
                end_date: d(2026, 1, 1),
            })
        );

        // Missing ledger start date when required vs not required.
        assert_eq!(
            validate_for_posting(
                &entry,
                PostingContext {
                    ledger_start_date: None,
                    require_ledger_start_date: true,
                    ..ok_ctx
                }
            ),
            Err(LedgerError::LedgerStartDateMissing)
        );
        assert!(
            validate_for_posting(
                &entry,
                PostingContext {
                    ledger_start_date: None,
                    require_ledger_start_date: false,
                    ..ok_ctx
                }
            )
            .is_ok()
        );

        // Date before ledger start date.
        assert_eq!(
            validate_for_posting(
                &entry,
                PostingContext {
                    ledger_start_date: Some(d(2026, 1, 20)),
                    ..ok_ctx
                }
            ),
            Err(LedgerError::DateBeforeLedgerStart {
                entry_date: d(2026, 1, 15),
                ledger_start_date: d(2026, 1, 20),
            })
        );

        // Opening entry must match ledger start date when set.
        assert_eq!(
            validate_for_posting(
                &entry,
                PostingContext {
                    kind: EntryKind::Opening,
                    ledger_start_date: Some(d(2026, 1, 1)),
                    ..ok_ctx
                }
            ),
            Err(LedgerError::OpeningDateMismatch {
                entry_date: d(2026, 1, 15),
                ledger_start_date: d(2026, 1, 1),
            })
        );
        assert!(
            validate_for_posting(
                &on_start,
                PostingContext {
                    kind: EntryKind::Opening,
                    ledger_start_date: Some(d(2026, 1, 1)),
                    ..ok_ctx
                }
            )
            .is_ok()
        );
    }

    #[test]
    fn posted_and_reversed_entries_are_immutable() {
        assert_eq!(ensure_mutable(EntryStatus::Draft), Ok(()));
        assert_eq!(
            ensure_mutable(EntryStatus::Posted),
            Err(LedgerError::EntryImmutable {
                status: EntryStatus::Posted
            })
        );
        assert_eq!(
            ensure_mutable(EntryStatus::Reversed),
            Err(LedgerError::EntryImmutable {
                status: EntryStatus::Reversed
            })
        );
    }

    // ── Reversal ──────────────────────────────────────────────────────────────

    #[test]
    fn reverse_entry_swaps_sides_and_links_original() {
        let orig_id = acc(9999);
        let orig = simple_entry();
        let rev = reverse_entry(orig_id, &orig).unwrap();

        assert_eq!(rev.date, orig.date);
        assert_eq!(rev.memo.as_deref(), Some("Reversal of: Client payment"));
        assert_eq!(rev.reversal_of, Some(orig_id));
        assert_eq!(rev.lines.len(), 2);
        assert_eq!(rev.lines[0].account_id, acc(1000));
        assert_eq!(rev.lines[0].side, Side::Credit);
        assert_eq!(rev.lines[0].amount, Cents(50_000));
        assert_eq!(rev.lines[0].memo.as_deref(), Some("Cash in"));
        assert_eq!(rev.lines[1].account_id, acc(4000));
        assert_eq!(rev.lines[1].side, Side::Debit);
        assert_eq!(rev.lines[1].amount, Cents(50_000));
        assert_eq!(rev.lines[1].memo.as_deref(), Some("Service revenue"));
        assert!(rev.validate().is_ok());
    }

    #[test]
    fn reverse_entry_on_uses_explicit_reversal_date_and_handles_empty_memo() {
        let mut orig = simple_entry();
        orig.memo = None;
        let orig_id = acc(42);
        let rev = reverse_entry_on(orig_id, &orig, d(2026, 2, 10)).unwrap();

        assert_eq!(rev.date, d(2026, 2, 10));
        assert_eq!(rev.memo.as_deref(), Some("Reversal"));
        assert_eq!(rev.reversal_of, Some(orig_id));
    }

    #[test]
    fn void_reverse_entry_uses_void_date_and_prefix() {
        let orig_id = acc(77);
        let orig = simple_entry();
        let rev = void_reverse_entry(orig_id, &orig, d(2026, 3, 2)).unwrap();

        assert_eq!(rev.date, d(2026, 3, 2));
        assert_eq!(rev.memo.as_deref(), Some("Void reversal of: Client payment"));
        assert_eq!(rev.reversal_of, Some(orig_id));
        assert_eq!(rev.lines.len(), 2);
        assert_eq!(rev.lines[0].side, Side::Credit);
        assert_eq!(rev.lines[1].side, Side::Debit);

        let mut blank = orig.clone();
        blank.memo = Some("   ".into());
        let blank_rev = void_reverse_entry(orig_id, &blank, d(2026, 3, 2)).unwrap();
        assert_eq!(blank_rev.memo.as_deref(), Some("Void reversal"));

        // Closed-period reporting invariance: as of Jan 31 (before void_date),
        // the original entry still appears unchanged; as of Mar 2, it nets to zero.
        let orig_lines = orig.to_posted_lines().unwrap();
        let mut all_lines = orig_lines.clone();
        all_lines.extend(rev.to_posted_lines().unwrap());

        let before_void = trial_balance(&orig_lines, d(2026, 1, 31)).unwrap();
        let after_void_as_of_jan = trial_balance(&all_lines, d(2026, 1, 31)).unwrap();
        assert_eq!(after_void_as_of_jan, before_void);

        let as_of_void = trial_balance(&all_lines, d(2026, 3, 2)).unwrap();
        assert!(as_of_void.is_balanced());
        for acct in &as_of_void.accounts {
            assert_eq!(acct.net_debit(), Cents::ZERO);
        }
    }

    #[test]
    fn validate_can_reverse_enforces_rails_rules() {
        let open = jan_2026(PeriodStatus::Open);
        let closed = jan_2026(PeriodStatus::Closed);
        let dt = d(2026, 1, 15);

        assert!(validate_can_reverse(EntryStatus::Posted, EntryType::Standard, false, open, dt).is_ok());
        assert_eq!(
            validate_can_reverse(EntryStatus::Draft, EntryType::Standard, false, open, dt),
            Err(LedgerError::EntryNotPosted {
                status: EntryStatus::Draft
            })
        );
        assert_eq!(
            validate_can_reverse(EntryStatus::Reversed, EntryType::Standard, false, open, dt),
            Err(LedgerError::EntryAlreadyReversed)
        );
        assert_eq!(
            validate_can_reverse(EntryStatus::Posted, EntryType::Standard, true, open, dt),
            Err(LedgerError::EntryAlreadyReversed)
        );
        assert_eq!(
            validate_can_reverse(EntryStatus::Posted, EntryType::Reversing, false, open, dt),
            Err(LedgerError::CannotReverseReversal)
        );
        assert_eq!(
            validate_can_reverse(EntryStatus::Posted, EntryType::Standard, false, closed, dt),
            Err(LedgerError::PeriodNotOpen {
                status: PeriodStatus::Closed
            })
        );
        assert_eq!(
            validate_can_reverse(EntryStatus::Posted, EntryType::Standard, false, open, d(2026, 2, 1)),
            Err(LedgerError::DateOutsidePeriod {
                entry_date: d(2026, 2, 1),
                start_date: d(2026, 1, 1),
                end_date: d(2026, 1, 31),
            })
        );
    }

    // ── Trial balance ─────────────────────────────────────────────────────────

    #[test]
    fn trial_balance_respects_inclusive_as_of_date_boundary() {
        let cash = acc(1010);
        let equity = acc(3010);

        let lines = vec![
            PostedLine {
                account_id: cash,
                side: Side::Debit,
                amount: Cents(10_000),
                date: d(2026, 1, 31),
            },
            PostedLine {
                account_id: equity,
                side: Side::Credit,
                amount: Cents(10_000),
                date: d(2026, 1, 31),
            },
            PostedLine {
                account_id: cash,
                side: Side::Debit,
                amount: Cents(99_900),
                date: d(2026, 2, 1),
            },
            PostedLine {
                account_id: equity,
                side: Side::Credit,
                amount: Cents(99_900),
                date: d(2026, 2, 1),
            },
        ];

        // Before any entry: empty and balanced.
        let before = trial_balance(&lines, d(2026, 1, 30)).unwrap();
        assert!(before.accounts.is_empty());
        assert_eq!(before.total_debits, Cents::ZERO);
        assert_eq!(before.total_credits, Cents::ZERO);
        assert!(before.is_balanced());

        // On boundary: includes Jan 31, excludes Feb 1.
        let on_cutoff = trial_balance(&lines, d(2026, 1, 31)).unwrap();
        assert_eq!(on_cutoff.total_debits, Cents(10_000));
        assert_eq!(on_cutoff.total_credits, Cents(10_000));
        assert_eq!(on_cutoff.account(cash).unwrap().balance(Side::Debit), Cents(10_000));
        assert_eq!(on_cutoff.account(equity).unwrap().balance(Side::Credit), Cents(10_000));

        // After Feb 1: includes both.
        let after = trial_balance(&lines, d(2026, 2, 1)).unwrap();
        assert_eq!(after.total_debits, Cents(109_900));
        assert_eq!(after.total_credits, Cents(109_900));
    }

    #[test]
    fn trial_balance_rejects_unbalanced_or_invalid_posted_lines() {
        let unbalanced = vec![
            PostedLine {
                account_id: acc(1),
                side: Side::Debit,
                amount: Cents(500),
                date: d(2026, 1, 10),
            },
            PostedLine {
                account_id: acc(2),
                side: Side::Credit,
                amount: Cents(450),
                date: d(2026, 1, 10),
            },
        ];
        assert_eq!(
            trial_balance(&unbalanced, d(2026, 1, 31)),
            Err(LedgerError::Unbalanced {
                debits: Cents(500),
                credits: Cents(450),
                difference: Cents(50),
            })
        );

        let negative = vec![PostedLine {
            account_id: acc(1),
            side: Side::Debit,
            amount: Cents(-10),
            date: d(2026, 1, 10),
        }];
        assert_eq!(
            trial_balance(&negative, d(2026, 1, 31)),
            Err(LedgerError::NegativeAmount {
                line: 0,
                amount: Cents(-10),
            })
        );

        let huge = Cents(i64::MAX / 2 + 1);
        let overflow = vec![
            PostedLine {
                account_id: acc(1),
                side: Side::Debit,
                amount: huge,
                date: d(2026, 1, 10),
            },
            PostedLine {
                account_id: acc(1),
                side: Side::Debit,
                amount: huge,
                date: d(2026, 1, 10),
            },
        ];
        assert_eq!(
            trial_balance(&overflow, d(2026, 1, 31)),
            Err(LedgerError::AmountOverflow)
        );
    }

    #[test]
    fn json_round_trip() {
        let entry = simple_entry();
        let json = serde_json::to_string(&entry).unwrap();
        let parsed: JournalEntry = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, entry);
    }

    #[test]
    fn enum_parse_and_helpers() {
        for s in [Side::Debit, Side::Credit] {
            assert_eq!(Side::parse(s.as_str()), Some(s));
        }
        assert_eq!(Side::parse("other"), None);

        for st in [EntryStatus::Draft, EntryStatus::Posted, EntryStatus::Reversed] {
            assert_eq!(EntryStatus::parse(st.as_str()), Some(st));
        }
        assert_eq!(EntryStatus::parse("void"), None);

        for et in [
            EntryType::Standard,
            EntryType::Adjusting,
            EntryType::Closing,
            EntryType::Reversing,
        ] {
            assert_eq!(EntryType::parse(et.as_str()), Some(et));
        }
        assert_eq!(EntryType::parse("unknown"), None);

        for src in [
            EntrySource::Manual,
            EntrySource::Import,
            EntrySource::Rule,
            EntrySource::OwnerAllocation,
        ] {
            assert_eq!(EntrySource::parse(src.as_str()), Some(src));
        }
        assert_eq!(EntrySource::parse("api"), None);

        for kind in [EntryKind::Normal, EntryKind::Opening] {
            assert_eq!(EntryKind::parse(kind.as_str()), Some(kind));
        }
        assert_eq!(EntryKind::parse("closing"), None);

        assert_eq!(EntryType::from(ManualEntryType::Standard), EntryType::Standard);
        assert_eq!(EntryType::from(ManualEntryType::Adjusting), EntryType::Adjusting);

        assert_eq!(duplicate_entry_type(EntryType::Standard), EntryType::Standard);
        assert_eq!(duplicate_entry_type(EntryType::Adjusting), EntryType::Adjusting);
        assert_eq!(duplicate_entry_type(EntryType::Reversing), EntryType::Standard);
        assert_eq!(duplicate_entry_type(EntryType::Closing), EntryType::Standard);

        let id = acc(12345);
        assert_eq!(format_edit_version(id, 0), format!("je-{id}-0"));
        assert_eq!(format_edit_version(id, 42), format!("je-{id}-42"));
    }

    #[test]
    fn validate_draft_checks_period_date_and_balance() {
        let entry = simple_entry();
        let open = jan_2026(PeriodStatus::Open);
        let closed = jan_2026(PeriodStatus::Closed);

        assert_eq!(validate_draft(&entry, open).unwrap().total(), Cents(50_000));
        assert_eq!(
            validate_draft(&entry, closed),
            Err(LedgerError::PeriodNotOpen {
                status: PeriodStatus::Closed
            })
        );

        let mut outside = entry.clone();
        outside.date = d(2026, 2, 1);
        assert_eq!(
            validate_draft(&outside, open),
            Err(LedgerError::DateOutsidePeriod {
                entry_date: d(2026, 2, 1),
                start_date: d(2026, 1, 1),
                end_date: d(2026, 1, 31),
            })
        );
    }

    #[test]
    fn ledger_start_date_matrix_some_none_and_required_true_false() {
        let entry = simple_entry(); // 2026-01-15
        let open = jan_2026(PeriodStatus::Open);

        // (None, false) -> allowed
        assert!(
            validate_for_posting(
                &entry,
                PostingContext {
                    status: EntryStatus::Draft,
                    kind: EntryKind::Normal,
                    period: open,
                    ledger_start_date: None,
                    require_ledger_start_date: false,
                }
            )
            .is_ok()
        );

        // (None, true) -> refused LedgerStartDateMissing
        assert_eq!(
            validate_for_posting(
                &entry,
                PostingContext {
                    status: EntryStatus::Draft,
                    kind: EntryKind::Normal,
                    period: open,
                    ledger_start_date: None,
                    require_ledger_start_date: true,
                }
            ),
            Err(LedgerError::LedgerStartDateMissing)
        );

        // (Some(start), false) -> still enforces entry.date >= start!
        assert_eq!(
            validate_for_posting(
                &entry,
                PostingContext {
                    status: EntryStatus::Draft,
                    kind: EntryKind::Normal,
                    period: open,
                    ledger_start_date: Some(d(2026, 1, 16)),
                    require_ledger_start_date: false,
                }
            ),
            Err(LedgerError::DateBeforeLedgerStart {
                entry_date: d(2026, 1, 15),
                ledger_start_date: d(2026, 1, 16),
            })
        );
        assert!(
            validate_for_posting(
                &entry,
                PostingContext {
                    status: EntryStatus::Draft,
                    kind: EntryKind::Normal,
                    period: open,
                    ledger_start_date: Some(d(2026, 1, 15)),
                    require_ledger_start_date: false,
                }
            )
            .is_ok()
        );

        // (Some(start), true) -> allows on/after start, refuses before start.
        assert!(
            validate_for_posting(
                &entry,
                PostingContext {
                    status: EntryStatus::Draft,
                    kind: EntryKind::Normal,
                    period: open,
                    ledger_start_date: Some(d(2026, 1, 15)),
                    require_ledger_start_date: true,
                }
            )
            .is_ok()
        );
        assert_eq!(
            validate_for_posting(
                &entry,
                PostingContext {
                    status: EntryStatus::Draft,
                    kind: EntryKind::Normal,
                    period: open,
                    ledger_start_date: Some(d(2026, 1, 16)),
                    require_ledger_start_date: true,
                }
            ),
            Err(LedgerError::DateBeforeLedgerStart {
                entry_date: d(2026, 1, 15),
                ledger_start_date: d(2026, 1, 16),
            })
        );

        // Opening entry ignores require_ledger_start_date when None, and must match when Some.
        assert!(
            validate_for_posting(
                &entry,
                PostingContext {
                    status: EntryStatus::Draft,
                    kind: EntryKind::Opening,
                    period: open,
                    ledger_start_date: None,
                    require_ledger_start_date: true,
                }
            )
            .is_ok()
        );
        assert!(
            validate_for_posting(
                &entry,
                PostingContext {
                    status: EntryStatus::Draft,
                    kind: EntryKind::Opening,
                    period: open,
                    ledger_start_date: Some(d(2026, 1, 15)),
                    require_ledger_start_date: true,
                }
            )
            .is_ok()
        );
    }

    // ── Property tests ────────────────────────────────────────────────────────

    fn arb_date() -> impl Strategy<Value = NaiveDate> {
        (0u32..730).prop_map(|days| d(2025, 1, 1) + chrono::Days::new(u64::from(days)))
    }

    fn arb_account_id() -> impl Strategy<Value = Uuid> {
        // Small pool so accounts collide both within an entry and across entries.
        (1u128..=8).prop_map(Uuid::from_u128)
    }

    fn arb_side() -> impl Strategy<Value = Side> {
        prop_oneof![Just(Side::Debit), Just(Side::Credit)]
    }

    fn arb_memo() -> impl Strategy<Value = Option<String>> {
        prop_oneof![
            Just(None),
            Just(Some("memo".to_owned())),
            Just(Some("split line".to_owned())),
        ]
    }

    /// Arbitrary (possibly invalid) journal entry for testing that `validate_entry`
    /// never accepts an unbalanced or malformed entry. Uses small amounts alongside
    /// balanced entries so both valid and near-valid cases are heavily exercised.
    fn arb_any_entry() -> impl Strategy<Value = JournalEntry> {
        let line =
            (arb_account_id(), arb_side(), -10i64..=10i64, arb_memo()).prop_map(|(account_id, side, amount, memo)| {
                JournalLine {
                    account_id,
                    side,
                    amount: Cents(amount),
                    memo,
                }
            });
        let random_entry = (arb_date(), arb_memo(), prop::collection::vec(line, 0..=6))
            .prop_map(|(date, memo, lines)| JournalEntry::new(date, memo, lines));
        prop_oneof![
            3 => random_entry,
            1 => arb_balanced_entry(),
        ]
    }

    /// Generates genuine multi-line balanced journal entries (1-to-1, 1-to-N,
    /// N-to-1, and N-to-M) with positive `Cents` amounts and arbitrary line order.
    fn arb_balanced_entry() -> impl Strategy<Value = JournalEntry> {
        // Generate 1..=5 positive debit amounts, then partition their sum into
        // 1..=5 positive credit amounts using sorted unique split points.
        let debit_amounts = prop::collection::vec(1i64..=5_000_000i64, 1..=5);
        debit_amounts.prop_flat_map(|debits| {
            let total: i64 = debits.iter().sum();
            let cuts_strat = if total <= 1 {
                Just(Vec::new()).boxed()
            } else {
                prop::collection::vec(1i64..total, 0..=4).boxed()
            };
            (
                arb_date(),
                arb_memo(),
                Just(debits),
                cuts_strat,
                prop::collection::vec((arb_account_id(), arb_memo(), any::<u32>()), 10),
            )
                .prop_map(move |(date, memo, debits, mut cuts, meta)| {
                    cuts.sort_unstable();
                    cuts.dedup();
                    let mut credits = Vec::with_capacity(cuts.len() + 1);
                    let mut prev = 0i64;
                    for cut in cuts {
                        credits.push(cut - prev);
                        prev = cut;
                    }
                    credits.push(total - prev);

                    let mut keyed_lines = Vec::with_capacity(debits.len() + credits.len());
                    for (i, amt) in debits.into_iter().enumerate() {
                        let (account_id, line_memo, order_key) = meta[i].clone();
                        keyed_lines.push((order_key, JournalLine::debit(account_id, Cents(amt), line_memo)));
                    }
                    for (j, amt) in credits.into_iter().enumerate() {
                        let (account_id, line_memo, order_key) = meta[5 + j].clone();
                        keyed_lines.push((order_key, JournalLine::credit(account_id, Cents(amt), line_memo)));
                    }
                    keyed_lines.sort_by_key(|(k, _)| *k);
                    let lines = keyed_lines.into_iter().map(|(_, l)| l).collect();
                    JournalEntry::new(date, memo, lines)
                })
        })
    }

    proptest! {
        #[test]
        fn any_validated_entry_balances(entry in arb_any_entry()) {
            if let Ok(totals) = validate_entry(&entry) {
                prop_assert!(entry.lines.len() >= 2);
                prop_assert!(entry.lines.iter().all(|l| l.amount.is_positive()));
                let debits: Cents = entry.lines.iter().map(JournalLine::debit_amount).sum();
                let credits: Cents = entry.lines.iter().map(JournalLine::credit_amount).sum();
                prop_assert_eq!(debits, credits);
                prop_assert_eq!(debits, totals.debits);
                prop_assert_eq!(credits, totals.credits);
                prop_assert!(debits.is_positive());
            }
        }

        #[test]
        fn generated_balanced_entries_always_validate(entry in arb_balanced_entry()) {
            let totals = validate_entry(&entry).unwrap();
            prop_assert_eq!(totals.debits, totals.credits);
            prop_assert!(totals.debits.is_positive());
        }

        #[test]
        fn perturbing_one_line_is_rejected_with_exact_difference(
            mut entry in arb_balanced_entry(),
            idx_seed in any::<usize>(),
            delta in 1i64..=100_000i64,
        ) {
            let idx = idx_seed % entry.lines.len();
            let side = entry.lines[idx].side;
            entry.lines[idx].amount += Cents(delta);

            let err = validate_entry(&entry).unwrap_err();
            match err {
                LedgerError::Unbalanced { debits, credits, difference } => {
                    prop_assert_eq!(difference, debits - credits);
                    match side {
                        Side::Debit => prop_assert_eq!(difference, Cents(delta)),
                        Side::Credit => prop_assert_eq!(difference, Cents(-delta)),
                    }
                }
                other => prop_assert!(false, "expected Unbalanced, got {other:?}"),
            }
        }

        #[test]
        fn reversal_of_reversal_restores_original_sides(
            entry in arb_balanced_entry(),
            orig_id in any::<u128>().prop_map(Uuid::from_u128),
            rev_id in any::<u128>().prop_map(Uuid::from_u128),
        ) {
            let rev1 = reverse_entry(orig_id, &entry).unwrap();
            prop_assert_eq!(rev1.reversal_of, Some(orig_id));
            prop_assert!(validate_entry(&rev1).is_ok());
            for (orig_line, rev_line) in entry.lines.iter().zip(rev1.lines.iter()) {
                prop_assert_eq!(rev_line.account_id, orig_line.account_id);
                prop_assert_eq!(rev_line.side, orig_line.side.flip());
                prop_assert_eq!(rev_line.amount, orig_line.amount);
                prop_assert_eq!(&rev_line.memo, &orig_line.memo);
            }

            let rev2 = reverse_entry(rev_id, &rev1).unwrap();
            prop_assert_eq!(rev2.reversal_of, Some(rev_id));
            prop_assert_eq!(rev2.lines, entry.lines);
        }

        #[test]
        fn entry_plus_reversal_nets_every_account_to_zero(
            entry in arb_balanced_entry(),
            orig_id in any::<u128>().prop_map(Uuid::from_u128),
        ) {
            let rev = reverse_entry(orig_id, &entry).unwrap();
            let mut posted = entry.to_posted_lines().unwrap();
            posted.extend(rev.to_posted_lines().unwrap());

            let tb = trial_balance(&posted, entry.date).unwrap();
            prop_assert!(tb.is_balanced());
            for acct in &tb.accounts {
                prop_assert_eq!(acct.debit, acct.credit);
                prop_assert_eq!(acct.net_debit(), Cents::ZERO);
                prop_assert_eq!(acct.net_credit(), Cents::ZERO);
                prop_assert_eq!(acct.balance(Side::Debit), Cents::ZERO);
                prop_assert_eq!(acct.balance(Side::Credit), Cents::ZERO);
            }
        }

        #[test]
        fn void_reversal_in_later_period_preserves_prior_as_of_and_nets_to_zero_on_void_date(
            entry in arb_balanced_entry(),
            orig_id in any::<u128>().prop_map(Uuid::from_u128),
            days_later in 1i64..=90i64,
        ) {
            let void_date = entry.date + chrono::Duration::days(days_later);
            let rev = void_reverse_entry(orig_id, &entry, void_date).unwrap();
            prop_assert_eq!(rev.date, void_date);
            prop_assert_eq!(rev.reversal_of, Some(orig_id));

            let orig_posted = entry.to_posted_lines().unwrap();
            let mut combined = orig_posted.clone();
            combined.extend(rev.to_posted_lines().unwrap());

            // Any as-of date before void_date (including the closed period end) is unchanged.
            let before = trial_balance(&orig_posted, void_date - chrono::Duration::days(1)).unwrap();
            let after_before_void = trial_balance(&combined, void_date - chrono::Duration::days(1)).unwrap();
            prop_assert_eq!(after_before_void, before);

            // On/after void_date, every account nets to zero while staying balanced.
            let on_void = trial_balance(&combined, void_date).unwrap();
            prop_assert!(on_void.is_balanced());
            for acct in &on_void.accounts {
                prop_assert_eq!(acct.net_debit(), Cents::ZERO);
            }
        }

        #[test]
        fn trial_balance_always_balances_for_generated_balanced_entries(
            entries in prop::collection::vec(arb_balanced_entry(), 0..=25),
            as_of in arb_date(),
        ) {
            let mut posted = Vec::new();
            let mut expected_total = Cents::ZERO;

            for entry in &entries {
                let totals = validate_entry(entry).unwrap();
                if entry.date <= as_of {
                    expected_total += totals.total();
                }
                posted.extend(entry.to_posted_lines().unwrap());
            }

            let tb = trial_balance(&posted, as_of).unwrap();
            prop_assert!(tb.is_balanced());
            prop_assert_eq!(tb.total_debits, expected_total);
            prop_assert_eq!(tb.total_credits, expected_total);

            let sum_debits: Cents = tb.accounts.iter().map(|a| a.debit).sum();
            let sum_credits: Cents = tb.accounts.iter().map(|a| a.credit).sum();
            prop_assert_eq!(sum_debits, tb.total_debits);
            prop_assert_eq!(sum_credits, tb.total_credits);

            // Accounts are strictly sorted and unique.
            for pair in tb.accounts.windows(2) {
                prop_assert!(pair[0].account_id < pair[1].account_id);
            }

            // Order of input posted lines does not affect the trial balance.
            let mut reversed_posted = posted;
            reversed_posted.reverse();
            let tb_rev = trial_balance(&reversed_posted, as_of).unwrap();
            prop_assert_eq!(tb, tb_rev);
        }
    }
}
