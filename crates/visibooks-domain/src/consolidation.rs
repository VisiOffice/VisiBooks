//! Consolidated statements and intercompany eliminations (issue #109).
//!
//! Pure domain rules with no I/O, no clock, and no database. Used by both
//! `report.consolidation` and the single-company `intercompany_balances_agree`
//! invariant check so both apply the exact same pairing and tie-out rules.
//!
//! ## Key rules
//! - **Nothing is ever plugged.** Only accounts explicitly tagged as facing a
//!   counterparty company (`counterparty_company_id`) are paired for
//!   elimination. If a pair nets to zero across a statement and is non-zero, it
//!   is eliminated with lineage `{ rule: "tagged_pair_nets_to_zero", invariant:
//!   "intercompany_balances_agree" }`. Otherwise the pair is left in the
//!   columns, reported in `mismatches`, and the report status becomes
//!   `combined` instead of `consolidated`.
//! - **Owner-facing accounts (`faces_owner`)** are never eliminated because the
//!   owner sits outside the consolidated group. They are summed across entities
//!   into one `"Due to owner"` liability row whose account number is derived
//!   from the `faces_owner` accounts themselves (never hard-coded to `"2400"`):
//!   when one or more entities carry `faces_owner` accounts, the lexicographically
//!   lowest account number among them is used (which equals the shared number
//!   whenever every entity uses the same code); when no entity has a
//!   `faces_owner` account, no synthetic row is added to the balance sheet.
//! - **Income statement inclusion (differs from legacy Rails):** income rows
//!   use VisiBooks' P&L inclusion rule (`from <= date <= to`, `status != Draft`,
//!   `entry_type != Closing`) rather than trial-balance differences, so a
//!   year-end closing entry inside `from..=to` does not zero consolidated
//!   income. Balance sheet rows use `trial_balance` as of `to` (all entry types
//!   including closing entries).
//! - **Mixed currencies are refused explicitly:** every entity in a
//!   consolidation must share one base currency.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use chrono::{Datelike, NaiveDate};
use serde::{Deserialize, Serialize};
use serde_json::json;
use uuid::Uuid;

use crate::Cents;
use crate::account::{AccountType, NormalBalance};
use crate::invariants::{CHECK_INTERCOMPANY_BALANCES_AGREE, CheckFailure, CheckOutcome, Severity, format_dollars};
use crate::ledger::{self, EntryStatus, EntryType, LedgerError, PostedLine, Side, TrialBalanceAccount};
use crate::settings::AccountingBasis;

/// Report schema version for `report.consolidation`.
pub const CONSOLIDATION_SCHEMA_VERSION: u32 = 1;

/// Lineage rule identifier attached to every eliminated intercompany pair.
pub const ELIMINATION_RULE_TAGGED_PAIR: &str = "tagged_pair_nets_to_zero";

/// Display name for the consolidated owner-facing liability row.
pub const DUE_TO_OWNER_NAME: &str = "Due to owner";

/// Note explaining why owner-facing accounts are summed rather than eliminated.
pub const DUE_TO_OWNER_NOTE: &str = "Owner-facing balances are summed, not eliminated: the owner is outside the group.";

/// Note attached to every intercompany mismatch entry.
pub const MISMATCH_NOTE: &str =
    "Left in the columns, not eliminated. Fix on the entity's own books until both sides tie.";

/// Whether every tagged intercompany pair tied (`Consolidated`) or at least one
/// pair disagreed and was left in the columns (`Combined`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConsolidationStatus {
    Consolidated,
    Combined,
}

impl ConsolidationStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            ConsolidationStatus::Consolidated => "consolidated",
            ConsolidationStatus::Combined => "combined",
        }
    }
}

/// Which financial statement an account, elimination, or mismatch belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StatementKind {
    BalanceSheet,
    IncomeStatement,
}

impl StatementKind {
    pub const ALL: [StatementKind; 2] = [StatementKind::BalanceSheet, StatementKind::IncomeStatement];

    pub const fn for_account_type(account_type: AccountType) -> Self {
        match account_type {
            AccountType::Asset | AccountType::Liability | AccountType::Equity => StatementKind::BalanceSheet,
            AccountType::Revenue | AccountType::Expense => StatementKind::IncomeStatement,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            StatementKind::BalanceSheet => "balance_sheet",
            StatementKind::IncomeStatement => "income_statement",
        }
    }
}

/// Domain validation errors for consolidation.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ConsolidationError {
    #[error("at least two companies are required to consolidate (got {count})")]
    TooFewCompanies { count: usize },
    #[error("company_ids contains duplicate company {0}")]
    DuplicateCompany(Uuid),
    #[error("from date {from} must be on or before to date {to}")]
    InvalidDateRange { from: NaiveDate, to: NaiveDate },
    #[error("all consolidated companies must share one currency; found {}", .0.join(", "))]
    MixedCurrencies(Vec<String>),
    #[error(transparent)]
    Ledger(#[from] LedgerError),
}

impl ConsolidationError {
    pub fn code(&self) -> &'static str {
        match self {
            ConsolidationError::TooFewCompanies { .. } => "too_few_companies",
            ConsolidationError::DuplicateCompany(_) => "duplicate_company",
            ConsolidationError::InvalidDateRange { .. } => "invalid_date_range",
            ConsolidationError::MixedCurrencies(_) => "mixed_currencies",
            ConsolidationError::Ledger(_) => "ledger_error",
        }
    }
}

/// Default `from` date for consolidation: 1 January of `to`'s calendar year.
pub fn default_from_for_to(to: NaiveDate) -> NaiveDate {
    NaiveDate::from_ymd_opt(to.year(), 1, 1).expect("January 1 of any valid year is valid")
}

/// Converts a raw `debit - credit` net amount into a financial statement
/// section's natural sign:
/// - `Asset` and `Expense` are debit-positive (`debit - credit`).
/// - `Liability`, `Equity`, and `Revenue` are credit-positive (`credit - debit`).
///
/// Contra accounts (such as Accumulated Depreciation or Owner Draws) therefore
/// carry a negative sign and reduce their section total so every statement
/// foots algebraically.
pub fn section_signed_amount(account_type: AccountType, net_debit: Cents) -> Result<Cents, LedgerError> {
    match account_type {
        AccountType::Asset | AccountType::Expense => Ok(net_debit),
        AccountType::Liability | AccountType::Equity | AccountType::Revenue => {
            net_debit.0.checked_neg().map(Cents).ok_or(LedgerError::AmountOverflow)
        }
    }
}

/// One tagged intercompany account and its raw `debit - credit` balance for a
/// single comparison scope (balance sheet as-of `to`, P&L range `from..=to`, or
/// cumulative ledger for `intercompany_balances_agree`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaggedAccountBalance {
    pub entity_id: Uuid,
    pub account_id: Uuid,
    pub account_number: String,
    pub account_name: String,
    pub account_type: AccountType,
    /// Raw `debit - credit` net balance regardless of normal balance side.
    pub net_debit: Cents,
}

/// Result of comparing one ordered side (`ours`) against the facing side
/// (`theirs`) using the single intercompany pairing rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PairOutcome {
    /// Neither side has any tagged accounts in this scope.
    Empty,
    /// Only one side has tagged accounts (`ours.is_empty() ^ theirs.is_empty()`).
    OneSided {
        our_net: Cents,
        their_net: Cents,
        difference: Cents,
    },
    /// Both sides have tagged accounts and both net to zero.
    TiedZero,
    /// Both sides have tagged accounts, carry non-zero balances, and cancel
    /// (`our_net + their_net == 0`).
    TiedNonZero {
        /// Positive magnitude eliminated (`|our_net| == |their_net|`).
        amount: Cents,
    },
    /// Both sides have tagged accounts, and `our_net + their_net != 0`.
    Mismatch {
        our_net: Cents,
        their_net: Cents,
        difference: Cents,
    },
}

/// Pure intercompany pairing rule shared by [`consolidate`] and
/// [`check_intercompany_balances_agree`].
///
/// Sums raw `debit - credit` on each side (`our_net`, `their_net`) and compares
/// `difference = our_net + their_net`. A pair ties when `difference == 0`
/// (our debit equals their credit, or vice versa). Nothing is ever plugged.
pub fn evaluate_intercompany_pair(
    ours: &[TaggedAccountBalance],
    theirs: &[TaggedAccountBalance],
) -> Result<PairOutcome, LedgerError> {
    if ours.is_empty() && theirs.is_empty() {
        return Ok(PairOutcome::Empty);
    }

    let mut our_net = Cents::ZERO;
    for acct in ours {
        our_net = our_net.checked_add(acct.net_debit).ok_or(LedgerError::AmountOverflow)?;
    }
    let mut their_net = Cents::ZERO;
    for acct in theirs {
        their_net = their_net
            .checked_add(acct.net_debit)
            .ok_or(LedgerError::AmountOverflow)?;
    }
    let difference = our_net.checked_add(their_net).ok_or(LedgerError::AmountOverflow)?;

    if ours.is_empty() || theirs.is_empty() {
        return Ok(PairOutcome::OneSided {
            our_net,
            their_net,
            difference,
        });
    }

    if difference.is_zero() {
        if our_net.is_zero() {
            Ok(PairOutcome::TiedZero)
        } else {
            let amount = our_net.0.checked_abs().map(Cents).ok_or(LedgerError::AmountOverflow)?;
            Ok(PairOutcome::TiedNonZero { amount })
        }
    } else {
        Ok(PairOutcome::Mismatch {
            our_net,
            their_net,
            difference,
        })
    }
}

/// Per-counterparty input for [`check_intercompany_balances_agree`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IntercompanyCounterpartyInput {
    pub counterparty_id: Uuid,
    pub counterparty_name: String,
    /// Accounts on our company tagged `counterparty_company_id == counterparty_id`.
    pub our_accounts: Vec<TaggedAccountBalance>,
    /// Accounts on `counterparty_id` tagged `counterparty_company_id == our_company_id`.
    pub their_accounts: Vec<TaggedAccountBalance>,
}

fn account_evidence_json(accounts: &[&TaggedAccountBalance]) -> Vec<serde_json::Value> {
    let mut sorted: Vec<&TaggedAccountBalance> = accounts.to_vec();
    sorted.sort_by(|a, b| {
        a.account_number
            .cmp(&b.account_number)
            .then_with(|| a.account_id.cmp(&b.account_id))
    });
    sorted
        .into_iter()
        .map(|a| {
            json!({
                "id": a.account_id,
                "number": a.account_number,
                "name": a.account_name,
            })
        })
        .collect()
}

fn format_account_names(accounts: &[&TaggedAccountBalance]) -> String {
    let mut sorted: Vec<&TaggedAccountBalance> = accounts.to_vec();
    sorted.sort_by(|a, b| {
        a.account_number
            .cmp(&b.account_number)
            .then_with(|| a.account_id.cmp(&b.account_id))
    });
    sorted
        .into_iter()
        .map(|a| a.account_name.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

/// Evaluates the single-company `intercompany_balances_agree` invariant across
/// all readable counterparties using [`evaluate_intercompany_pair`].
///
/// Rules:
/// - If no account on `counterparty` faces our company at all, emits a
///   `Warning` naming our tagged accounts and asking to tag the mirror account.
/// - Otherwise evaluates Balance Sheet and Income Statement accounts separately
///   with [`evaluate_intercompany_pair`] (so an unpaid intercompany fee where
///   both BS and P&L disagree by the same amount cannot falsely cancel to 0):
///   - `Empty`, `TiedZero`, and `TiedNonZero` pass.
///   - `Mismatch` (or non-zero `OneSided`) emits a `Critical` failure with both
///     sides and the signed `difference_minor`.
///   - Zero-balance `OneSided` on a statement emits a `Warning`.
pub fn check_intercompany_balances_agree(
    our_company_name: &str,
    counterparties: &[IntercompanyCounterpartyInput],
) -> Result<CheckOutcome, LedgerError> {
    let mut sorted_cps: Vec<&IntercompanyCounterpartyInput> = counterparties.iter().collect();
    sorted_cps.sort_by_key(|cp| cp.counterparty_id);

    let mut failures = Vec::new();

    for cp in sorted_cps {
        if cp.our_accounts.is_empty() {
            continue;
        }

        if cp.their_accounts.is_empty() {
            let our_refs: Vec<&TaggedAccountBalance> = cp.our_accounts.iter().collect();
            let our_names = format_account_names(&our_refs);
            failures.push(CheckFailure {
                check: CHECK_INTERCOMPANY_BALANCES_AGREE.to_owned(),
                severity: Severity::Warning,
                summary: format!(
                    "{our_names} faces {}, but nothing on {} faces {our_company_name}",
                    cp.counterparty_name, cp.counterparty_name
                ),
                evidence: json!({
                    "counterparty": {
                        "id": cp.counterparty_id,
                        "name": cp.counterparty_name,
                    },
                    "our_accounts": account_evidence_json(&our_refs),
                }),
                fix_hint: format!(
                    "Tag the matching account on {} (its due-to, expense, or loan side) as facing {our_company_name}.",
                    cp.counterparty_name
                ),
            });
            continue;
        }

        for statement in StatementKind::ALL {
            let ours_stmt: Vec<TaggedAccountBalance> = cp
                .our_accounts
                .iter()
                .filter(|a| StatementKind::for_account_type(a.account_type) == statement)
                .cloned()
                .collect();
            let theirs_stmt: Vec<TaggedAccountBalance> = cp
                .their_accounts
                .iter()
                .filter(|a| StatementKind::for_account_type(a.account_type) == statement)
                .cloned()
                .collect();

            match evaluate_intercompany_pair(&ours_stmt, &theirs_stmt)? {
                PairOutcome::Empty | PairOutcome::TiedZero | PairOutcome::TiedNonZero { .. } => {}
                PairOutcome::OneSided {
                    our_net: _,
                    their_net: _,
                    difference,
                } if difference.is_zero() => {
                    let our_refs: Vec<&TaggedAccountBalance> = ours_stmt.iter().collect();
                    let their_refs: Vec<&TaggedAccountBalance> = theirs_stmt.iter().collect();
                    let summary = if theirs_stmt.is_empty() {
                        format!(
                            "{} faces {}, but no {} account on {} faces {our_company_name}",
                            format_account_names(&our_refs),
                            cp.counterparty_name,
                            statement.as_str(),
                            cp.counterparty_name
                        )
                    } else {
                        format!(
                            "{} has {} account(s) facing {our_company_name}, but no {} account on {our_company_name} faces {}",
                            cp.counterparty_name,
                            statement.as_str(),
                            statement.as_str(),
                            cp.counterparty_name
                        )
                    };
                    failures.push(CheckFailure {
                        check: CHECK_INTERCOMPANY_BALANCES_AGREE.to_owned(),
                        severity: Severity::Warning,
                        summary,
                        evidence: json!({
                            "statement": statement.as_str(),
                            "counterparty": {
                                "id": cp.counterparty_id,
                                "name": cp.counterparty_name,
                            },
                            "our_accounts": account_evidence_json(&our_refs),
                            "their_accounts": account_evidence_json(&their_refs),
                        }),
                        fix_hint: format!(
                            "Tag the matching {} account on {} as facing {our_company_name}.",
                            statement.as_str(),
                            cp.counterparty_name
                        ),
                    });
                }
                PairOutcome::OneSided {
                    our_net,
                    their_net,
                    difference,
                }
                | PairOutcome::Mismatch {
                    our_net,
                    their_net,
                    difference,
                } => {
                    let our_refs: Vec<&TaggedAccountBalance> = ours_stmt.iter().collect();
                    let their_refs: Vec<&TaggedAccountBalance> = theirs_stmt.iter().collect();
                    failures.push(CheckFailure {
                        check: CHECK_INTERCOMPANY_BALANCES_AGREE.to_owned(),
                        severity: Severity::Critical,
                        summary: format!(
                            "Intercompany balance with {} is out by {}",
                            cp.counterparty_name,
                            format_dollars(difference)
                        ),
                        evidence: json!({
                            "statement": statement.as_str(),
                            "counterparty": {
                                "id": cp.counterparty_id,
                                "name": cp.counterparty_name,
                            },
                            "our_accounts": account_evidence_json(&our_refs),
                            "their_accounts": account_evidence_json(&their_refs),
                            "our_net_minor": our_net,
                            "their_net_minor": their_net,
                            "difference_minor": difference,
                        }),
                        fix_hint: "Both sides must carry the same amount. Usually one side booked a charge, \
                                   payment, or fee the other did not; fix it on that entity's own books. \
                                   Until it ties, consolidation reports this pair as combined, not eliminated."
                            .to_owned(),
                    });
                }
            }
        }
    }

    Ok(CheckOutcome::from_failures(failures))
}

// ── Consolidation report calculation ─────────────────────────────────────────

/// Account metadata needed for consolidation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConsolidationAccount {
    pub id: Uuid,
    pub number: String,
    pub name: String,
    pub account_type: AccountType,
    pub normal_balance: NormalBalance,
    pub active: bool,
    pub counterparty_company_id: Option<Uuid>,
    pub faces_owner: bool,
}

/// Complete per-company ledger input for [`consolidate`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConsolidationEntityInput {
    pub id: Uuid,
    pub name: String,
    pub base_currency: String,
    pub accounts: Vec<ConsolidationAccount>,
    /// Lines used to compute the balance sheet as of `to` (all posted/reversed
    /// entry types including `Closing`).
    pub balance_sheet_lines: Vec<PostedLine>,
    /// Lines used to compute the income statement over `from..=to` using the
    /// P&L inclusion rule (`from <= date <= to`, `status != Draft`,
    /// `entry_type != Closing`).
    pub income_lines: Vec<PostedLine>,
}

/// Company identifier and name in consolidation output.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConsolidationEntityRef {
    pub id: Uuid,
    pub name: String,
}

/// One row on the consolidated balance sheet or income statement, keyed by
/// `(number, account_type)` (except the dedicated `"Due to owner"` liability
/// row which aggregates all `faces_owner` accounts).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConsolidationRow {
    pub number: String,
    pub name: String,
    pub account_type: AccountType,
    pub per_entity: BTreeMap<Uuid, Cents>,
    pub eliminations_minor: Cents,
    pub consolidated_minor: Cents,
}

/// Column totals sharing the exact shape of a row's numeric columns.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConsolidationTotal {
    pub per_entity: BTreeMap<Uuid, Cents>,
    pub eliminations_minor: Cents,
    pub consolidated_minor: Cents,
}

impl ConsolidationTotal {
    fn zero(entity_ids: &[Uuid]) -> Self {
        Self {
            per_entity: entity_ids.iter().map(|&id| (id, Cents::ZERO)).collect(),
            eliminations_minor: Cents::ZERO,
            consolidated_minor: Cents::ZERO,
        }
    }

    fn sum_rows(entity_ids: &[Uuid], rows: &[&ConsolidationRow]) -> Result<Self, LedgerError> {
        let mut per_entity: BTreeMap<Uuid, Cents> = entity_ids.iter().map(|&id| (id, Cents::ZERO)).collect();
        let mut eliminations_minor = Cents::ZERO;
        let mut consolidated_minor = Cents::ZERO;

        for row in rows {
            for (&eid, &val) in &row.per_entity {
                let slot = per_entity.entry(eid).or_insert(Cents::ZERO);
                *slot = slot.checked_add(val).ok_or(LedgerError::AmountOverflow)?;
            }
            eliminations_minor = eliminations_minor
                .checked_add(row.eliminations_minor)
                .ok_or(LedgerError::AmountOverflow)?;
            consolidated_minor = consolidated_minor
                .checked_add(row.consolidated_minor)
                .ok_or(LedgerError::AmountOverflow)?;
        }

        Ok(Self {
            per_entity,
            eliminations_minor,
            consolidated_minor,
        })
    }

    fn combine(
        entity_ids: &[Uuid],
        plus: &[&ConsolidationTotal],
        minus: &[&ConsolidationTotal],
    ) -> Result<Self, LedgerError> {
        let mut out = Self::zero(entity_ids);
        for t in plus {
            for &eid in entity_ids {
                let v = t.per_entity.get(&eid).copied().unwrap_or(Cents::ZERO);
                let slot = out.per_entity.entry(eid).or_insert(Cents::ZERO);
                *slot = slot.checked_add(v).ok_or(LedgerError::AmountOverflow)?;
            }
            out.eliminations_minor = out
                .eliminations_minor
                .checked_add(t.eliminations_minor)
                .ok_or(LedgerError::AmountOverflow)?;
            out.consolidated_minor = out
                .consolidated_minor
                .checked_add(t.consolidated_minor)
                .ok_or(LedgerError::AmountOverflow)?;
        }
        for t in minus {
            for &eid in entity_ids {
                let v = t.per_entity.get(&eid).copied().unwrap_or(Cents::ZERO);
                let slot = out.per_entity.entry(eid).or_insert(Cents::ZERO);
                *slot = slot.checked_sub(v).ok_or(LedgerError::AmountOverflow)?;
            }
            out.eliminations_minor = out
                .eliminations_minor
                .checked_sub(t.eliminations_minor)
                .ok_or(LedgerError::AmountOverflow)?;
            out.consolidated_minor = out
                .consolidated_minor
                .checked_sub(t.consolidated_minor)
                .ok_or(LedgerError::AmountOverflow)?;
        }
        Ok(out)
    }
}

/// Totals section of the consolidated balance sheet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BalanceSheetTotals {
    pub asset: ConsolidationTotal,
    pub liability: ConsolidationTotal,
    pub equity: ConsolidationTotal,
    /// `asset - liability - equity`: unclosed earnings carried in the books as
    /// of `to`, shown so the consolidated sheet foots without posting anything.
    pub earnings: ConsolidationTotal,
}

/// Totals section of the consolidated income statement.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IncomeStatementTotals {
    pub revenue: ConsolidationTotal,
    pub expense: ConsolidationTotal,
    /// `revenue - expense` over `from..=to`.
    pub net_income: ConsolidationTotal,
}

/// Consolidated balance sheet as of `to`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConsolidatedBalanceSheet {
    pub rows: Vec<ConsolidationRow>,
    pub totals: BalanceSheetTotals,
}

/// Consolidated income statement over `from..=to`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConsolidatedIncomeStatement {
    pub rows: Vec<ConsolidationRow>,
    pub totals: IncomeStatementTotals,
}

/// Summary of owner-facing (`faces_owner`) balances across entities.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DueToOwnerSummary {
    /// Derived account number from the group's `faces_owner` accounts (`None`
    /// when no entity has an account tagged `faces_owner`).
    pub account_number: Option<String>,
    pub per_entity: BTreeMap<Uuid, Cents>,
    pub total_minor: Cents,
    pub note: String,
}

/// One side of an elimination or mismatch entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EliminationSide {
    pub entity_id: Uuid,
    pub account_id: Uuid,
    pub account_number: String,
    pub account_name: String,
    pub account_type: AccountType,
    pub amount_minor: Cents,
}

/// Lineage explaining why an intercompany pair was eliminated.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EliminationLineage {
    pub rule: String,
    pub invariant: String,
    pub as_of: NaiveDate,
    pub from: NaiveDate,
}

/// One eliminated intercompany pair on a statement.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IntercompanyElimination {
    pub statement: StatementKind,
    pub entities: [ConsolidationEntityRef; 2],
    pub amount_minor: Cents,
    pub sides: Vec<EliminationSide>,
    pub lineage: EliminationLineage,
}

/// One untied intercompany pair left un-eliminated in the columns.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IntercompanyMismatch {
    pub statement: StatementKind,
    pub entities: [ConsolidationEntityRef; 2],
    pub our_net_minor: Cents,
    pub their_net_minor: Cents,
    pub difference_minor: Cents,
    pub sides: Vec<EliminationSide>,
    pub note: String,
}

/// Complete consolidated (or combined) financial statements across entities.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConsolidationReport {
    pub status: ConsolidationStatus,
    pub from: NaiveDate,
    pub to: NaiveDate,
    pub basis: AccountingBasis,
    pub currency: String,
    pub entities: Vec<ConsolidationEntityRef>,
    pub balance_sheet: ConsolidatedBalanceSheet,
    pub income_statement: ConsolidatedIncomeStatement,
    pub due_to_owner: DueToOwnerSummary,
    pub eliminations: Vec<IntercompanyElimination>,
    pub mismatches: Vec<IntercompanyMismatch>,
}

fn account_type_rank(ty: AccountType) -> u8 {
    match ty {
        AccountType::Asset => 0,
        AccountType::Liability => 1,
        AccountType::Equity => 2,
        AccountType::Revenue => 3,
        AccountType::Expense => 4,
    }
}

/// Computes raw `debit - credit` per account for balance-sheet as-of `to`
/// using [`ledger::trial_balance`] (includes all entry types, excludes drafts).
fn closing_net_debits(entity: &ConsolidationEntityInput, to: NaiveDate) -> Result<HashMap<Uuid, Cents>, LedgerError> {
    let tb_accounts: Vec<TrialBalanceAccount> = entity
        .accounts
        .iter()
        .map(|a| TrialBalanceAccount {
            id: a.id,
            number: a.number.clone(),
            name: a.name.clone(),
            account_type: a.account_type,
            normal_balance: a.normal_balance,
            active: a.active,
        })
        .collect();
    let tb = ledger::trial_balance(&entity.balance_sheet_lines, &tb_accounts, to)?;
    let mut out = HashMap::with_capacity(tb.accounts.len());
    for row in tb.accounts {
        let net = row
            .debit_total
            .checked_sub(row.credit_total)
            .ok_or(LedgerError::AmountOverflow)?;
        out.insert(row.account_id, net);
    }
    Ok(out)
}

/// Computes raw `debit - credit` per revenue/expense account over `from..=to`
/// using VisiBooks' P&L inclusion rule (`from <= date <= to`, `status != Draft`,
/// `entry_type != Closing`).
fn income_range_net_debits(
    entity: &ConsolidationEntityInput,
    from: NaiveDate,
    to: NaiveDate,
) -> Result<HashMap<Uuid, Cents>, LedgerError> {
    let account_types: HashMap<Uuid, AccountType> = entity.accounts.iter().map(|a| (a.id, a.account_type)).collect();
    let mut totals: HashMap<Uuid, (Cents, Cents)> = HashMap::new();

    for (idx, line) in entity.income_lines.iter().enumerate() {
        if line.date < from
            || line.date > to
            || line.status == EntryStatus::Draft
            || line.entry_type == EntryType::Closing
        {
            continue;
        }
        if line.amount.is_zero() {
            return Err(LedgerError::ZeroAmount { line: idx });
        }
        if line.amount.is_negative() {
            return Err(LedgerError::NegativeAmount {
                line: idx,
                amount: line.amount,
            });
        }
        let acct_type = account_types
            .get(&line.account_id)
            .copied()
            .ok_or(LedgerError::UnknownAccount {
                account_id: line.account_id,
            })?;
        if !matches!(acct_type, AccountType::Revenue | AccountType::Expense) {
            continue;
        }
        let entry = totals.entry(line.account_id).or_insert((Cents::ZERO, Cents::ZERO));
        match line.side {
            Side::Debit => {
                entry.0 = entry.0.checked_add(line.amount).ok_or(LedgerError::AmountOverflow)?;
            }
            Side::Credit => {
                entry.1 = entry.1.checked_add(line.amount).ok_or(LedgerError::AmountOverflow)?;
            }
        }
    }

    let mut out = HashMap::with_capacity(totals.len());
    for (account_id, (debits, credits)) in totals {
        let net = debits.checked_sub(credits).ok_or(LedgerError::AmountOverflow)?;
        out.insert(account_id, net);
    }
    Ok(out)
}

/// Computes consolidated (or combined) balance sheet and income statement across
/// two or more entities sharing one base currency.
pub fn consolidate(
    entities: &[ConsolidationEntityInput],
    from: NaiveDate,
    to: NaiveDate,
    basis: AccountingBasis,
) -> Result<ConsolidationReport, ConsolidationError> {
    if entities.len() < 2 {
        return Err(ConsolidationError::TooFewCompanies { count: entities.len() });
    }
    if from > to {
        return Err(ConsolidationError::InvalidDateRange { from, to });
    }

    let mut seen_ids = BTreeSet::new();
    let mut currencies = BTreeSet::new();
    for entity in entities {
        if !seen_ids.insert(entity.id) {
            return Err(ConsolidationError::DuplicateCompany(entity.id));
        }
        currencies.insert(entity.base_currency.trim().to_ascii_uppercase());
    }
    if currencies.len() > 1 {
        return Err(ConsolidationError::MixedCurrencies(currencies.into_iter().collect()));
    }
    let currency = currencies.into_iter().next().unwrap_or_else(|| "USD".to_owned());

    let entity_ids: Vec<Uuid> = entities.iter().map(|e| e.id).collect();
    let entity_id_set: BTreeSet<Uuid> = entity_ids.iter().copied().collect();
    let entity_names: HashMap<Uuid, String> = entities.iter().map(|e| (e.id, e.name.clone())).collect();

    // Compute per-entity closing balances (balance sheet) and P&L range balances (income statement).
    let mut closing_by_entity: HashMap<Uuid, HashMap<Uuid, Cents>> = HashMap::with_capacity(entities.len());
    let mut income_by_entity: HashMap<Uuid, HashMap<Uuid, Cents>> = HashMap::with_capacity(entities.len());
    for entity in entities {
        closing_by_entity.insert(entity.id, closing_net_debits(entity, to)?);
        income_by_entity.insert(entity.id, income_range_net_debits(entity, from, to)?);
    }

    // Collect every unordered entity pair that has at least one tagged account facing the other.
    let mut pairs: BTreeSet<(Uuid, Uuid)> = BTreeSet::new();
    for entity in entities {
        for acct in &entity.accounts {
            if let Some(other_id) = acct.counterparty_company_id
                && entity_id_set.contains(&other_id)
                && other_id != entity.id
            {
                let pair = if entity.id < other_id {
                    (entity.id, other_id)
                } else {
                    (other_id, entity.id)
                };
                pairs.insert(pair);
            }
        }
    }

    let entity_by_id: HashMap<Uuid, &ConsolidationEntityInput> = entities.iter().map(|e| (e.id, e)).collect();

    let mut eliminations = Vec::new();
    let mut mismatches = Vec::new();

    for (a_id, b_id) in pairs {
        let entity_a = entity_by_id[&a_id];
        let entity_b = entity_by_id[&b_id];
        let pair_refs = [
            ConsolidationEntityRef {
                id: a_id,
                name: entity_names[&a_id].clone(),
            },
            ConsolidationEntityRef {
                id: b_id,
                name: entity_names[&b_id].clone(),
            },
        ];

        for statement in StatementKind::ALL {
            let mut a_side: Vec<TaggedAccountBalance> = entity_a
                .accounts
                .iter()
                .filter(|acct| {
                    acct.counterparty_company_id == Some(b_id)
                        && StatementKind::for_account_type(acct.account_type) == statement
                })
                .map(|acct| {
                    let net_debit = match statement {
                        StatementKind::BalanceSheet => {
                            closing_by_entity[&a_id].get(&acct.id).copied().unwrap_or(Cents::ZERO)
                        }
                        StatementKind::IncomeStatement => {
                            income_by_entity[&a_id].get(&acct.id).copied().unwrap_or(Cents::ZERO)
                        }
                    };
                    TaggedAccountBalance {
                        entity_id: a_id,
                        account_id: acct.id,
                        account_number: acct.number.clone(),
                        account_name: acct.name.clone(),
                        account_type: acct.account_type,
                        net_debit,
                    }
                })
                .collect();
            let mut b_side: Vec<TaggedAccountBalance> = entity_b
                .accounts
                .iter()
                .filter(|acct| {
                    acct.counterparty_company_id == Some(a_id)
                        && StatementKind::for_account_type(acct.account_type) == statement
                })
                .map(|acct| {
                    let net_debit = match statement {
                        StatementKind::BalanceSheet => {
                            closing_by_entity[&b_id].get(&acct.id).copied().unwrap_or(Cents::ZERO)
                        }
                        StatementKind::IncomeStatement => {
                            income_by_entity[&b_id].get(&acct.id).copied().unwrap_or(Cents::ZERO)
                        }
                    };
                    TaggedAccountBalance {
                        entity_id: b_id,
                        account_id: acct.id,
                        account_number: acct.number.clone(),
                        account_name: acct.name.clone(),
                        account_type: acct.account_type,
                        net_debit,
                    }
                })
                .collect();

            a_side.sort_by(|x, y| {
                x.account_number
                    .cmp(&y.account_number)
                    .then_with(|| x.account_id.cmp(&y.account_id))
            });
            b_side.sort_by(|x, y| {
                x.account_number
                    .cmp(&y.account_number)
                    .then_with(|| x.account_id.cmp(&y.account_id))
            });

            let build_sides = |a_list: &[TaggedAccountBalance],
                               b_list: &[TaggedAccountBalance]|
             -> Result<Vec<EliminationSide>, LedgerError> {
                let mut sides = Vec::with_capacity(a_list.len() + b_list.len());
                for acct in a_list.iter().chain(b_list.iter()) {
                    sides.push(EliminationSide {
                        entity_id: acct.entity_id,
                        account_id: acct.account_id,
                        account_number: acct.account_number.clone(),
                        account_name: acct.account_name.clone(),
                        account_type: acct.account_type,
                        amount_minor: section_signed_amount(acct.account_type, acct.net_debit)?,
                    });
                }
                Ok(sides)
            };

            match evaluate_intercompany_pair(&a_side, &b_side)? {
                PairOutcome::Empty | PairOutcome::TiedZero => {}
                PairOutcome::OneSided { difference, .. } if difference.is_zero() => {}
                PairOutcome::TiedNonZero { amount } => {
                    eliminations.push(IntercompanyElimination {
                        statement,
                        entities: pair_refs.clone(),
                        amount_minor: amount,
                        sides: build_sides(&a_side, &b_side)?,
                        lineage: EliminationLineage {
                            rule: ELIMINATION_RULE_TAGGED_PAIR.to_owned(),
                            invariant: CHECK_INTERCOMPANY_BALANCES_AGREE.to_owned(),
                            as_of: to,
                            from,
                        },
                    });
                }
                PairOutcome::Mismatch {
                    our_net,
                    their_net,
                    difference,
                }
                | PairOutcome::OneSided {
                    our_net,
                    their_net,
                    difference,
                } => {
                    mismatches.push(IntercompanyMismatch {
                        statement,
                        entities: pair_refs.clone(),
                        our_net_minor: our_net,
                        their_net_minor: their_net,
                        difference_minor: difference,
                        sides: build_sides(&a_side, &b_side)?,
                        note: MISMATCH_NOTE.to_owned(),
                    });
                }
            }
        }
    }

    // Build statement rows keyed by (account_number, account_type), excluding faces_owner accounts.
    let mut balance_rows =
        build_statement_rows(entities, &entity_ids, StatementKind::BalanceSheet, &closing_by_entity)?;
    let mut income_rows =
        build_statement_rows(entities, &entity_ids, StatementKind::IncomeStatement, &income_by_entity)?;

    // Apply eliminations BEFORE adding the dedicated "Due to owner" row so owner
    // rows can never be altered by intercompany eliminations.
    apply_eliminations(
        &mut balance_rows,
        eliminations
            .iter()
            .filter(|e| e.statement == StatementKind::BalanceSheet),
    )?;
    apply_eliminations(
        &mut income_rows,
        eliminations
            .iter()
            .filter(|e| e.statement == StatementKind::IncomeStatement),
    )?;

    // Drop rows with zero activity across every entity and zero elimination.
    retain_active_rows(&mut balance_rows);
    retain_active_rows(&mut income_rows);

    // Owner-facing accounts: never eliminated; summed into one "Due to owner"
    // liability row whose number comes from the faces_owner accounts themselves.
    let mut owner_numbers: BTreeSet<String> = BTreeSet::new();
    let mut due_to_owner_per_entity: BTreeMap<Uuid, Cents> = entity_ids.iter().map(|&id| (id, Cents::ZERO)).collect();
    let mut due_to_owner_total = Cents::ZERO;

    for entity in entities {
        let closing = &closing_by_entity[&entity.id];
        let mut entity_owner_sum = Cents::ZERO;
        for acct in entity.accounts.iter().filter(|a| a.faces_owner) {
            owner_numbers.insert(acct.number.clone());
            let net_debit = closing.get(&acct.id).copied().unwrap_or(Cents::ZERO);
            // Liability natural direction: credit - debit = -net_debit.
            let liability_signed = net_debit
                .0
                .checked_neg()
                .map(Cents)
                .ok_or(LedgerError::AmountOverflow)?;
            entity_owner_sum = entity_owner_sum
                .checked_add(liability_signed)
                .ok_or(LedgerError::AmountOverflow)?;
        }
        due_to_owner_per_entity.insert(entity.id, entity_owner_sum);
        due_to_owner_total = due_to_owner_total
            .checked_add(entity_owner_sum)
            .ok_or(LedgerError::AmountOverflow)?;
    }

    let owner_account_number = owner_numbers.into_iter().next();
    if let Some(ref owner_number) = owner_account_number {
        balance_rows.push(ConsolidationRow {
            number: owner_number.clone(),
            name: DUE_TO_OWNER_NAME.to_owned(),
            account_type: AccountType::Liability,
            per_entity: due_to_owner_per_entity.clone(),
            eliminations_minor: Cents::ZERO,
            consolidated_minor: due_to_owner_total,
        });
    }

    sort_rows(&mut balance_rows);
    sort_rows(&mut income_rows);

    let balance_sheet = build_balance_sheet(&entity_ids, balance_rows)?;
    let income_statement = build_income_statement(&entity_ids, income_rows)?;

    let status = if mismatches.is_empty() {
        ConsolidationStatus::Consolidated
    } else {
        ConsolidationStatus::Combined
    };

    Ok(ConsolidationReport {
        status,
        from,
        to,
        basis,
        currency,
        entities: entities
            .iter()
            .map(|e| ConsolidationEntityRef {
                id: e.id,
                name: e.name.clone(),
            })
            .collect(),
        balance_sheet,
        income_statement,
        due_to_owner: DueToOwnerSummary {
            account_number: owner_account_number,
            per_entity: due_to_owner_per_entity,
            total_minor: due_to_owner_total,
            note: DUE_TO_OWNER_NOTE.to_owned(),
        },
        eliminations,
        mismatches,
    })
}

fn build_statement_rows(
    entities: &[ConsolidationEntityInput],
    entity_ids: &[Uuid],
    statement: StatementKind,
    balances_by_entity: &HashMap<Uuid, HashMap<Uuid, Cents>>,
) -> Result<Vec<ConsolidationRow>, LedgerError> {
    // Keyed by (account_number, account_type_rank) for deterministic iteration.
    let mut rows: BTreeMap<(String, u8), ConsolidationRow> = BTreeMap::new();

    for entity in entities {
        let entity_balances = &balances_by_entity[&entity.id];
        for acct in &entity.accounts {
            if acct.faces_owner || StatementKind::for_account_type(acct.account_type) != statement {
                continue;
            }
            let key = (acct.number.clone(), account_type_rank(acct.account_type));
            let row = rows.entry(key).or_insert_with(|| ConsolidationRow {
                number: acct.number.clone(),
                name: acct.name.clone(),
                account_type: acct.account_type,
                per_entity: entity_ids.iter().map(|&id| (id, Cents::ZERO)).collect(),
                eliminations_minor: Cents::ZERO,
                consolidated_minor: Cents::ZERO,
            });
            let net_debit = entity_balances.get(&acct.id).copied().unwrap_or(Cents::ZERO);
            let signed = section_signed_amount(acct.account_type, net_debit)?;
            let slot = row.per_entity.entry(entity.id).or_insert(Cents::ZERO);
            *slot = slot.checked_add(signed).ok_or(LedgerError::AmountOverflow)?;
        }
    }

    Ok(rows.into_values().collect())
}

fn apply_eliminations<'a>(
    rows: &mut [ConsolidationRow],
    eliminations: impl Iterator<Item = &'a IntercompanyElimination>,
) -> Result<(), LedgerError> {
    for elim in eliminations {
        for side in &elim.sides {
            if let Some(row) = rows
                .iter_mut()
                .find(|r| r.number == side.account_number && r.account_type == side.account_type)
            {
                row.eliminations_minor = row
                    .eliminations_minor
                    .checked_sub(side.amount_minor)
                    .ok_or(LedgerError::AmountOverflow)?;
            }
        }
    }

    for row in rows.iter_mut() {
        let mut sum = Cents::ZERO;
        for &val in row.per_entity.values() {
            sum = sum.checked_add(val).ok_or(LedgerError::AmountOverflow)?;
        }
        row.consolidated_minor = sum
            .checked_add(row.eliminations_minor)
            .ok_or(LedgerError::AmountOverflow)?;
    }

    Ok(())
}

fn retain_active_rows(rows: &mut Vec<ConsolidationRow>) {
    rows.retain(|r| !r.eliminations_minor.is_zero() || r.per_entity.values().any(|v| !v.is_zero()));
}

fn sort_rows(rows: &mut [ConsolidationRow]) {
    rows.sort_by(|a, b| {
        a.number
            .cmp(&b.number)
            .then_with(|| account_type_rank(a.account_type).cmp(&account_type_rank(b.account_type)))
            .then_with(|| a.name.cmp(&b.name))
    });
}

fn build_balance_sheet(
    entity_ids: &[Uuid],
    rows: Vec<ConsolidationRow>,
) -> Result<ConsolidatedBalanceSheet, LedgerError> {
    let assets: Vec<&ConsolidationRow> = rows.iter().filter(|r| r.account_type == AccountType::Asset).collect();
    let liabilities: Vec<&ConsolidationRow> = rows
        .iter()
        .filter(|r| r.account_type == AccountType::Liability)
        .collect();
    let equity: Vec<&ConsolidationRow> = rows.iter().filter(|r| r.account_type == AccountType::Equity).collect();

    let asset = ConsolidationTotal::sum_rows(entity_ids, &assets)?;
    let liability = ConsolidationTotal::sum_rows(entity_ids, &liabilities)?;
    let eq = ConsolidationTotal::sum_rows(entity_ids, &equity)?;
    let earnings = ConsolidationTotal::combine(entity_ids, &[&asset], &[&liability, &eq])?;

    Ok(ConsolidatedBalanceSheet {
        rows,
        totals: BalanceSheetTotals {
            asset,
            liability,
            equity: eq,
            earnings,
        },
    })
}

fn build_income_statement(
    entity_ids: &[Uuid],
    rows: Vec<ConsolidationRow>,
) -> Result<ConsolidatedIncomeStatement, LedgerError> {
    let revenue_rows: Vec<&ConsolidationRow> = rows.iter().filter(|r| r.account_type == AccountType::Revenue).collect();
    let expense_rows: Vec<&ConsolidationRow> = rows.iter().filter(|r| r.account_type == AccountType::Expense).collect();

    let revenue = ConsolidationTotal::sum_rows(entity_ids, &revenue_rows)?;
    let expense = ConsolidationTotal::sum_rows(entity_ids, &expense_rows)?;
    let net_income = ConsolidationTotal::combine(entity_ids, &[&revenue], &[&expense])?;

    Ok(ConsolidatedIncomeStatement {
        rows,
        totals: IncomeStatementTotals {
            revenue,
            expense,
            net_income,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn id(n: u128) -> Uuid {
        Uuid::from_u128(n)
    }

    fn d(y: i32, m: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, day).unwrap()
    }

    fn tagged(
        entity: u128,
        acct: u128,
        number: &str,
        name: &str,
        ty: AccountType,
        net_debit: i64,
    ) -> TaggedAccountBalance {
        TaggedAccountBalance {
            entity_id: id(entity),
            account_id: id(acct),
            account_number: number.to_owned(),
            account_name: name.to_owned(),
            account_type: ty,
            net_debit: Cents(net_debit),
        }
    }

    fn acct(
        aid: u128,
        number: &str,
        name: &str,
        account_type: AccountType,
        counterparty: Option<u128>,
        faces_owner: bool,
    ) -> ConsolidationAccount {
        ConsolidationAccount {
            id: id(aid),
            number: number.to_owned(),
            name: name.to_owned(),
            account_type,
            normal_balance: account_type.default_normal_balance(),
            active: true,
            counterparty_company_id: counterparty.map(id),
            faces_owner,
        }
    }

    fn line(account_id: u128, side: Side, amount: i64, date: NaiveDate, entry_type: EntryType) -> PostedLine {
        PostedLine {
            account_id: id(account_id),
            side,
            amount: Cents(amount),
            date,
            status: EntryStatus::Posted,
            entry_type,
        }
    }

    #[test]
    fn evaluate_intercompany_pair_table_driven() {
        struct Case {
            name: &'static str,
            ours: Vec<TaggedAccountBalance>,
            theirs: Vec<TaggedAccountBalance>,
            expected: PairOutcome,
        }

        let cases = vec![
            Case {
                name: "both sides empty",
                ours: vec![],
                theirs: vec![],
                expected: PairOutcome::Empty,
            },
            Case {
                name: "one-sided tag at zero balance",
                ours: vec![tagged(1, 10, "1300", "Due from Southwind", AccountType::Asset, 0)],
                theirs: vec![],
                expected: PairOutcome::OneSided {
                    our_net: Cents::ZERO,
                    their_net: Cents::ZERO,
                    difference: Cents::ZERO,
                },
            },
            Case {
                name: "one-sided tag with non-zero balance",
                ours: vec![tagged(1, 10, "1300", "Due from Southwind", AccountType::Asset, 15_000)],
                theirs: vec![],
                expected: PairOutcome::OneSided {
                    our_net: Cents(15_000),
                    their_net: Cents::ZERO,
                    difference: Cents(15_000),
                },
            },
            Case {
                name: "tied at zero",
                ours: vec![tagged(1, 10, "1300", "Due from Southwind", AccountType::Asset, 0)],
                theirs: vec![tagged(2, 20, "2410", "Due to Northwind", AccountType::Liability, 0)],
                expected: PairOutcome::TiedZero,
            },
            Case {
                name: "tied non-zero balance sheet pair",
                ours: vec![tagged(1, 10, "1300", "Due from Southwind", AccountType::Asset, 25_000)],
                theirs: vec![tagged(
                    2,
                    20,
                    "2410",
                    "Due to Northwind",
                    AccountType::Liability,
                    -25_000,
                )],
                expected: PairOutcome::TiedNonZero { amount: Cents(25_000) },
            },
            Case {
                name: "tied non-zero income statement pair (revenue credit vs expense debit)",
                ours: vec![tagged(1, 11, "4100", "Mgmt Fee Revenue", AccountType::Revenue, -15_000)],
                theirs: vec![tagged(2, 21, "6400", "Mgmt Fee Expense", AccountType::Expense, 15_000)],
                expected: PairOutcome::TiedNonZero { amount: Cents(15_000) },
            },
            Case {
                name: "tied across multiple accounts on one side",
                ours: vec![
                    tagged(1, 10, "1300", "Due from Southwind - Ops", AccountType::Asset, 10_000),
                    tagged(1, 12, "1310", "Due from Southwind - Loan", AccountType::Asset, 5_000),
                ],
                theirs: vec![tagged(
                    2,
                    20,
                    "2410",
                    "Due to Northwind",
                    AccountType::Liability,
                    -15_000,
                )],
                expected: PairOutcome::TiedNonZero { amount: Cents(15_000) },
            },
            Case {
                name: "mismatch where our debit exceeds their credit",
                ours: vec![tagged(1, 10, "1300", "Due from Southwind", AccountType::Asset, 25_000)],
                theirs: vec![tagged(
                    2,
                    20,
                    "2410",
                    "Due to Northwind",
                    AccountType::Liability,
                    -20_000,
                )],
                expected: PairOutcome::Mismatch {
                    our_net: Cents(25_000),
                    their_net: Cents(-20_000),
                    difference: Cents(5_000),
                },
            },
            Case {
                name: "mismatch where both sides booked debit",
                ours: vec![tagged(1, 10, "1300", "Due from Southwind", AccountType::Asset, 10_000)],
                theirs: vec![tagged(2, 20, "1300", "Due from Northwind", AccountType::Asset, 10_000)],
                expected: PairOutcome::Mismatch {
                    our_net: Cents(10_000),
                    their_net: Cents(10_000),
                    difference: Cents(20_000),
                },
            },
        ];

        for case in cases {
            let actual = evaluate_intercompany_pair(&case.ours, &case.theirs).unwrap();
            assert_eq!(actual, case.expected, "case failed: {}", case.name);
        }
    }

    #[test]
    fn intercompany_invariant_table_driven() {
        // 1. Tied pair passes.
        let tied = vec![IntercompanyCounterpartyInput {
            counterparty_id: id(2),
            counterparty_name: "Southwind LLC".into(),
            our_accounts: vec![tagged(1, 10, "1300", "Due from Southwind", AccountType::Asset, 25_000)],
            their_accounts: vec![tagged(
                2,
                20,
                "2410",
                "Due to Northwind",
                AccountType::Liability,
                -25_000,
            )],
        }];
        assert_eq!(
            check_intercompany_balances_agree("Northwind LLC", &tied).unwrap(),
            CheckOutcome::Passed
        );

        // 2. Mismatch emits critical failure with both sides and signed difference.
        let mismatched = vec![IntercompanyCounterpartyInput {
            counterparty_id: id(2),
            counterparty_name: "Southwind LLC".into(),
            our_accounts: vec![tagged(1, 10, "1300", "Due from Southwind", AccountType::Asset, 25_000)],
            their_accounts: vec![tagged(
                2,
                20,
                "2410",
                "Due to Northwind",
                AccountType::Liability,
                -20_000,
            )],
        }];
        let CheckOutcome::Failed(failures) = check_intercompany_balances_agree("Northwind LLC", &mismatched).unwrap()
        else {
            panic!("expected critical failure");
        };
        assert_eq!(failures.len(), 1);
        assert_eq!(failures[0].severity, Severity::Critical);
        assert_eq!(failures[0].evidence["our_net_minor"], 25_000);
        assert_eq!(failures[0].evidence["their_net_minor"], -20_000);
        assert_eq!(failures[0].evidence["difference_minor"], 5_000);
        assert_eq!(failures[0].evidence["counterparty"]["name"], "Southwind LLC");

        // 3. One-sided tag emits warning.
        let one_sided = vec![IntercompanyCounterpartyInput {
            counterparty_id: id(2),
            counterparty_name: "Southwind LLC".into(),
            our_accounts: vec![tagged(1, 10, "1300", "Due from Southwind", AccountType::Asset, 0)],
            their_accounts: vec![],
        }];
        let CheckOutcome::Failed(warn_failures) =
            check_intercompany_balances_agree("Northwind LLC", &one_sided).unwrap()
        else {
            panic!("expected warning failure");
        };
        assert_eq!(warn_failures.len(), 1);
        assert_eq!(warn_failures[0].severity, Severity::Warning);
        assert!(
            warn_failures[0]
                .summary
                .contains("nothing on Southwind LLC faces Northwind LLC")
        );

        // 4. Simultaneous BS + P&L mismatch (where BS +150/-120 and P&L -150/+120
        //    would sum to 0 if lumped together) is caught on BOTH statements!
        let dual_mismatch = vec![IntercompanyCounterpartyInput {
            counterparty_id: id(2),
            counterparty_name: "Southwind LLC".into(),
            our_accounts: vec![
                tagged(1, 10, "1300", "Due from Southwind", AccountType::Asset, 15_000),
                tagged(1, 11, "4100", "Mgmt Fee Revenue", AccountType::Revenue, -15_000),
            ],
            their_accounts: vec![
                tagged(2, 20, "2410", "Due to Northwind", AccountType::Liability, -12_000),
                tagged(2, 21, "6400", "Mgmt Fee Expense", AccountType::Expense, 12_000),
            ],
        }];
        let CheckOutcome::Failed(dual_failures) =
            check_intercompany_balances_agree("Northwind LLC", &dual_mismatch).unwrap()
        else {
            panic!("expected critical failures on both BS and IS");
        };
        assert_eq!(dual_failures.len(), 2);
        assert_eq!(dual_failures[0].evidence["statement"], "balance_sheet");
        assert_eq!(dual_failures[0].evidence["difference_minor"], 3_000);
        assert_eq!(dual_failures[1].evidence["statement"], "income_statement");
        assert_eq!(dual_failures[1].evidence["difference_minor"], -3_000);
    }

    #[test]
    fn consolidates_tied_pairs_keeps_owner_row_and_foots() {
        let a_id = 1u128;
        let b_id = 2u128;

        let a_lines = vec![
            // Outside revenue $1,000
            line(101, Side::Debit, 100_000, d(2026, 3, 10), EntryType::Standard),
            line(102, Side::Credit, 100_000, d(2026, 3, 10), EntryType::Standard),
            // Intercompany fee $150 unpaid
            line(103, Side::Debit, 15_000, d(2026, 3, 10), EntryType::Standard),
            line(104, Side::Credit, 15_000, d(2026, 3, 10), EntryType::Standard),
        ];
        let b_lines = vec![
            // Outside rent $400
            line(202, Side::Debit, 40_000, d(2026, 3, 10), EntryType::Standard),
            line(201, Side::Credit, 40_000, d(2026, 3, 10), EntryType::Standard),
            // Intercompany fee $150 unpaid
            line(204, Side::Debit, 15_000, d(2026, 3, 10), EntryType::Standard),
            line(203, Side::Credit, 15_000, d(2026, 3, 10), EntryType::Standard),
            // Owner fronted $50 of rent for B
            line(202, Side::Debit, 5_000, d(2026, 3, 10), EntryType::Standard),
            line(205, Side::Credit, 5_000, d(2026, 3, 10), EntryType::Standard),
        ];

        let entities = vec![
            ConsolidationEntityInput {
                id: id(a_id),
                name: "Northwind LLC".into(),
                base_currency: "USD".into(),
                accounts: vec![
                    acct(101, "1010", "Checking", AccountType::Asset, None, false),
                    acct(102, "4000", "Revenue", AccountType::Revenue, None, false),
                    acct(103, "1300", "Due from Southwind", AccountType::Asset, Some(b_id), false),
                    acct(
                        104,
                        "4100",
                        "Mgmt fees from Southwind",
                        AccountType::Revenue,
                        Some(b_id),
                        false,
                    ),
                    acct(
                        105,
                        "2450",
                        "Due To / Due From Owner",
                        AccountType::Liability,
                        None,
                        true,
                    ),
                ],
                balance_sheet_lines: a_lines.clone(),
                income_lines: a_lines,
            },
            ConsolidationEntityInput {
                id: id(b_id),
                name: "Southwind LLC".into(),
                base_currency: "USD".into(),
                accounts: vec![
                    acct(201, "1010", "Checking", AccountType::Asset, None, false),
                    acct(202, "6100", "Rent", AccountType::Expense, None, false),
                    acct(
                        203,
                        "2410",
                        "Due to Northwind",
                        AccountType::Liability,
                        Some(a_id),
                        false,
                    ),
                    acct(
                        204,
                        "6400",
                        "Mgmt fees to Northwind",
                        AccountType::Expense,
                        Some(a_id),
                        false,
                    ),
                    acct(
                        205,
                        "2450",
                        "Due To / Due From Owner",
                        AccountType::Liability,
                        None,
                        true,
                    ),
                ],
                balance_sheet_lines: b_lines.clone(),
                income_lines: b_lines,
            },
        ];

        let r = consolidate(&entities, d(2026, 3, 1), d(2026, 3, 31), AccountingBasis::Accrual).unwrap();
        assert_eq!(r.status, ConsolidationStatus::Consolidated);
        assert!(r.mismatches.is_empty());
        assert_eq!(r.currency, "USD");

        let is_row = |num: &str| r.income_statement.rows.iter().find(|row| row.number == num).unwrap();
        let bs_row = |num: &str| r.balance_sheet.rows.iter().find(|row| row.number == num).unwrap();

        assert_eq!(is_row("4000").consolidated_minor, Cents(100_000));
        assert_eq!(is_row("6100").consolidated_minor, Cents(45_000));
        assert_eq!(is_row("4100").per_entity[&id(a_id)], Cents(15_000));
        assert_eq!(is_row("4100").eliminations_minor, Cents(-15_000));
        assert_eq!(is_row("4100").consolidated_minor, Cents::ZERO);
        assert_eq!(is_row("6400").consolidated_minor, Cents::ZERO);

        assert_eq!(bs_row("1300").consolidated_minor, Cents::ZERO);
        assert_eq!(bs_row("2410").consolidated_minor, Cents::ZERO);
        assert_eq!(bs_row("1010").consolidated_minor, Cents(60_000));

        // Owner row uses number derived from the accounts ("2450"), never hard-coded "2400".
        let owner_row = bs_row("2450");
        assert_eq!(owner_row.name, DUE_TO_OWNER_NAME);
        assert_eq!(owner_row.account_type, AccountType::Liability);
        assert_eq!(owner_row.eliminations_minor, Cents::ZERO);
        assert_eq!(owner_row.consolidated_minor, Cents(5_000));
        assert_eq!(r.due_to_owner.account_number.as_deref(), Some("2450"));
        assert_eq!(r.due_to_owner.total_minor, Cents(5_000));

        // Balance sheet earnings and income statement net income both equal $550.
        assert_eq!(r.balance_sheet.totals.earnings.consolidated_minor, Cents(55_000));
        assert_eq!(r.income_statement.totals.net_income.consolidated_minor, Cents(55_000));
        assert_eq!(r.income_statement.totals.net_income.eliminations_minor, Cents::ZERO);
        assert_eq!(
            r.income_statement.totals.net_income.per_entity[&id(a_id)],
            Cents(115_000)
        );
        assert_eq!(
            r.income_statement.totals.net_income.per_entity[&id(b_id)],
            Cents(-60_000)
        );

        // Eliminations carry lineage.
        assert_eq!(r.eliminations.len(), 2);
        let bs_elim = r
            .eliminations
            .iter()
            .find(|e| e.statement == StatementKind::BalanceSheet)
            .unwrap();
        assert_eq!(bs_elim.amount_minor, Cents(15_000));
        assert_eq!(bs_elim.lineage.rule, ELIMINATION_RULE_TAGGED_PAIR);
        assert_eq!(bs_elim.lineage.invariant, CHECK_INTERCOMPANY_BALANCES_AGREE);
    }

    #[test]
    fn closing_entry_inside_range_does_not_zero_consolidated_income() {
        let a_id = 1u128;
        let b_id = 2u128;

        let a_lines = vec![
            // Revenue $1,000 on Dec 15
            line(101, Side::Debit, 100_000, d(2026, 12, 15), EntryType::Standard),
            line(102, Side::Credit, 100_000, d(2026, 12, 15), EntryType::Standard),
            // Year-end closing entry on Dec 31 closing Revenue to Retained Earnings
            line(102, Side::Debit, 100_000, d(2026, 12, 31), EntryType::Closing),
            line(103, Side::Credit, 100_000, d(2026, 12, 31), EntryType::Closing),
        ];

        let entities = vec![
            ConsolidationEntityInput {
                id: id(a_id),
                name: "Northwind LLC".into(),
                base_currency: "USD".into(),
                accounts: vec![
                    acct(101, "1010", "Checking", AccountType::Asset, None, false),
                    acct(102, "4000", "Revenue", AccountType::Revenue, None, false),
                    acct(103, "3100", "Retained Earnings", AccountType::Equity, None, false),
                ],
                balance_sheet_lines: a_lines.clone(),
                income_lines: a_lines,
            },
            ConsolidationEntityInput {
                id: id(b_id),
                name: "Southwind LLC".into(),
                base_currency: "USD".into(),
                accounts: vec![acct(201, "1010", "Checking", AccountType::Asset, None, false)],
                balance_sheet_lines: vec![],
                income_lines: vec![],
            },
        ];

        let r = consolidate(&entities, d(2026, 1, 1), d(2026, 12, 31), AccountingBasis::Accrual).unwrap();
        // Income statement excludes the closing entry -> Revenue stays $1,000!
        assert_eq!(r.income_statement.totals.revenue.consolidated_minor, Cents(100_000));
        assert_eq!(r.income_statement.totals.net_income.consolidated_minor, Cents(100_000));
        // Balance sheet includes the closing entry -> Assets = Equity = $1,000, unclosed earnings = 0!
        assert_eq!(r.balance_sheet.totals.asset.consolidated_minor, Cents(100_000));
        assert_eq!(r.balance_sheet.totals.equity.consolidated_minor, Cents(100_000));
        assert_eq!(r.balance_sheet.totals.earnings.consolidated_minor, Cents::ZERO);
        // No faces_owner accounts exist -> no synthetic "2400" row fabricated.
        assert_eq!(r.due_to_owner.account_number, None);
        assert!(r.balance_sheet.rows.iter().all(|row| row.name != DUE_TO_OWNER_NAME));
    }

    #[test]
    fn refuses_fewer_than_two_duplicate_mixed_currency_and_bad_range() {
        let a = ConsolidationEntityInput {
            id: id(1),
            name: "Northwind LLC".into(),
            base_currency: "USD".into(),
            accounts: vec![],
            balance_sheet_lines: vec![],
            income_lines: vec![],
        };
        let b_cad = ConsolidationEntityInput {
            id: id(2),
            name: "Maple Creek Inc".into(),
            base_currency: "CAD".into(),
            accounts: vec![],
            balance_sheet_lines: vec![],
            income_lines: vec![],
        };
        let b_usd = ConsolidationEntityInput {
            id: id(2),
            name: "Southwind LLC".into(),
            base_currency: "usd".into(),
            accounts: vec![],
            balance_sheet_lines: vec![],
            income_lines: vec![],
        };

        assert_eq!(
            consolidate(
                std::slice::from_ref(&a),
                d(2026, 1, 1),
                d(2026, 3, 31),
                AccountingBasis::Accrual
            )
            .unwrap_err(),
            ConsolidationError::TooFewCompanies { count: 1 }
        );
        assert_eq!(
            consolidate(
                &[a.clone(), a.clone()],
                d(2026, 1, 1),
                d(2026, 3, 31),
                AccountingBasis::Accrual
            )
            .unwrap_err(),
            ConsolidationError::DuplicateCompany(id(1))
        );
        assert_eq!(
            consolidate(
                &[a.clone(), b_cad],
                d(2026, 1, 1),
                d(2026, 3, 31),
                AccountingBasis::Accrual
            )
            .unwrap_err(),
            ConsolidationError::MixedCurrencies(vec!["CAD".into(), "USD".into()])
        );
        assert_eq!(
            consolidate(
                &[a.clone(), b_usd.clone()],
                d(2026, 4, 1),
                d(2026, 3, 31),
                AccountingBasis::Accrual
            )
            .unwrap_err(),
            ConsolidationError::InvalidDateRange {
                from: d(2026, 4, 1),
                to: d(2026, 3, 31)
            }
        );
        // Case-insensitive currency match succeeds.
        let ok = consolidate(&[a, b_usd], d(2026, 1, 1), d(2026, 3, 31), AccountingBasis::Accrual).unwrap();
        assert_eq!(ok.currency, "USD");
    }

    proptest! {
        /// For any balanced intercompany fee (A due-from/revenue == B expense/due-to)
        /// plus arbitrary outside revenue/expense and owner funding, consolidated
        /// net income equals outside revenue minus outside expense, eliminations
        /// net to zero on both statements, and balance sheet earnings equals
        /// consolidated net income.
        #[test]
        fn tied_intercompany_eliminations_preserve_accounting_identity(
            outside_rev in 1i64..10_000_000,
            outside_exp in 1i64..10_000_000,
            ic_fee in 1i64..10_000_000,
            owner_funded in 1i64..10_000_000,
        ) {
            let a_id = 1u128;
            let b_id = 2u128;
            let dt = d(2026, 3, 15);
            let a_lines = vec![
                line(101, Side::Debit, outside_rev, dt, EntryType::Standard),
                line(102, Side::Credit, outside_rev, dt, EntryType::Standard),
                line(103, Side::Debit, ic_fee, dt, EntryType::Standard),
                line(104, Side::Credit, ic_fee, dt, EntryType::Standard),
            ];
            let b_lines = vec![
                line(202, Side::Debit, outside_exp, dt, EntryType::Standard),
                line(201, Side::Credit, outside_exp, dt, EntryType::Standard),
                line(204, Side::Debit, ic_fee, dt, EntryType::Standard),
                line(203, Side::Credit, ic_fee, dt, EntryType::Standard),
                line(202, Side::Debit, owner_funded, dt, EntryType::Standard),
                line(205, Side::Credit, owner_funded, dt, EntryType::Standard),
            ];
            let entities = vec![
                ConsolidationEntityInput {
                    id: id(a_id),
                    name: "Alpha Co".into(),
                    base_currency: "USD".into(),
                    accounts: vec![
                        acct(101, "1010", "Bank", AccountType::Asset, None, false),
                        acct(102, "4000", "Sales", AccountType::Revenue, None, false),
                        acct(103, "1300", "Due from Beta", AccountType::Asset, Some(b_id), false),
                        acct(104, "4100", "IC Fee Rev", AccountType::Revenue, Some(b_id), false),
                        acct(105, "2400", "Due to Owner", AccountType::Liability, None, true),
                    ],
                    balance_sheet_lines: a_lines.clone(),
                    income_lines: a_lines,
                },
                ConsolidationEntityInput {
                    id: id(b_id),
                    name: "Beta Co".into(),
                    base_currency: "USD".into(),
                    accounts: vec![
                        acct(201, "1010", "Bank", AccountType::Asset, None, false),
                        acct(202, "6100", "Rent", AccountType::Expense, None, false),
                        acct(203, "2410", "Due to Alpha", AccountType::Liability, Some(a_id), false),
                        acct(204, "6400", "IC Fee Exp", AccountType::Expense, Some(a_id), false),
                        acct(205, "2400", "Due to Owner", AccountType::Liability, None, true),
                    ],
                    balance_sheet_lines: b_lines.clone(),
                    income_lines: b_lines,
                },
            ];

            let r = consolidate(&entities, d(2026, 3, 1), d(2026, 3, 31), AccountingBasis::Accrual).unwrap();
            let expected_net_income = Cents(outside_rev - outside_exp - owner_funded);

            prop_assert_eq!(r.status, ConsolidationStatus::Consolidated);
            prop_assert!(r.mismatches.is_empty());
            prop_assert_eq!(r.eliminations.len(), 2);
            prop_assert_eq!(r.income_statement.totals.net_income.eliminations_minor, Cents::ZERO);
            prop_assert_eq!(r.balance_sheet.totals.earnings.eliminations_minor, Cents::ZERO);
            prop_assert_eq!(r.income_statement.totals.net_income.consolidated_minor, expected_net_income);
            prop_assert_eq!(r.balance_sheet.totals.earnings.consolidated_minor, expected_net_income);
            prop_assert_eq!(r.due_to_owner.total_minor, Cents(owner_funded));
        }
    }
}
