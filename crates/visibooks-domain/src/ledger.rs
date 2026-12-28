//! Double-entry ledger invariants, entry validation, reversal construction, and
//! financial report calculations (trial balance, balance sheet, P&L totals).
//!
//! Pure rules with no I/O, no clock, and no database. Every entry posted to the
//! ledger must satisfy these invariants (enforced here and again in Postgres).

use std::collections::{BTreeMap, HashMap};
use std::fmt;

use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::Cents;
use crate::account::{AccountSubType, AccountType, NormalBalance};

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

    /// Projects this entry's lines into [`PostedLine`]s carrying `self.date`,
    /// `EntryStatus::Posted`, and `EntryType::Reversing` (when `reversal_of` is
    /// set) or `EntryType::Standard`. Validates the entry first so an invalid
    /// entry cannot be projected.
    pub fn to_posted_lines(&self) -> Result<Vec<PostedLine>, LedgerError> {
        let entry_type = if self.reversal_of.is_some() {
            EntryType::Reversing
        } else {
            EntryType::Standard
        };
        self.to_posted_lines_with(EntryStatus::Posted, entry_type)
    }

    /// Projects this entry's lines into [`PostedLine`]s with explicit `status`
    /// and `entry_type`. Validates the entry first.
    pub fn to_posted_lines_with(
        &self,
        status: EntryStatus,
        entry_type: EntryType,
    ) -> Result<Vec<PostedLine>, LedgerError> {
        self.validate()?;
        Ok(self
            .lines
            .iter()
            .map(|l| PostedLine {
                account_id: l.account_id,
                side: l.side,
                amount: l.amount,
                date: self.date,
                status,
                entry_type,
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

    #[error("journal line references unknown account {account_id}")]
    UnknownAccount { account_id: Uuid },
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
            LedgerError::UnknownAccount { .. } => "unknown_account",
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

/// A journal line projected for trial balance and report calculations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PostedLine {
    pub account_id: Uuid,
    pub side: Side,
    pub amount: Cents,
    pub date: NaiveDate,
    pub status: EntryStatus,
    pub entry_type: EntryType,
}

/// Account metadata needed to compute a [`TrialBalance`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrialBalanceAccount {
    pub id: Uuid,
    pub number: String,
    pub name: String,
    pub account_type: AccountType,
    pub normal_balance: NormalBalance,
    pub active: bool,
}

/// Per-account debit and credit totals.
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

/// One account's totals and normal-side balance in a [`TrialBalance`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrialBalanceRow {
    pub account_id: Uuid,
    pub account_number: String,
    pub account_name: String,
    pub account_type: AccountType,
    pub normal_balance: NormalBalance,
    pub active: bool,
    pub debit_total: Cents,
    pub credit_total: Cents,
    /// Balance signed in the account's normal direction (`debit_total - credit_total`
    /// for debit-normal accounts, `credit_total - debit_total` for credit-normal
    /// accounts).
    pub balance: Cents,
}

/// Trial balance as of an inclusive cutoff date (`entry_date <= as_of`).
///
/// Produced by the single domain function [`trial_balance`] used by the server,
/// export checks, cutover verification, native app, and WASM.
///
/// Totals tie (`in_balance == true`, `difference == Cents::ZERO`) for any set
/// of balanced entries. If the input lines do not balance, the report still
/// returns the per-account breakdown and reports `in_balance == false` with
/// `difference = total_debits - total_credits`. Callers that require a balanced
/// ledger can call [`TrialBalance::ensure_balanced`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrialBalance {
    pub as_of: NaiveDate,
    /// Per-account rows sorted by `(account_number, account_id)`, containing
    /// every account (active or inactive) with at least one eligible line on or
    /// before `as_of`.
    pub accounts: Vec<TrialBalanceRow>,
    pub total_debits: Cents,
    pub total_credits: Cents,
    /// Signed imbalance (`total_debits - total_credits`); zero when balanced.
    pub difference: Cents,
    pub in_balance: bool,
}

impl TrialBalance {
    /// Looks up one account's row, if it had activity on or before `as_of`.
    pub fn account(&self, account_id: Uuid) -> Option<&TrialBalanceRow> {
        self.accounts.iter().find(|a| a.account_id == account_id)
    }

    pub fn is_balanced(&self) -> bool {
        self.in_balance
    }

    /// Returns `Ok(())` when `total_debits == total_credits`, or
    /// [`LedgerError::Unbalanced`] with the exact signed difference otherwise.
    pub fn ensure_balanced(&self) -> Result<(), LedgerError> {
        if self.in_balance {
            Ok(())
        } else {
            Err(LedgerError::Unbalanced {
                debits: self.total_debits,
                credits: self.total_credits,
                difference: self.difference,
            })
        }
    }
}

/// Computes the accrual trial balance as of `as_of` (inclusive: `line.date <= as_of`).
///
/// Inclusion rules (single ledger-wide rule):
/// - Draft lines (`EntryStatus::Draft`) and lines dated after `as_of` are excluded.
/// - Posted and reversed originals (`EntryStatus::Posted | EntryStatus::Reversed`)
///   and all entry types (`Standard`, `Adjusting`, `Closing`, `Reversing`) are
///   counted on their own `date`: closing entries zero prior-year P&L into equity,
///   same-date reversals cancel to zero, and later-date void-reversals preserve
///   closed-period historical balances.
/// - Inactive accounts with eligible lines on or before `as_of` are included
///   (never silently dropped), so the trial balance stays faithful to the ledger.
/// - Accounts with no eligible lines on or before `as_of` are omitted.
///
/// Rows are sorted deterministically by `(account_number, account_id)`.
/// Returns `Err` only for malformed line data (non-positive amount, `i64`
/// overflow, or a line referencing an account missing from `accounts`).
pub fn trial_balance(
    lines: &[PostedLine],
    accounts: &[TrialBalanceAccount],
    as_of: NaiveDate,
) -> Result<TrialBalance, LedgerError> {
    let account_by_id: HashMap<Uuid, &TrialBalanceAccount> = accounts.iter().map(|a| (a.id, a)).collect();

    let mut by_account: BTreeMap<Uuid, (Cents, Cents)> = BTreeMap::new();
    let mut total_debits = Cents::ZERO;
    let mut total_credits = Cents::ZERO;

    for (line_idx, line) in lines.iter().enumerate() {
        if line.date > as_of || line.status == EntryStatus::Draft {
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
        if !account_by_id.contains_key(&line.account_id) {
            return Err(LedgerError::UnknownAccount {
                account_id: line.account_id,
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

    // Both total_debits and total_credits are in 0..=i64::MAX, so their
    // difference always fits in i64 without overflow.
    let difference = total_debits - total_credits;
    let in_balance = total_debits == total_credits;

    let mut rows: Vec<TrialBalanceRow> = by_account
        .into_iter()
        .map(|(account_id, (debit_total, credit_total))| {
            let acct = account_by_id[&account_id];
            let balance = acct.normal_balance.signed_balance(debit_total, credit_total);
            TrialBalanceRow {
                account_id,
                account_number: acct.number.clone(),
                account_name: acct.name.clone(),
                account_type: acct.account_type,
                normal_balance: acct.normal_balance,
                active: acct.active,
                debit_total,
                credit_total,
                balance,
            }
        })
        .collect();

    rows.sort_by(|a, b| {
        a.account_number
            .cmp(&b.account_number)
            .then_with(|| a.account_id.cmp(&b.account_id))
    });

    Ok(TrialBalance {
        as_of,
        accounts: rows,
        total_debits,
        total_credits,
        difference,
        in_balance,
    })
}

/// One account line inside an asset, liability, or equity section of a
/// [`BalanceSheet`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BalanceSheetLine {
    pub account_id: Uuid,
    pub account_number: String,
    pub account_name: String,
    pub account_type: AccountType,
    pub normal_balance: NormalBalance,
    pub active: bool,
    /// Balance signed in the section's natural direction (`debit - credit` for
    /// assets, `credit - debit` for liabilities and equity), so contra accounts
    /// (such as Accumulated Depreciation or Owner Draws) carry a negative sign
    /// and reduce their section total.
    pub balance: Cents,
}

impl BalanceSheetLine {
    fn from_trial_balance_row(row: &TrialBalanceRow, balance: Cents) -> Self {
        Self {
            account_id: row.account_id,
            account_number: row.account_number.clone(),
            account_name: row.account_name.clone(),
            account_type: row.account_type,
            normal_balance: row.normal_balance,
            active: row.active,
            balance,
        }
    }
}

/// Balance sheet as of an inclusive cutoff date (`entry_date <= as_of`).
///
/// Built directly from [`TrialBalance`] output (via [`balance_sheet_from_trial_balance`]
/// or [`balance_sheet`]) so it obeys the exact same ledger inclusion rule as
/// [`trial_balance`] without re-summing lines a second way.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BalanceSheet {
    pub as_of: NaiveDate,
    pub assets: Vec<BalanceSheetLine>,
    pub asset_total: Cents,
    pub liabilities: Vec<BalanceSheetLine>,
    pub liability_total: Cents,
    pub equity: Vec<BalanceSheetLine>,
    pub equity_total: Cents,
    /// Unclosed net earnings (`revenue - expenses`) through `as_of`, including
    /// closing entries so closed years have already moved into equity.
    pub current_earnings: Cents,
    pub equity_plus_earnings: Cents,
    pub liabilities_plus_equity: Cents,
    /// `asset_total == liabilities_plus_equity`. Always `true` for any set of
    /// balanced entries.
    pub in_balance: bool,
}

impl BalanceSheet {
    pub fn is_balanced(&self) -> bool {
        self.in_balance
    }
}

fn checked_section_balance(account_type: AccountType, debit: Cents, credit: Cents) -> Result<Cents, LedgerError> {
    match account_type.default_normal_balance() {
        NormalBalance::Debit => debit.checked_sub(credit),
        NormalBalance::Credit => credit.checked_sub(debit),
    }
    .ok_or(LedgerError::AmountOverflow)
}

/// Builds a [`BalanceSheet`] from an already-computed [`TrialBalance`].
///
/// - Each section's line balances are signed in the section's natural direction
///   (`debit - credit` for assets; `credit - debit` for liabilities and equity),
///   so contra accounts reduce their section total and the accounting equation
///   `assets = liabilities + equity + current_earnings` holds for every
///   balanced ledger.
/// - Inactive accounts carrying a non-zero balance are retained (fixing the
///   Rails bug where dropping inactive accounts could make `in_balance` false).
///   Inactive accounts whose balance has netted to zero are omitted from the
///   section lines.
/// - `current_earnings = revenue - expenses` over all revenue/expense rows in
///   `tb` (which already include closing entries through `as_of`).
/// - Section lines preserve `tb.accounts`' deterministic `(account_number, account_id)` order.
pub fn balance_sheet_from_trial_balance(tb: &TrialBalance) -> Result<BalanceSheet, LedgerError> {
    let mut assets = Vec::new();
    let mut liabilities = Vec::new();
    let mut equity = Vec::new();

    let mut asset_total = Cents::ZERO;
    let mut liability_total = Cents::ZERO;
    let mut equity_total = Cents::ZERO;
    let mut revenue_total = Cents::ZERO;
    let mut expense_total = Cents::ZERO;

    for row in &tb.accounts {
        let balance = checked_section_balance(row.account_type, row.debit_total, row.credit_total)?;

        match row.account_type {
            AccountType::Asset => {
                asset_total = asset_total.checked_add(balance).ok_or(LedgerError::AmountOverflow)?;
                if row.active || !balance.is_zero() {
                    assets.push(BalanceSheetLine::from_trial_balance_row(row, balance));
                }
            }
            AccountType::Liability => {
                liability_total = liability_total
                    .checked_add(balance)
                    .ok_or(LedgerError::AmountOverflow)?;
                if row.active || !balance.is_zero() {
                    liabilities.push(BalanceSheetLine::from_trial_balance_row(row, balance));
                }
            }
            AccountType::Equity => {
                equity_total = equity_total.checked_add(balance).ok_or(LedgerError::AmountOverflow)?;
                if row.active || !balance.is_zero() {
                    equity.push(BalanceSheetLine::from_trial_balance_row(row, balance));
                }
            }
            AccountType::Revenue => {
                revenue_total = revenue_total.checked_add(balance).ok_or(LedgerError::AmountOverflow)?;
            }
            AccountType::Expense => {
                expense_total = expense_total.checked_add(balance).ok_or(LedgerError::AmountOverflow)?;
            }
        }
    }

    let current_earnings = revenue_total
        .checked_sub(expense_total)
        .ok_or(LedgerError::AmountOverflow)?;
    let equity_plus_earnings = equity_total
        .checked_add(current_earnings)
        .ok_or(LedgerError::AmountOverflow)?;
    let liabilities_plus_equity = liability_total
        .checked_add(equity_plus_earnings)
        .ok_or(LedgerError::AmountOverflow)?;
    let in_balance = asset_total == liabilities_plus_equity;

    Ok(BalanceSheet {
        as_of: tb.as_of,
        assets,
        asset_total,
        liabilities,
        liability_total,
        equity,
        equity_total,
        current_earnings,
        equity_plus_earnings,
        liabilities_plus_equity,
        in_balance,
    })
}

/// Computes the accrual balance sheet as of `as_of` (inclusive) by delegating
/// line aggregation to [`trial_balance`] and structuring the sections via
/// [`balance_sheet_from_trial_balance`].
pub fn balance_sheet(
    lines: &[PostedLine],
    accounts: &[TrialBalanceAccount],
    as_of: NaiveDate,
) -> Result<BalanceSheet, LedgerError> {
    let tb = trial_balance(lines, accounts, as_of)?;
    balance_sheet_from_trial_balance(&tb)
}

/// Period-bounded Profit & Loss totals (`from <= entry_date <= to`, inclusive).
///
/// Computed by [`profit_loss_totals`] from the same [`PostedLine`] rows used by
/// [`trial_balance`] and [`balance_sheet`]. Shared by `report.snapshot`
/// (issue #30) and the full Profit & Loss report (issue #29).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfitLossTotals {
    pub from: NaiveDate,
    pub to: NaiveDate,
    pub revenue: Cents,
    pub expenses: Cents,
    pub net_income: Cents,
}

/// Computes accrual Profit & Loss totals over `from..=to` (inclusive on both
/// ends) from [`PostedLine`] rows.
///
/// Inclusion rules:
/// - Lines dated before `from` or after `to` are excluded.
/// - Draft lines (`EntryStatus::Draft`) are excluded.
/// - Closing entries (`EntryType::Closing`) are excluded so closing a prior
///   year into equity never appears as negative P&L activity in the new year.
/// - Posted and reversed entries (`EntryStatus::Posted | EntryStatus::Reversed`)
///   and reversing entries (`EntryType::Reversing`) are counted on their own
///   date, matching VisiBooks' single ledger-wide reversal rule.
/// - Inactive revenue/expense accounts with activity in `from..=to` are
///   included so historical P&L totals stay accurate.
/// - Revenue is signed `credit - debit` and expenses `debit - credit` (so
///   contra-revenue reduces revenue and contra-expense reduces expenses).
pub fn profit_loss_totals(
    lines: &[PostedLine],
    accounts: &[TrialBalanceAccount],
    from: NaiveDate,
    to: NaiveDate,
) -> Result<ProfitLossTotals, LedgerError> {
    let pl_accounts: Vec<crate::profit_loss::ProfitLossAccount> = accounts
        .iter()
        .map(crate::profit_loss::ProfitLossAccount::from)
        .collect();
    let report = crate::profit_loss::profit_loss(lines, &pl_accounts, from, to)?;
    Ok(ProfitLossTotals {
        from: report.from,
        to: report.to,
        revenue: report.revenue_total,
        expenses: report.expense_total,
        net_income: report.net_income,
    })
}

/// Maximum character length of a trimmed linked-adjustment reason.
pub const ADJUSTMENT_REASON_MAX_LEN: usize = 2000;

/// Maximum ASCII character length of an adjustment idempotency key.
pub const ADJUSTMENT_IDEMPOTENCY_KEY_MAX_LEN: usize = 128;

/// Minimal account attributes needed to decide whether a journal line's account
/// is restricted for linked manual journal adjustments.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AdjustmentLineAccount {
    pub active: bool,
    pub sub_type: Option<AccountSubType>,
}

/// True when an account is restricted from linked manual journal adjustments:
/// inactive accounts and subledger control sub-types (`accounts_receivable`,
/// `accounts_payable`, `inventory`, `inventory_adjustment`, `payroll`,
/// `fixed_asset`).
///
/// Seam: configured payroll-clearing and payment-clearing accounts in company
/// settings do not exist yet; when those settings columns land, check them here.
pub fn is_adjustment_restricted_account(active: bool, sub_type: Option<AccountSubType>) -> bool {
    !active || sub_type.is_some_and(AccountSubType::is_control_sub_type)
}

/// Entry attributes needed to decide whether a journal entry may be the source
/// of a linked manual adjustment draft.
///
/// Source-document provenance is derived from the entry's own fields rather
/// than probing a hard-coded list of document tables. Seam: when subledger
/// documents add an explicit origin link on `journal_entries`, include it here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AdjustmentEligibilityInput<'a> {
    pub status: EntryStatus,
    pub reversed_by_id: Option<Uuid>,
    pub source: EntrySource,
    pub kind: EntryKind,
    pub entry_type: EntryType,
    pub reversal_of_id: Option<Uuid>,
    pub csv_upload_id: Option<Uuid>,
    pub line_accounts: &'a [AdjustmentLineAccount],
}

/// Stable reason why a journal entry cannot be adjusted with a linked manual
/// adjusting draft.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum AdjustmentIneligibleReason {
    #[error("only a posted journal can be adjusted")]
    EntryNotPosted,
    #[error("a reversed journal entry cannot be adjusted")]
    EntryReversed,
    #[error("use the original source workflow to correct this entry")]
    SourceWorkflowEntry,
    #[error("this entry has no journal lines")]
    NoLines,
    #[error("use the subledger workflow for control or inactive accounts")]
    RestrictedAccount,
}

impl AdjustmentIneligibleReason {
    /// Stable machine-readable reason code surfaced in command refusals and on
    /// `journal.get` as `adjustment_unavailable_reason`.
    pub fn code(self) -> &'static str {
        match self {
            AdjustmentIneligibleReason::EntryNotPosted => "entry_not_posted",
            AdjustmentIneligibleReason::EntryReversed => "entry_reversed",
            AdjustmentIneligibleReason::SourceWorkflowEntry => "source_workflow_entry",
            AdjustmentIneligibleReason::NoLines => "no_lines",
            AdjustmentIneligibleReason::RestrictedAccount => "restricted_account",
        }
    }
}

/// Evaluates whether a journal entry is eligible as the source of a linked
/// adjustment draft.
///
/// Rules (matching Rails `AdjustmentEligibility`, with provenance derived from
/// the entry's own fields):
/// 1. Posted and not reversed (`status == Posted && reversed_by_id.is_none()`).
/// 2. Manual source, normal kind, standard or adjusting type, not a reversal,
///    not from a CSV upload.
/// 3. Has at least one journal line.
/// 4. No line hits a restricted account (inactive or control sub-type).
pub fn check_adjustment_eligibility(input: &AdjustmentEligibilityInput<'_>) -> Result<(), AdjustmentIneligibleReason> {
    match input.status {
        EntryStatus::Draft => return Err(AdjustmentIneligibleReason::EntryNotPosted),
        EntryStatus::Reversed => return Err(AdjustmentIneligibleReason::EntryReversed),
        EntryStatus::Posted => {
            if input.reversed_by_id.is_some() {
                return Err(AdjustmentIneligibleReason::EntryReversed);
            }
        }
    }

    let is_manual_normal = input.source == EntrySource::Manual
        && input.kind == EntryKind::Normal
        && matches!(input.entry_type, EntryType::Standard | EntryType::Adjusting)
        && input.reversal_of_id.is_none()
        && input.csv_upload_id.is_none();
    if !is_manual_normal {
        return Err(AdjustmentIneligibleReason::SourceWorkflowEntry);
    }

    if input.line_accounts.is_empty() {
        return Err(AdjustmentIneligibleReason::NoLines);
    }

    if input
        .line_accounts
        .iter()
        .any(|a| is_adjustment_restricted_account(a.active, a.sub_type))
    {
        return Err(AdjustmentIneligibleReason::RestrictedAccount);
    }

    Ok(())
}

/// Input validation errors for `journal.create_adjustment`.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AdjustmentInputError {
    #[error("idempotency_key must be 1-128 characters matching [A-Za-z0-9_-]")]
    InvalidIdempotencyKey,
    #[error("reason must be 1-2000 non-blank characters")]
    InvalidReason,
}

/// Validates a linked-adjustment idempotency key: 1..=128 ASCII characters from
/// `[A-Za-z0-9_-]` (not trimmed, matching Rails).
pub fn validate_adjustment_idempotency_key(key: &str) -> Result<&str, AdjustmentInputError> {
    if key.is_empty()
        || key.len() > ADJUSTMENT_IDEMPOTENCY_KEY_MAX_LEN
        || !key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err(AdjustmentInputError::InvalidIdempotencyKey);
    }
    Ok(key)
}

/// Trims and validates a linked-adjustment reason: 1..=2000 Unicode characters.
pub fn validate_adjustment_reason(reason: &str) -> Result<&str, AdjustmentInputError> {
    let trimmed = reason.trim();
    let len = trimmed.chars().count();
    if len == 0 || len > ADJUSTMENT_REASON_MAX_LEN {
        return Err(AdjustmentInputError::InvalidReason);
    }
    Ok(trimmed)
}

/// Validates the target accounting period and date for a linked adjustment draft
/// (without requiring lines, since linked adjustments start empty).
pub fn validate_adjustment_target_period(entry_date: NaiveDate, period: PeriodWindow) -> Result<(), LedgerError> {
    period.validate()?;
    if !period.accepts_postings() {
        return Err(LedgerError::PeriodNotOpen { status: period.status });
    }
    if !period.contains(entry_date) {
        return Err(LedgerError::DateOutsidePeriod {
            entry_date,
            start_date: period.start_date,
            end_date: period.end_date,
        });
    }
    Ok(())
}

/// Formats the default memo for a linked adjustment draft:
/// `Adjustment of #<source_id>: <trimmed_reason>`.
pub fn format_adjustment_memo(source_id: Uuid, trimmed_reason: &str) -> String {
    format!("Adjustment of #{source_id}: {trimmed_reason}")
}

/// Builds the canonical JSON payload hashed with SHA-256 to form an adjustment
/// request's idempotency digest: `[source_id, actor_tag, period_id, entry_date, reason]`.
pub fn canonical_adjustment_request_payload(
    source_id: Uuid,
    actor_tag: &str,
    period_id: Uuid,
    entry_date: NaiveDate,
    trimmed_reason: &str,
) -> String {
    serde_json::to_string(&(
        source_id.to_string(),
        actor_tag,
        period_id.to_string(),
        entry_date.to_string(),
        trimmed_reason,
    ))
    .expect("serialize adjustment request payload")
}

/// One posted or reversed ledger line included in a deterministic
/// [`ledger_fingerprint`] SHA-256 digest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FingerprintLine {
    pub id: Uuid,
    pub date: NaiveDate,
    pub account_id: Uuid,
    pub debit: Cents,
    pub credit: Cents,
    pub status: EntryStatus,
}

/// Computes a deterministic SHA-256 hex digest over a set of posted/reversed
/// ledger lines (drafts are excluded).
///
/// Follows the Rails `Books::TaxPackage::CoverData#ledger_fingerprint`
/// construction (canonical sorted lines fed into SHA-256 hex digest), extended
/// with `account_id` and `status` so that under VisiBooks' single inclusion
/// rule (`status IN ('posted', 'reversed')` of every entry type):
/// - Repeated reads with no ledger changes return the exact same digest.
/// - Posting any entry on or before `as_of` changes the digest.
/// - Reversing or void-reversing an entry originally dated on or before
///   `as_of` changes the digest even when the reversal posts into a later
///   period (because the original entry's `status` transitions from `posted`
///   to `reversed`).
/// - Draft entries never affect the digest.
pub fn ledger_fingerprint(lines: &[FingerprintLine]) -> String {
    use sha2::{Digest, Sha256};

    let mut eligible: Vec<FingerprintLine> = lines
        .iter()
        .copied()
        .filter(|l| l.status != EntryStatus::Draft)
        .collect();
    eligible.sort_by(|a, b| {
        a.id.cmp(&b.id)
            .then_with(|| a.date.cmp(&b.date))
            .then_with(|| a.account_id.cmp(&b.account_id))
            .then_with(|| a.debit.cmp(&b.debit))
            .then_with(|| a.credit.cmp(&b.credit))
            .then_with(|| a.status.as_str().cmp(b.status.as_str()))
    });

    let mut digest = Sha256::new();
    for line in eligible {
        let record = format!(
            "{}:{}:{}:{}:{}:{}\n",
            line.id,
            line.date,
            line.account_id,
            line.debit.0,
            line.credit.0,
            line.status.as_str(),
        );
        digest.update(record.as_bytes());
    }
    hex::encode(digest.finalize())
}

/// Default and maximum page sizes for `journal.list`.
pub const JOURNAL_LIST_DEFAULT_LIMIT: usize = 100;
pub const JOURNAL_LIST_MAX_LIMIT: usize = 500;

/// Keyset pagination cursor for `journal.list`, matching its deterministic
/// ordering: `(entry_date DESC, created_at DESC, id DESC)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JournalListCursor {
    pub entry_date: NaiveDate,
    pub created_at: DateTime<Utc>,
    pub id: Uuid,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JournalListCursorError;

impl fmt::Display for JournalListCursorError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("invalid journal list cursor")
    }
}

impl std::error::Error for JournalListCursorError {}

impl JournalListCursor {
    pub fn encode(self) -> String {
        format!(
            "{}|{}|{}",
            self.entry_date,
            self.created_at.to_rfc3339_opts(chrono::SecondsFormat::Micros, true),
            self.id
        )
    }

    pub fn decode(raw: &str) -> Result<Self, JournalListCursorError> {
        let mut parts = raw.trim().split('|');
        let date_str = parts.next().ok_or(JournalListCursorError)?;
        let ts_str = parts.next().ok_or(JournalListCursorError)?;
        let id_str = parts.next().ok_or(JournalListCursorError)?;
        if parts.next().is_some() {
            return Err(JournalListCursorError);
        }
        let entry_date = NaiveDate::parse_from_str(date_str, "%Y-%m-%d").map_err(|_| JournalListCursorError)?;
        let created_at = DateTime::parse_from_rfc3339(ts_str)
            .map_err(|_| JournalListCursorError)?
            .with_timezone(&Utc);
        let id = Uuid::parse_str(id_str).map_err(|_| JournalListCursorError)?;
        Ok(Self {
            entry_date,
            created_at,
            id,
        })
    }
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

    fn tb_acct(
        id: Uuid,
        number: &str,
        name: &str,
        account_type: AccountType,
        normal_balance: NormalBalance,
        active: bool,
    ) -> TrialBalanceAccount {
        TrialBalanceAccount {
            id,
            number: number.to_owned(),
            name: name.to_owned(),
            account_type,
            normal_balance,
            active,
        }
    }

    fn posted_line(account_id: Uuid, side: Side, amount: Cents, date: NaiveDate) -> PostedLine {
        PostedLine {
            account_id,
            side,
            amount,
            date,
            status: EntryStatus::Posted,
            entry_type: EntryType::Standard,
        }
    }

    #[test]
    fn trial_balance_respects_inclusive_as_of_date_boundary() {
        let cash = acc(1010);
        let equity = acc(3010);
        let accounts = vec![
            tb_acct(cash, "1010", "Cash", AccountType::Asset, NormalBalance::Debit, true),
            tb_acct(
                equity,
                "3010",
                "Equity",
                AccountType::Equity,
                NormalBalance::Credit,
                true,
            ),
        ];

        let lines = vec![
            posted_line(cash, Side::Debit, Cents(10_000), d(2026, 1, 31)),
            posted_line(equity, Side::Credit, Cents(10_000), d(2026, 1, 31)),
            posted_line(cash, Side::Debit, Cents(99_900), d(2026, 2, 1)),
            posted_line(equity, Side::Credit, Cents(99_900), d(2026, 2, 1)),
        ];

        // Before any entry: empty and balanced.
        let before = trial_balance(&lines, &accounts, d(2026, 1, 30)).unwrap();
        assert!(before.accounts.is_empty());
        assert_eq!(before.total_debits, Cents::ZERO);
        assert_eq!(before.total_credits, Cents::ZERO);
        assert_eq!(before.difference, Cents::ZERO);
        assert!(before.is_balanced());
        assert!(before.ensure_balanced().is_ok());

        // On boundary: includes Jan 31, excludes Feb 1.
        let on_cutoff = trial_balance(&lines, &accounts, d(2026, 1, 31)).unwrap();
        assert_eq!(on_cutoff.total_debits, Cents(10_000));
        assert_eq!(on_cutoff.total_credits, Cents(10_000));
        assert_eq!(on_cutoff.difference, Cents::ZERO);
        assert!(on_cutoff.in_balance);
        assert_eq!(on_cutoff.account(cash).unwrap().balance, Cents(10_000));
        assert_eq!(on_cutoff.account(equity).unwrap().balance, Cents(10_000));

        // After Feb 1: includes both.
        let after = trial_balance(&lines, &accounts, d(2026, 2, 1)).unwrap();
        assert_eq!(after.total_debits, Cents(109_900));
        assert_eq!(after.total_credits, Cents(109_900));
        assert!(after.in_balance);
    }

    #[test]
    fn trial_balance_reports_imbalance_and_rejects_malformed_lines() {
        let accounts = vec![
            tb_acct(acc(1), "1010", "Cash", AccountType::Asset, NormalBalance::Debit, true),
            tb_acct(
                acc(2),
                "4010",
                "Revenue",
                AccountType::Revenue,
                NormalBalance::Credit,
                true,
            ),
        ];

        // Unbalanced lines produce a report stating in_balance = false and the exact difference.
        let unbalanced = vec![
            posted_line(acc(1), Side::Debit, Cents(500), d(2026, 1, 10)),
            posted_line(acc(2), Side::Credit, Cents(450), d(2026, 1, 10)),
        ];
        let tb = trial_balance(&unbalanced, &accounts, d(2026, 1, 31)).unwrap();
        assert!(!tb.in_balance);
        assert!(!tb.is_balanced());
        assert_eq!(tb.total_debits, Cents(500));
        assert_eq!(tb.total_credits, Cents(450));
        assert_eq!(tb.difference, Cents(50));
        assert_eq!(
            tb.ensure_balanced(),
            Err(LedgerError::Unbalanced {
                debits: Cents(500),
                credits: Cents(450),
                difference: Cents(50),
            })
        );

        // Credit-heavy imbalance yields negative difference.
        let credit_heavy = vec![
            posted_line(acc(1), Side::Debit, Cents(300), d(2026, 1, 10)),
            posted_line(acc(2), Side::Credit, Cents(450), d(2026, 1, 10)),
        ];
        let tb_cr = trial_balance(&credit_heavy, &accounts, d(2026, 1, 31)).unwrap();
        assert!(!tb_cr.in_balance);
        assert_eq!(tb_cr.difference, Cents(-150));

        // Zero, negative, overflow, and unknown account lines are rejected.
        let zero = vec![posted_line(acc(1), Side::Debit, Cents::ZERO, d(2026, 1, 10))];
        assert_eq!(
            trial_balance(&zero, &accounts, d(2026, 1, 31)),
            Err(LedgerError::ZeroAmount { line: 0 })
        );

        let negative = vec![posted_line(acc(1), Side::Debit, Cents(-10), d(2026, 1, 10))];
        assert_eq!(
            trial_balance(&negative, &accounts, d(2026, 1, 31)),
            Err(LedgerError::NegativeAmount {
                line: 0,
                amount: Cents(-10),
            })
        );

        let unknown = vec![posted_line(acc(999), Side::Debit, Cents(100), d(2026, 1, 10))];
        let err = trial_balance(&unknown, &accounts, d(2026, 1, 31)).unwrap_err();
        assert_eq!(err, LedgerError::UnknownAccount { account_id: acc(999) });
        assert_eq!(err.code(), "unknown_account");

        let huge = Cents(i64::MAX / 2 + 1);
        let overflow = vec![
            posted_line(acc(1), Side::Debit, huge, d(2026, 1, 10)),
            posted_line(acc(1), Side::Debit, huge, d(2026, 1, 10)),
        ];
        assert_eq!(
            trial_balance(&overflow, &accounts, d(2026, 1, 31)),
            Err(LedgerError::AmountOverflow)
        );
    }

    #[test]
    fn trial_balance_rules_drafts_closing_reversals_inactive_and_sorting() {
        let cash = acc(1);
        let accum_dep = acc(2); // contra asset: credit-normal
        let capital = acc(3);
        let revenue = acc(4);
        let expense = acc(5);
        let inactive_bank = acc(6);

        let accounts = vec![
            // Deliberately unsorted input order.
            tb_acct(
                expense,
                "5010",
                "Repairs",
                AccountType::Expense,
                NormalBalance::Debit,
                true,
            ),
            tb_acct(
                inactive_bank,
                "1050",
                "Closed Bank",
                AccountType::Asset,
                NormalBalance::Debit,
                false,
            ),
            tb_acct(
                accum_dep,
                "1590",
                "Accumulated Depreciation",
                AccountType::Asset,
                NormalBalance::Credit,
                true,
            ),
            tb_acct(
                revenue,
                "4010",
                "Rent Income",
                AccountType::Revenue,
                NormalBalance::Credit,
                true,
            ),
            tb_acct(
                capital,
                "3240",
                "Partner Capital",
                AccountType::Equity,
                NormalBalance::Credit,
                true,
            ),
            tb_acct(cash, "1010", "Cash", AccountType::Asset, NormalBalance::Debit, true),
        ];

        let mut lines = Vec::new();

        // Prior-year posted entries (Dec 2025): $1,000 revenue, $400 expense, $100 depreciation.
        lines.extend(
            JournalEntry::new(
                d(2025, 12, 15),
                None,
                vec![
                    JournalLine::debit(cash, Cents(100_000), None),
                    JournalLine::credit(revenue, Cents(100_000), None),
                ],
            )
            .to_posted_lines()
            .unwrap(),
        );
        lines.extend(
            JournalEntry::new(
                d(2025, 12, 20),
                None,
                vec![
                    JournalLine::debit(expense, Cents(40_000), None),
                    JournalLine::credit(inactive_bank, Cents(40_000), None),
                ],
            )
            .to_posted_lines()
            .unwrap(),
        );
        lines.extend(
            JournalEntry::new(
                d(2025, 12, 25),
                None,
                vec![
                    JournalLine::debit(expense, Cents(10_000), None),
                    JournalLine::credit(accum_dep, Cents(10_000), None),
                ],
            )
            .to_posted_lines()
            .unwrap(),
        );

        // Closing entry on 2026-01-01: zeroes Revenue ($1,000) and Expense ($500) into Capital ($500).
        lines.extend(
            JournalEntry::new(
                d(2026, 1, 1),
                None,
                vec![
                    JournalLine::debit(revenue, Cents(100_000), None),
                    JournalLine::credit(expense, Cents(50_000), None),
                    JournalLine::credit(capital, Cents(50_000), None),
                ],
            )
            .to_posted_lines_with(EntryStatus::Posted, EntryType::Closing)
            .unwrap(),
        );

        // Void-reversed entry: original on 2026-01-03 (status = Reversed),
        // reversal on 2026-02-01 (status = Posted, entry_type = Reversing).
        let voided_orig = JournalEntry::new(
            d(2026, 1, 3),
            Some("Wrong charge".into()),
            vec![
                JournalLine::debit(cash, Cents(25_000), None),
                JournalLine::credit(revenue, Cents(25_000), None),
            ],
        );
        let void_rev = reverse_entry_on(acc(9999), &voided_orig, d(2026, 2, 1)).unwrap();
        lines.extend(
            voided_orig
                .to_posted_lines_with(EntryStatus::Reversed, EntryType::Standard)
                .unwrap(),
        );
        lines.extend(void_rev.to_posted_lines().unwrap());

        // Draft entry on 2026-01-04: must be ignored completely.
        lines.extend(
            JournalEntry::new(
                d(2026, 1, 4),
                None,
                vec![
                    JournalLine::debit(cash, Cents(999_999), None),
                    JournalLine::credit(revenue, Cents(999_999), None),
                ],
            )
            .to_posted_lines_with(EntryStatus::Draft, EntryType::Standard)
            .unwrap(),
        );

        // As of 2026-01-05: closing included, inactive account included, draft excluded,
        // voided original on 2026-01-03 included (reversal on 2026-02-01 is after cutoff).
        let jan = trial_balance(&lines, &accounts, d(2026, 1, 5)).unwrap();
        assert!(jan.in_balance);
        assert_eq!(jan.difference, Cents::ZERO);

        // Sorted lexicographically by account_number.
        let numbers: Vec<&str> = jan.accounts.iter().map(|r| r.account_number.as_str()).collect();
        assert_eq!(numbers, vec!["1010", "1050", "1590", "3240", "4010", "5010"]);

        // Inactive account is preserved with active: false, keeping totals balanced.
        let inactive_row = jan.account(inactive_bank).unwrap();
        assert!(!inactive_row.active);
        assert_eq!(inactive_row.balance, Cents(-40_000));

        // Contra asset (credit-normal) has positive credit balance.
        let dep_row = jan.account(accum_dep).unwrap();
        assert_eq!(dep_row.account_type, AccountType::Asset);
        assert_eq!(dep_row.normal_balance, NormalBalance::Credit);
        assert_eq!(dep_row.balance, Cents(10_000));

        // Closing entry zeroed prior-year revenue/expense; only Jan 3 entry remains on revenue.
        assert_eq!(jan.account(revenue).unwrap().balance, Cents(25_000));
        assert_eq!(jan.account(expense).unwrap().balance, Cents::ZERO);
        assert_eq!(jan.account(capital).unwrap().balance, Cents(50_000));

        // As of 2026-02-05: void reversal on Feb 1 cancels the Jan 3 entry on revenue & cash.
        let feb = trial_balance(&lines, &accounts, d(2026, 2, 5)).unwrap();
        assert!(feb.in_balance);
        assert_eq!(feb.account(revenue).unwrap().balance, Cents::ZERO);
        assert_eq!(feb.account(cash).unwrap().balance, Cents(100_000));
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

    fn prop_accounts() -> Vec<TrialBalanceAccount> {
        vec![
            tb_acct(acc(1), "1010", "Cash", AccountType::Asset, NormalBalance::Debit, true),
            tb_acct(
                acc(2),
                "1590",
                "Accum Depr",
                AccountType::Asset,
                NormalBalance::Credit,
                true,
            ),
            tb_acct(
                acc(3),
                "2010",
                "Accounts Payable",
                AccountType::Liability,
                NormalBalance::Credit,
                true,
            ),
            tb_acct(
                acc(4),
                "3010",
                "Owners Equity",
                AccountType::Equity,
                NormalBalance::Credit,
                true,
            ),
            tb_acct(
                acc(5),
                "3100",
                "Owner Draws",
                AccountType::Equity,
                NormalBalance::Debit,
                false,
            ),
            tb_acct(
                acc(6),
                "4010",
                "Revenue",
                AccountType::Revenue,
                NormalBalance::Credit,
                true,
            ),
            tb_acct(
                acc(7),
                "5010",
                "Expense",
                AccountType::Expense,
                NormalBalance::Debit,
                true,
            ),
            tb_acct(
                acc(8),
                "5990",
                "Legacy Expense",
                AccountType::Expense,
                NormalBalance::Debit,
                false,
            ),
        ]
    }

    fn arb_entry_status() -> impl Strategy<Value = EntryStatus> {
        prop_oneof![
            Just(EntryStatus::Draft),
            Just(EntryStatus::Posted),
            Just(EntryStatus::Reversed),
        ]
    }

    fn arb_entry_type() -> impl Strategy<Value = EntryType> {
        prop_oneof![
            Just(EntryType::Standard),
            Just(EntryType::Adjusting),
            Just(EntryType::Closing),
            Just(EntryType::Reversing),
        ]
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
            let accounts = prop_accounts();
            let rev = reverse_entry(orig_id, &entry).unwrap();
            let mut posted = entry
                .to_posted_lines_with(EntryStatus::Reversed, EntryType::Standard)
                .unwrap();
            posted.extend(rev.to_posted_lines().unwrap());

            let tb = trial_balance(&posted, &accounts, entry.date).unwrap();
            prop_assert!(tb.is_balanced());
            prop_assert_eq!(tb.difference, Cents::ZERO);
            prop_assert!(tb.ensure_balanced().is_ok());
            for row in &tb.accounts {
                prop_assert_eq!(row.debit_total, row.credit_total);
                prop_assert_eq!(row.balance, Cents::ZERO);
            }
        }

        #[test]
        fn void_reversal_in_later_period_preserves_prior_as_of_and_nets_to_zero_on_void_date(
            entry in arb_balanced_entry(),
            orig_id in any::<u128>().prop_map(Uuid::from_u128),
            days_later in 1i64..=90i64,
        ) {
            let accounts = prop_accounts();
            let void_date = entry.date + chrono::Duration::days(days_later);
            let rev = void_reverse_entry(orig_id, &entry, void_date).unwrap();
            prop_assert_eq!(rev.date, void_date);
            prop_assert_eq!(rev.reversal_of, Some(orig_id));

            let orig_posted = entry.to_posted_lines().unwrap();
            let mut combined = orig_posted.clone();
            combined.extend(rev.to_posted_lines().unwrap());

            // Any as-of date before void_date (including a closed period's end) is unchanged.
            let day_before = void_date - chrono::Duration::days(1);
            let before = trial_balance(&orig_posted, &accounts, day_before).unwrap();
            let after = trial_balance(&combined, &accounts, day_before).unwrap();
            prop_assert_eq!(after, before);

            // On the void date every account nets to zero while staying balanced.
            let on_void = trial_balance(&combined, &accounts, void_date).unwrap();
            prop_assert!(on_void.in_balance);
            for row in &on_void.accounts {
                prop_assert_eq!(row.balance, Cents::ZERO);
            }
        }

        #[test]
        fn trial_balance_always_balances_for_generated_balanced_entries(
            entries in prop::collection::vec((arb_balanced_entry(), arb_entry_status(), arb_entry_type()), 0..=25),
            as_of in arb_date(),
        ) {
            let accounts = prop_accounts();
            let mut posted = Vec::new();
            let mut expected_total = Cents::ZERO;

            for (entry, status, entry_type) in &entries {
                let totals = validate_entry(entry).unwrap();
                if entry.date <= as_of && *status != EntryStatus::Draft {
                    expected_total += totals.total();
                }
                posted.extend(entry.to_posted_lines_with(*status, *entry_type).unwrap());
            }

            let tb = trial_balance(&posted, &accounts, as_of).unwrap();
            prop_assert!(tb.in_balance);
            prop_assert!(tb.is_balanced());
            prop_assert_eq!(tb.difference, Cents::ZERO);
            prop_assert!(tb.ensure_balanced().is_ok());
            prop_assert_eq!(tb.total_debits, expected_total);
            prop_assert_eq!(tb.total_credits, expected_total);

            let sum_debits: Cents = tb.accounts.iter().map(|a| a.debit_total).sum();
            let sum_credits: Cents = tb.accounts.iter().map(|a| a.credit_total).sum();
            prop_assert_eq!(sum_debits, tb.total_debits);
            prop_assert_eq!(sum_credits, tb.total_credits);

            // Every row's balance matches its normal_balance direction.
            for row in &tb.accounts {
                prop_assert_eq!(row.balance, row.normal_balance.signed_balance(row.debit_total, row.credit_total));
            }

            // Accounts are strictly sorted by (account_number, account_id) and unique.
            for pair in tb.accounts.windows(2) {
                prop_assert!(
                    (pair[0].account_number.as_str(), pair[0].account_id)
                        < (pair[1].account_number.as_str(), pair[1].account_id)
                );
            }

            // Order of input lines and accounts does not affect the trial balance.
            let mut reversed_posted = posted;
            reversed_posted.reverse();
            let mut reversed_accounts = accounts;
            reversed_accounts.reverse();
            let tb_rev = trial_balance(&reversed_posted, &reversed_accounts, as_of).unwrap();
            prop_assert_eq!(tb, tb_rev);
        }

        #[test]
        fn trial_balance_reports_exact_imbalance_when_a_line_is_perturbed(
            entry in arb_balanced_entry(),
            idx_seed in any::<usize>(),
            delta in 1i64..=100_000i64,
        ) {
            let accounts = prop_accounts();
            let mut posted = entry.to_posted_lines().unwrap();
            let idx = idx_seed % posted.len();
            let side = posted[idx].side;
            posted[idx].amount += Cents(delta);

            let tb = trial_balance(&posted, &accounts, entry.date).unwrap();
            prop_assert!(!tb.in_balance);
            let expected_diff = match side {
                Side::Debit => Cents(delta),
                Side::Credit => Cents(-delta),
            };
            prop_assert_eq!(tb.difference, expected_diff);
            prop_assert_eq!(
                tb.ensure_balanced(),
                Err(LedgerError::Unbalanced {
                    debits: tb.total_debits,
                    credits: tb.total_credits,
                    difference: expected_diff,
                })
            );
        }

        #[test]
        fn balance_sheet_always_balances_for_generated_balanced_entries(
            entries in prop::collection::vec((arb_balanced_entry(), arb_entry_status(), arb_entry_type()), 0..=25),
            as_of in arb_date(),
        ) {
            let accounts = prop_accounts();
            let mut posted = Vec::new();
            for (entry, status, entry_type) in &entries {
                posted.extend(entry.to_posted_lines_with(*status, *entry_type).unwrap());
            }

            let tb = trial_balance(&posted, &accounts, as_of).unwrap();
            let bs = balance_sheet(&posted, &accounts, as_of).unwrap();
            prop_assert_eq!(&bs, &balance_sheet_from_trial_balance(&tb).unwrap());

            prop_assert!(bs.in_balance);
            prop_assert!(bs.is_balanced());
            prop_assert_eq!(bs.as_of, as_of);
            prop_assert_eq!(bs.equity_plus_earnings, bs.equity_total + bs.current_earnings);
            prop_assert_eq!(bs.liabilities_plus_equity, bs.liability_total + bs.equity_plus_earnings);
            prop_assert_eq!(bs.asset_total, bs.liabilities_plus_equity);

            let asset_sum: Cents = bs.assets.iter().map(|l| l.balance).sum();
            let liab_sum: Cents = bs.liabilities.iter().map(|l| l.balance).sum();
            let eq_sum: Cents = bs.equity.iter().map(|l| l.balance).sum();
            prop_assert_eq!(asset_sum, bs.asset_total);
            prop_assert_eq!(liab_sum, bs.liability_total);
            prop_assert_eq!(eq_sum, bs.equity_total);

            for section in [&bs.assets, &bs.liabilities, &bs.equity] {
                for pair in section.windows(2) {
                    prop_assert!(
                        (pair[0].account_number.as_str(), pair[0].account_id)
                            < (pair[1].account_number.as_str(), pair[1].account_id)
                    );
                }
            }

            // Order of input lines and accounts does not affect the balance sheet.
            let mut rev_posted = posted;
            rev_posted.reverse();
            let mut rev_accounts = accounts;
            rev_accounts.reverse();
            let bs_rev = balance_sheet(&rev_posted, &rev_accounts, as_of).unwrap();
            prop_assert_eq!(bs, bs_rev);
        }

        #[test]
        fn balance_sheet_detects_imbalance_when_a_line_is_perturbed(
            entry in arb_balanced_entry(),
            idx_seed in any::<usize>(),
            delta in 1i64..=100_000i64,
        ) {
            let accounts = prop_accounts();
            let mut posted = entry.to_posted_lines().unwrap();
            let idx = idx_seed % posted.len();
            let side = posted[idx].side;
            posted[idx].amount += Cents(delta);

            let bs = balance_sheet(&posted, &accounts, entry.date).unwrap();
            prop_assert!(!bs.in_balance);
            let expected_diff = match side {
                Side::Debit => Cents(delta),
                Side::Credit => Cents(-delta),
            };
            prop_assert_eq!(bs.asset_total - bs.liabilities_plus_equity, expected_diff);
        }

        #[test]
        fn profit_loss_totals_matches_unclosed_current_earnings_and_excludes_closing(
            entries in prop::collection::vec((arb_balanced_entry(), arb_entry_status()), 0..=20),
            as_of in arb_date(),
        ) {
            let accounts = prop_accounts();
            let mut posted = Vec::new();
            for (entry, status) in &entries {
                posted.extend(entry.to_posted_lines_with(*status, EntryType::Standard).unwrap());
            }

            let bs = balance_sheet(&posted, &accounts, as_of).unwrap();
            let pl = profit_loss_totals(&posted, &accounts, d(2025, 1, 1), as_of).unwrap();
            prop_assert_eq!(pl.net_income, pl.revenue - pl.expenses);
            prop_assert_eq!(pl.net_income, bs.current_earnings);

            // Appending a closing entry on or before as_of must not alter P&L totals.
            let mut with_closing = posted;
            with_closing.push(PostedLine {
                account_id: acc(6),
                side: Side::Debit,
                amount: Cents(12_345),
                date: as_of,
                status: EntryStatus::Posted,
                entry_type: EntryType::Closing,
            });
            with_closing.push(PostedLine {
                account_id: acc(4),
                side: Side::Credit,
                amount: Cents(12_345),
                date: as_of,
                status: EntryStatus::Posted,
                entry_type: EntryType::Closing,
            });
            let pl_after = profit_loss_totals(&with_closing, &accounts, d(2025, 1, 1), as_of).unwrap();
            prop_assert_eq!(pl_after, pl);
        }
    }

    // ── Balance sheet & P&L totals unit tests ─────────────────────────────────

    #[test]
    fn balance_sheet_equation_profit_loss_contra_and_inactive_accounts() {
        let cash = acc(1010);
        let petty = acc(1020);
        let accum_dep = acc(1590);
        let ap = acc(2010);
        let eq = acc(3010);
        let draws = acc(3100);
        let rev = acc(4010);
        let exp = acc(5010);

        let accounts = vec![
            tb_acct(cash, "1010", "Cash", AccountType::Asset, NormalBalance::Debit, true),
            tb_acct(
                petty,
                "1020",
                "Petty Cash",
                AccountType::Asset,
                NormalBalance::Debit,
                false, // inactive!
            ),
            tb_acct(
                accum_dep,
                "1590",
                "Accumulated Depreciation",
                AccountType::Asset,
                NormalBalance::Credit, // contra asset
                true,
            ),
            tb_acct(ap, "2010", "AP", AccountType::Liability, NormalBalance::Credit, true),
            tb_acct(eq, "3010", "Equity", AccountType::Equity, NormalBalance::Credit, true),
            tb_acct(
                draws,
                "3100",
                "Owner Draws",
                AccountType::Equity,
                NormalBalance::Debit, // contra equity
                true,
            ),
            tb_acct(
                rev,
                "4010",
                "Revenue",
                AccountType::Revenue,
                NormalBalance::Credit,
                true,
            ),
            tb_acct(exp, "5010", "Expense", AccountType::Expense, NormalBalance::Debit, true),
        ];

        // Empty ledger balances at zero.
        let empty = balance_sheet(&[], &accounts, d(2026, 1, 31)).unwrap();
        assert!(empty.in_balance);
        assert_eq!(empty.asset_total, Cents::ZERO);
        assert_eq!(empty.liabilities_plus_equity, Cents::ZERO);

        let lines = vec![
            // Owner funds 1000
            posted_line(cash, Side::Debit, Cents(100_000), d(2026, 1, 1)),
            posted_line(eq, Side::Credit, Cents(100_000), d(2026, 1, 1)),
            // Transfer 100 into now-inactive petty cash on Jan 10, sweep back on Jan 20
            posted_line(petty, Side::Debit, Cents(10_000), d(2026, 1, 10)),
            posted_line(cash, Side::Credit, Cents(10_000), d(2026, 1, 10)),
            posted_line(cash, Side::Debit, Cents(10_000), d(2026, 1, 20)),
            posted_line(petty, Side::Credit, Cents(10_000), d(2026, 1, 20)),
            // Contra asset: depreciation 150
            posted_line(exp, Side::Debit, Cents(15_000), d(2026, 1, 12)),
            posted_line(accum_dep, Side::Credit, Cents(15_000), d(2026, 1, 12)),
            // Contra equity: owner draws 200
            posted_line(draws, Side::Debit, Cents(20_000), d(2026, 1, 12)),
            posted_line(cash, Side::Credit, Cents(20_000), d(2026, 1, 12)),
            // Revenue 500, AP expense 50
            posted_line(cash, Side::Debit, Cents(50_000), d(2026, 1, 12)),
            posted_line(rev, Side::Credit, Cents(50_000), d(2026, 1, 12)),
            posted_line(exp, Side::Debit, Cents(5_000), d(2026, 1, 12)),
            posted_line(ap, Side::Credit, Cents(5_000), d(2026, 1, 12)),
        ];

        // As of Jan 15: inactive Petty Cash carries 100 -> MUST be kept!
        let mid = balance_sheet(&lines, &accounts, d(2026, 1, 15)).unwrap();
        assert!(mid.in_balance);
        assert_eq!(mid.assets.len(), 3);
        let petty_line = mid.assets.iter().find(|l| l.account_id == petty).unwrap();
        assert!(!petty_line.active);
        assert_eq!(petty_line.balance, Cents(10_000));
        // Contra asset has negative section balance (-150), contra equity has negative (-200).
        let dep_line = mid.assets.iter().find(|l| l.account_id == accum_dep).unwrap();
        assert_eq!(dep_line.balance, Cents(-15_000));
        let draws_line = mid.equity.iter().find(|l| l.account_id == draws).unwrap();
        assert_eq!(draws_line.balance, Cents(-20_000));
        // Cash = 1000 - 100 - 200 + 500 = 1200; Petty = 100; AccumDep = -150 -> Assets = 1150
        assert_eq!(mid.asset_total, Cents(115_000));
        assert_eq!(mid.liability_total, Cents(5_000));
        // Equity = 1000 - 200 = 800; Current earnings = 500 - 200 = 300 -> L+E = 1150
        assert_eq!(mid.equity_total, Cents(80_000));
        assert_eq!(mid.current_earnings, Cents(30_000));
        assert_eq!(mid.equity_plus_earnings, Cents(110_000));
        assert_eq!(mid.liabilities_plus_equity, Cents(115_000));

        // As of Jan 31: inactive Petty Cash is swept to zero -> omitted cleanly, still in balance.
        let end = balance_sheet(&lines, &accounts, d(2026, 1, 31)).unwrap();
        assert!(end.in_balance);
        assert!(end.assets.iter().all(|l| l.account_id != petty));
        assert_eq!(end.asset_total, Cents(115_000));
    }

    #[test]
    fn profit_loss_totals_boundaries_closing_exclusion_and_errors() {
        let cash = acc(1010);
        let eq = acc(3010);
        let rev = acc(4010);
        let exp = acc(5010);
        let accounts = vec![
            tb_acct(cash, "1010", "Cash", AccountType::Asset, NormalBalance::Debit, true),
            tb_acct(eq, "3010", "Equity", AccountType::Equity, NormalBalance::Credit, true),
            tb_acct(
                rev,
                "4010",
                "Revenue",
                AccountType::Revenue,
                NormalBalance::Credit,
                true,
            ),
            tb_acct(exp, "5010", "Expense", AccountType::Expense, NormalBalance::Debit, true),
        ];

        let lines = vec![
            // Prior year: 1000 rev, 400 exp
            posted_line(cash, Side::Debit, Cents(100_000), d(2025, 12, 15)),
            posted_line(rev, Side::Credit, Cents(100_000), d(2025, 12, 15)),
            posted_line(exp, Side::Debit, Cents(40_000), d(2025, 12, 20)),
            posted_line(cash, Side::Credit, Cents(40_000), d(2025, 12, 20)),
            // Closing entry on 2026-01-01
            PostedLine {
                account_id: rev,
                side: Side::Debit,
                amount: Cents(100_000),
                date: d(2026, 1, 1),
                status: EntryStatus::Posted,
                entry_type: EntryType::Closing,
            },
            PostedLine {
                account_id: exp,
                side: Side::Credit,
                amount: Cents(40_000),
                date: d(2026, 1, 1),
                status: EntryStatus::Posted,
                entry_type: EntryType::Closing,
            },
            PostedLine {
                account_id: eq,
                side: Side::Credit,
                amount: Cents(60_000),
                date: d(2026, 1, 1),
                status: EntryStatus::Posted,
                entry_type: EntryType::Closing,
            },
            // New year activity on boundaries
            posted_line(cash, Side::Debit, Cents(20_000), d(2026, 1, 1)),
            posted_line(rev, Side::Credit, Cents(20_000), d(2026, 1, 1)),
            posted_line(exp, Side::Debit, Cents(5_000), d(2026, 1, 31)),
            posted_line(cash, Side::Credit, Cents(5_000), d(2026, 1, 31)),
            // Draft in window (must be excluded)
            PostedLine {
                account_id: rev,
                side: Side::Credit,
                amount: Cents(99_900),
                date: d(2026, 1, 15),
                status: EntryStatus::Draft,
                entry_type: EntryType::Standard,
            },
            // After window (must be excluded)
            posted_line(rev, Side::Credit, Cents(88_800), d(2026, 2, 1)),
        ];

        // 2026 Jan P&L excludes closing entry, draft, 2025, and Feb 1.
        let jan_pl = profit_loss_totals(&lines, &accounts, d(2026, 1, 1), d(2026, 1, 31)).unwrap();
        assert_eq!(jan_pl.revenue, Cents(20_000));
        assert_eq!(jan_pl.expenses, Cents(5_000));
        assert_eq!(jan_pl.net_income, Cents(15_000));

        // 2025 Dec P&L unchanged.
        let dec_pl = profit_loss_totals(&lines, &accounts, d(2025, 12, 1), d(2025, 12, 31)).unwrap();
        assert_eq!(dec_pl.revenue, Cents(100_000));
        assert_eq!(dec_pl.expenses, Cents(40_000));
        assert_eq!(dec_pl.net_income, Cents(60_000));

        // Balance sheet as of 2026-01-31 includes closing entry: 600 in equity, 150 in current earnings.
        let bs = balance_sheet(&lines, &accounts, d(2026, 1, 31)).unwrap();
        assert!(bs.in_balance);
        assert_eq!(bs.equity_total, Cents(60_000));
        assert_eq!(bs.current_earnings, Cents(15_000));

        // Invalid range (to < from) refused.
        assert_eq!(
            profit_loss_totals(&lines, &accounts, d(2026, 2, 1), d(2026, 1, 31)),
            Err(LedgerError::InvalidPeriodRange {
                start_date: d(2026, 2, 1),
                end_date: d(2026, 1, 31),
            })
        );
    }

    proptest! {

        #[test]
        fn valid_adjustment_idempotency_keys_round_trip(key in "[A-Za-z0-9_-]{1,128}") {
            prop_assert_eq!(validate_adjustment_idempotency_key(&key), Ok(key.as_str()));
        }

        #[test]
        fn valid_adjustment_reasons_trim_and_bound_length(
            prefix in "[ \t\n]{0,4}",
            body in "[A-Za-z0-9]{1,50}",
            suffix in "[ \t\n]{0,4}",
        ) {
            let raw = format!("{prefix}{body}{suffix}");
            prop_assert_eq!(validate_adjustment_reason(&raw), Ok(body.as_str()));
        }
    }

    fn eligible_input(lines: &[AdjustmentLineAccount]) -> AdjustmentEligibilityInput<'_> {
        AdjustmentEligibilityInput {
            status: EntryStatus::Posted,
            reversed_by_id: None,
            source: EntrySource::Manual,
            kind: EntryKind::Normal,
            entry_type: EntryType::Standard,
            reversal_of_id: None,
            csv_upload_id: None,
            line_accounts: lines,
        }
    }

    #[test]
    fn adjustment_eligibility_accepts_posted_manual_standard_and_adjusting() {
        let lines = [
            AdjustmentLineAccount {
                active: true,
                sub_type: Some(AccountSubType::Cash),
            },
            AdjustmentLineAccount {
                active: true,
                sub_type: Some(AccountSubType::Income),
            },
        ];
        assert_eq!(check_adjustment_eligibility(&eligible_input(&lines)), Ok(()));

        let mut adj = eligible_input(&lines);
        adj.entry_type = EntryType::Adjusting;
        assert_eq!(check_adjustment_eligibility(&adj), Ok(()));
    }

    #[test]
    fn adjustment_eligibility_refuses_every_ineligible_condition_with_stable_codes() {
        let ok_lines = [
            AdjustmentLineAccount {
                active: true,
                sub_type: None,
            },
            AdjustmentLineAccount {
                active: true,
                sub_type: Some(AccountSubType::Bank),
            },
        ];

        // Draft and reversed entries.
        let mut draft = eligible_input(&ok_lines);
        draft.status = EntryStatus::Draft;
        assert_eq!(
            check_adjustment_eligibility(&draft).unwrap_err().code(),
            "entry_not_posted"
        );

        let mut reversed = eligible_input(&ok_lines);
        reversed.status = EntryStatus::Reversed;
        assert_eq!(
            check_adjustment_eligibility(&reversed).unwrap_err().code(),
            "entry_reversed"
        );

        let mut posted_with_rev = eligible_input(&ok_lines);
        posted_with_rev.reversed_by_id = Some(acc(99));
        assert_eq!(
            check_adjustment_eligibility(&posted_with_rev).unwrap_err().code(),
            "entry_reversed"
        );

        // Workflow / non-manual origins.
        for src in [EntrySource::Import, EntrySource::Rule, EntrySource::OwnerAllocation] {
            let mut e = eligible_input(&ok_lines);
            e.source = src;
            assert_eq!(
                check_adjustment_eligibility(&e).unwrap_err().code(),
                "source_workflow_entry"
            );
        }

        let mut opening = eligible_input(&ok_lines);
        opening.kind = EntryKind::Opening;
        assert_eq!(
            check_adjustment_eligibility(&opening).unwrap_err().code(),
            "source_workflow_entry"
        );

        for et in [EntryType::Closing, EntryType::Reversing] {
            let mut e = eligible_input(&ok_lines);
            e.entry_type = et;
            assert_eq!(
                check_adjustment_eligibility(&e).unwrap_err().code(),
                "source_workflow_entry"
            );
        }

        let mut rev_of = eligible_input(&ok_lines);
        rev_of.reversal_of_id = Some(acc(100));
        assert_eq!(
            check_adjustment_eligibility(&rev_of).unwrap_err().code(),
            "source_workflow_entry"
        );

        let mut csv = eligible_input(&ok_lines);
        csv.csv_upload_id = Some(acc(101));
        assert_eq!(
            check_adjustment_eligibility(&csv).unwrap_err().code(),
            "source_workflow_entry"
        );

        let mut csv_import = eligible_input(&ok_lines);
        csv_import.source = EntrySource::Import;
        csv_import.csv_upload_id = Some(acc(102));
        assert_eq!(
            check_adjustment_eligibility(&csv_import).unwrap_err().code(),
            "source_workflow_entry"
        );

        // No lines.
        assert_eq!(
            check_adjustment_eligibility(&eligible_input(&[])).unwrap_err().code(),
            "no_lines"
        );

        // Inactive account.
        let inactive_lines = [
            AdjustmentLineAccount {
                active: false,
                sub_type: Some(AccountSubType::Cash),
            },
            AdjustmentLineAccount {
                active: true,
                sub_type: Some(AccountSubType::Income),
            },
        ];
        assert_eq!(
            check_adjustment_eligibility(&eligible_input(&inactive_lines))
                .unwrap_err()
                .code(),
            "restricted_account"
        );

        // Every control sub-type is restricted.
        for sub in [
            AccountSubType::AccountsReceivable,
            AccountSubType::AccountsPayable,
            AccountSubType::Inventory,
            AccountSubType::InventoryAdjustment,
            AccountSubType::Payroll,
            AccountSubType::FixedAsset,
        ] {
            assert!(sub.is_control_sub_type());
            let ctrl_lines = [
                AdjustmentLineAccount {
                    active: true,
                    sub_type: Some(sub),
                },
                AdjustmentLineAccount {
                    active: true,
                    sub_type: Some(AccountSubType::Cash),
                },
            ];
            assert_eq!(
                check_adjustment_eligibility(&eligible_input(&ctrl_lines))
                    .unwrap_err()
                    .code(),
                "restricted_account"
            );
        }
    }

    #[test]
    fn adjustment_input_validation_and_formatting() {
        assert_eq!(validate_adjustment_idempotency_key("abc_123-XYZ"), Ok("abc_123-XYZ"));
        assert!(validate_adjustment_idempotency_key("").is_err());
        assert!(validate_adjustment_idempotency_key("has space").is_err());
        assert!(validate_adjustment_idempotency_key("bad!key").is_err());
        assert!(validate_adjustment_idempotency_key(&"a".repeat(129)).is_err());
        assert!(validate_adjustment_idempotency_key(&"a".repeat(128)).is_ok());

        assert_eq!(validate_adjustment_reason("  Reclass expense  "), Ok("Reclass expense"));
        assert!(validate_adjustment_reason("   ").is_err());
        assert!(validate_adjustment_reason(&"x".repeat(2001)).is_err());
        assert!(validate_adjustment_reason(&"x".repeat(2000)).is_ok());

        let id = acc(42);
        assert_eq!(
            format_adjustment_memo(id, "Reclass expense"),
            format!("Adjustment of #{id}: Reclass expense")
        );

        let p1 = canonical_adjustment_request_payload(id, "person:1", acc(2), d(2026, 1, 20), "Reclass");
        let p2 = canonical_adjustment_request_payload(id, "person:1", acc(2), d(2026, 1, 20), "Reclass");
        let p3 = canonical_adjustment_request_payload(id, "person:1", acc(2), d(2026, 1, 20), "Different");
        let p4 = canonical_adjustment_request_payload(id, "person:2", acc(2), d(2026, 1, 20), "Reclass");
        assert_eq!(p1, p2);
        assert_ne!(p1, p3);
        assert_ne!(p1, p4);
    }

    #[test]
    fn ledger_fingerprint_is_deterministic_ignores_drafts_and_detects_status_changes() {
        // Empty ledger has the standard SHA-256 of empty bytes.
        let empty = ledger_fingerprint(&[]);
        assert_eq!(
            empty,
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(empty.len(), 64);

        let l1 = FingerprintLine {
            id: acc(10),
            date: d(2026, 1, 15),
            account_id: acc(1),
            debit: Cents(10_000),
            credit: Cents::ZERO,
            status: EntryStatus::Posted,
        };
        let l2 = FingerprintLine {
            id: acc(11),
            date: d(2026, 1, 15),
            account_id: acc(2),
            debit: Cents::ZERO,
            credit: Cents(10_000),
            status: EntryStatus::Posted,
        };
        let draft = FingerprintLine {
            id: acc(12),
            date: d(2026, 1, 16),
            account_id: acc(1),
            debit: Cents(5_000),
            credit: Cents::ZERO,
            status: EntryStatus::Draft,
        };

        let fp_posted = ledger_fingerprint(&[l1, l2]);
        assert_ne!(fp_posted, empty);
        // Input order does not matter.
        assert_eq!(fp_posted, ledger_fingerprint(&[l2, l1]));
        // Drafts do not change the fingerprint.
        assert_eq!(fp_posted, ledger_fingerprint(&[l1, l2, draft]));

        // Reversing (even before adding a later-dated reversing entry) changes the fingerprint.
        let l1_rev = FingerprintLine {
            status: EntryStatus::Reversed,
            ..l1
        };
        let l2_rev = FingerprintLine {
            status: EntryStatus::Reversed,
            ..l2
        };
        let fp_reversed = ledger_fingerprint(&[l1_rev, l2_rev]);
        assert_ne!(fp_reversed, fp_posted);

        // Changing account, date, or amount changes the fingerprint.
        let l1_other_acct = FingerprintLine {
            account_id: acc(99),
            ..l1
        };
        assert_ne!(ledger_fingerprint(&[l1_other_acct, l2]), fp_posted);
        let l1_other_date = FingerprintLine {
            date: d(2026, 1, 16),
            ..l1
        };
        assert_ne!(ledger_fingerprint(&[l1_other_date, l2]), fp_posted);
    }

    proptest! {
        #[test]
        fn ledger_fingerprint_is_permutation_invariant_and_hex64(
            raw in prop::collection::vec((1u128..500, 1u32..28, 1u128..20, 1i64..100_000, any::<bool>(), any::<bool>()), 0..25)
        ) {
            let lines: Vec<FingerprintLine> = raw
                .iter()
                .map(|&(id, day, acct, amt, is_debit, is_reversed)| FingerprintLine {
                    id: Uuid::from_u128(id),
                    date: d(2026, 1, day),
                    account_id: Uuid::from_u128(acct),
                    debit: if is_debit { Cents(amt) } else { Cents::ZERO },
                    credit: if is_debit { Cents::ZERO } else { Cents(amt) },
                    status: if is_reversed { EntryStatus::Reversed } else { EntryStatus::Posted },
                })
                .collect();
            let mut reversed_order = lines.clone();
            reversed_order.reverse();
            let fp1 = ledger_fingerprint(&lines);
            let fp2 = ledger_fingerprint(&reversed_order);
            prop_assert_eq!(&fp1, &fp2);
            prop_assert_eq!(fp1.len(), 64);
            prop_assert!(fp1.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));
        }

        #[test]
        fn journal_list_cursor_round_trips(
            day in 1u32..=28,
            secs in 1_700_000_000i64..1_800_000_000i64,
            micros in 0u32..1_000_000u32,
            id in any::<u128>(),
        ) {
            let created_at = DateTime::from_timestamp(secs, micros * 1_000).unwrap();
            let cursor = JournalListCursor {
                entry_date: d(2026, 2, day),
                created_at,
                id: Uuid::from_u128(id),
            };
            let encoded = cursor.encode();
            let decoded = JournalListCursor::decode(&encoded).unwrap();
            prop_assert_eq!(decoded, cursor);
        }
    }

    #[test]
    fn journal_list_cursor_rejects_malformed_inputs() {
        assert!(JournalListCursor::decode("").is_err());
        assert!(JournalListCursor::decode("2026-02-15").is_err());
        assert!(JournalListCursor::decode("2026-02-15|2026-02-15T12:00:00.000000Z").is_err());
        assert!(JournalListCursor::decode("2026-02-15|2026-02-15T12:00:00Z|not-a-uuid").is_err());
        assert!(
            JournalListCursor::decode("not-a-date|2026-02-15T12:00:00Z|00000000-0000-0000-0000-000000000001").is_err()
        );
        assert!(JournalListCursor::decode("2026-02-15|not-a-ts|00000000-0000-0000-0000-000000000001").is_err());
        assert!(
            JournalListCursor::decode("2026-02-15|2026-02-15T12:00:00Z|00000000-0000-0000-0000-000000000001|extra")
                .is_err()
        );
    }
}
