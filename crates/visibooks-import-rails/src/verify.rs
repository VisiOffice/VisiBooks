//! Cutover verification (`verify-import`): compares one imported company in
//! VisiBooks against the legacy Rails snapshot to the cent.
//!
//! Reads both the Rails database and the VisiBooks database inside
//! `SET TRANSACTION READ ONLY` transactions. Computes the Rails side directly
//! from the Rails snapshot rows using both the legacy Rails reporting rules
//! (issues #28 and #31) and the VisiBooks rebuild rules, and computes the Rust
//! side using the real domain and store report functions
//! ([`visibooks_store::reports::posted_lines_as_of`],
//! [`visibooks_domain::ledger::trial_balance`],
//! [`visibooks_store::reports::posted_account_totals_before`],
//! [`visibooks_store::reports::posted_detail_lines_in_range`], and
//! [`visibooks_domain::general_ledger::account_general_ledger`]).
//!
//! Every difference between legacy Rails and VisiBooks is classified by
//! recomputation (never guessed):
//! - [`DifferenceClassification::Explained`] when recomputing Rails under the
//!   documented rebuild rule(s) matches VisiBooks to the cent.
//! - [`DifferenceClassification::Unexplained`] otherwise.
//!
//! Verification passes iff there are zero unexplained differences.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::ffi::OsString;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use anyhow::Context;
use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use sqlx::Row;
use sqlx::postgres::{PgPool, PgPoolOptions};
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::account::{AccountType, NormalBalance};
use visibooks_domain::ar_aging::{
    self, AgingBucket, AgingDateBasis, ArAgingCurrencyTotals, ArAgingInput, ArAgingInvoice, ArAgingPayment,
    ArAgingPaymentApplication, ArControlTieOut,
};
use visibooks_domain::general_ledger;
use visibooks_domain::invoice::{self, InvoiceStatus};
use visibooks_domain::ledger::{self, TrialBalanceAccount};
use visibooks_domain::payment::{ApplicationStatus, PaymentStatus};
use visibooks_store::ar_aging::{self as store_ar_aging, ArAgingQueryFilter};
use visibooks_store::reports::{self, RangeLineFilter};
use visibooks_store::{Store, Tx, accounts, import, periods};

use crate::company::RAILS_TABLE_TEAMS;
use crate::importers::accounts::RAILS_TABLE_ACCOUNTS;
use crate::importers::contacts::RAILS_TABLE_CONTACTS;
use crate::importers::invoices::RAILS_TABLE_INVOICES;
use crate::importers::journal_entries::{RAILS_TABLE_JOURNAL_ENTRIES, RAILS_TABLE_JOURNAL_LINES};
use crate::importers::payments::{RAILS_TABLE_PAYMENT_APPLICATIONS, RAILS_TABLE_PAYMENTS};
use crate::importers::periods::RAILS_TABLE_PERIODS;
use crate::{RAILS_OWNER_TYPE_TEAM, open_rails_read_only_tx};

pub const VERIFY_REPORT_SCHEMA_VERSION: u32 = 1;

const RAILS_STATUS_POSTED: i32 = 1;
const RAILS_STATUS_REVERSED: i32 = 2;
const RAILS_ENTRY_TYPE_REVERSING: i32 = 3;

/// Configuration for one company cutover verification run.
#[derive(Debug, Clone)]
pub struct VerifyOptions {
    pub rails_url: String,
    pub target_url: String,
    pub rails_company_id: i64,
    /// Optional Postgres schema holding the Rails tables (e.g. `"rails"` in tests).
    pub rails_schema: Option<String>,
    /// Clock timestamp recorded in the verification report.
    pub now: DateTime<Utc>,
}

/// Whether a difference between Rails legacy output and VisiBooks output is
/// accounted for by a documented rebuild rule.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DifferenceClassification {
    Explained,
    Unexplained,
}

/// Known, intentional reporting rule differences between legacy Rails and the
/// VisiBooks Rust rebuild.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum ExplanationRule {
    /// VisiBooks includes posted and reversed entries of every entry type
    /// (including reversing entries), each on its own `entry_date`, whereas
    /// Rails excluded reversed originals and reversing entries from the Trial
    /// Balance and default General Ledger.
    ReversalsOnOwnDate,
    /// VisiBooks retains inactive accounts with historical activity on the
    /// Trial Balance so totals always tie to the ledger, whereas Rails dropped
    /// inactive accounts.
    InactiveAccountsRetained,
    /// VisiBooks computes AR aging as of the verification date from posted
    /// invoices and active payment applications dated `<= as_of` and shows
    /// unapplied confirmed payments separately, whereas legacy Rails read
    /// current `balance_due_cents` and omitted unapplied payments.
    ArAgingAsOfAndUnapplied,
}

impl ExplanationRule {
    pub fn as_str(self) -> &'static str {
        match self {
            ExplanationRule::ReversalsOnOwnDate => "reversals_on_own_date",
            ExplanationRule::InactiveAccountsRetained => "inactive_accounts_retained",
            ExplanationRule::ArAgingAsOfAndUnapplied => "ar_aging_as_of_and_unapplied",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            ExplanationRule::ReversalsOnOwnDate => {
                "VisiBooks counts reversed originals and reversing entries on their own dates (Rails excluded both)"
            }
            ExplanationRule::InactiveAccountsRetained => {
                "VisiBooks retains inactive accounts with historical activity on the Trial Balance (Rails dropped them)"
            }
            ExplanationRule::ArAgingAsOfAndUnapplied => {
                "VisiBooks computes as-of AR aging from invoices and active applications dated <= as_of and separates unapplied payments (Rails used current balance_due_cents and omitted unapplied payments)"
            }
        }
    }
}

/// Complete verification report comparing one imported company against Rails.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct VerifyReport {
    pub schema_version: u32,
    pub verified_at: DateTime<Utc>,
    pub rails_company_id: i64,
    pub rails_company_name: String,
    pub company_id: Uuid,
    pub company_name: String,
    /// `true` iff `summary.unexplained_differences == 0`.
    pub passed: bool,
    pub summary: VerifySummary,
    /// Structural or metadata mismatches in period/account mappings (always unexplained).
    pub mapping_differences: Vec<MappingDifference>,
    /// Per-period Trial Balance and General Ledger verification results.
    pub periods: Vec<PeriodVerification>,
    /// AR aging verification as of `verified_at` via the single domain function.
    pub ar_aging: ArAgingVerification,
    /// Cutover areas required before final launch that are not built yet.
    pub not_checked: Vec<NotCheckedItem>,
}

/// High-level counts across the verification run.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct VerifySummary {
    pub periods_checked: usize,
    pub accounts_checked: usize,
    pub trial_balance_rows_checked: usize,
    pub general_ledger_checks: usize,
    pub ar_aging_currencies_checked: usize,
    pub exact_matches: usize,
    pub explained_differences: usize,
    pub unexplained_differences: usize,
    pub not_checked_areas: usize,
}

/// A structural mismatch between Rails and Rust periods or accounts.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MappingDifference {
    pub kind: String,
    pub rails_table: String,
    pub rails_id: Option<i64>,
    pub rust_id: Option<Uuid>,
    pub label: String,
    pub reason: String,
}

/// Verification result for one mapped accounting period.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PeriodVerification {
    pub rails_period_id: i64,
    pub rust_period_id: Uuid,
    pub period_name: String,
    pub start_date: NaiveDate,
    pub end_date: NaiveDate,
    pub trial_balance: TrialBalanceVerification,
    pub general_ledger: GeneralLedgerVerification,
}

/// Per-account debit, credit, and normal-side signed balance in a Trial Balance.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct TrialBalanceAmounts {
    pub debit_total: Cents,
    pub credit_total: Cents,
    pub balance: Cents,
}

/// Aggregate Trial Balance totals as of a period end.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct TrialBalanceTotalsSnapshot {
    pub total_debits: Cents,
    pub total_credits: Cents,
    pub in_balance: bool,
}

/// Difference in overall Trial Balance totals for a period.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TrialBalanceTotalsDifference {
    pub classification: DifferenceClassification,
    pub rules: Vec<ExplanationRule>,
    pub reason: String,
    pub rails_legacy: TrialBalanceTotalsSnapshot,
    pub rails_under_rebuild_rules: TrialBalanceTotalsSnapshot,
    pub rust: TrialBalanceTotalsSnapshot,
    pub unexplained_debit_delta: Cents,
    pub unexplained_credit_delta: Cents,
}

/// Difference in one account's Trial Balance row for a period.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TrialBalanceRowDifference {
    pub rails_account_id: Option<i64>,
    pub rust_account_id: Option<Uuid>,
    pub account_number: String,
    pub account_name: String,
    pub active: bool,
    pub classification: DifferenceClassification,
    pub rules: Vec<ExplanationRule>,
    pub reason: String,
    pub rails_legacy: TrialBalanceAmounts,
    pub rails_under_rebuild_rules: TrialBalanceAmounts,
    pub rust: TrialBalanceAmounts,
    pub unexplained_debit_delta: Cents,
    pub unexplained_credit_delta: Cents,
    pub unexplained_balance_delta: Cents,
}

/// Trial Balance comparison for one period end (`entry_date <= end_date`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TrialBalanceVerification {
    pub as_of: NaiveDate,
    pub rails_legacy_totals: TrialBalanceTotalsSnapshot,
    pub rails_rebuild_totals: TrialBalanceTotalsSnapshot,
    pub rust_totals: TrialBalanceTotalsSnapshot,
    pub accounts_compared: usize,
    pub exact_matches: usize,
    pub explained_differences: usize,
    pub unexplained_differences: usize,
    pub totals_difference: Option<TrialBalanceTotalsDifference>,
    pub row_differences: Vec<TrialBalanceRowDifference>,
}

/// One account's General Ledger summary over a period (`from..=to`).
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct GeneralLedgerSnapshot {
    pub opening_balance: Cents,
    pub period_debits: Cents,
    pub period_credits: Cents,
    pub closing_balance: Cents,
    pub line_count: usize,
}

/// Difference in one account's General Ledger summary for a period.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct GeneralLedgerAccountDifference {
    pub rails_account_id: Option<i64>,
    pub rust_account_id: Option<Uuid>,
    pub account_number: String,
    pub account_name: String,
    pub active: bool,
    pub classification: DifferenceClassification,
    pub rules: Vec<ExplanationRule>,
    pub reason: String,
    pub rails_legacy: GeneralLedgerSnapshot,
    pub rails_under_rebuild_rules: GeneralLedgerSnapshot,
    pub rust: GeneralLedgerSnapshot,
    pub unexplained_opening_delta: Cents,
    pub unexplained_debit_delta: Cents,
    pub unexplained_credit_delta: Cents,
    pub unexplained_closing_delta: Cents,
    pub unexplained_line_count_delta: i64,
}

/// General Ledger comparison across all accounts for one period (`from..=to`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct GeneralLedgerVerification {
    pub from: NaiveDate,
    pub to: NaiveDate,
    pub accounts_compared: usize,
    pub exact_matches: usize,
    pub explained_differences: usize,
    pub unexplained_differences: usize,
    pub account_differences: Vec<GeneralLedgerAccountDifference>,
}

/// Difference in one currency's AR aging totals as of the verification date.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ArAgingCurrencyDifference {
    pub currency: String,
    pub classification: DifferenceClassification,
    pub rules: Vec<ExplanationRule>,
    pub reason: String,
    pub rails_legacy: ArAgingCurrencyTotals,
    pub rails_under_rebuild_rules: ArAgingCurrencyTotals,
    pub rust: ArAgingCurrencyTotals,
    pub unexplained_gross_delta: Cents,
    pub unexplained_unapplied_payments_delta: Cents,
    pub unexplained_net_delta: Cents,
    pub unexplained_invoice_count_delta: i64,
}

/// AR aging comparison as of the verification date (`opts.now.date_naive()`),
/// computed using the single domain function [`visibooks_domain::ar_aging::compute_ar_aging`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ArAgingVerification {
    pub as_of: NaiveDate,
    pub currencies_compared: usize,
    pub exact_matches: usize,
    pub explained_differences: usize,
    pub unexplained_differences: usize,
    pub issue_date_collapsed: bool,
    pub rust_control_tie_out: Option<ArControlTieOut>,
    pub currency_differences: Vec<ArAgingCurrencyDifference>,
}

/// A verification area that cannot be checked yet because the Rust rebuild
/// does not implement it yet.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct NotCheckedItem {
    pub area: String,
    pub status: String,
    pub reason: String,
}

fn default_not_checked() -> Vec<NotCheckedItem> {
    vec![
        NotCheckedItem {
            area: "ap_aging".into(),
            status: "not_checked".into(),
            reason: "Accounts payable aging is not implemented in the Rust rebuild yet (Phase 2)".into(),
        },
        NotCheckedItem {
            area: "open_items".into(),
            status: "not_checked".into(),
            reason:
                "Open AR/AP items (invoices, bills, payments) are not implemented in the Rust rebuild yet (Phase 2)"
                    .into(),
        },
        NotCheckedItem {
            area: "bank_balances".into(),
            status: "not_checked".into(),
            reason: "Bank feeds and bank reconciliation balances are not implemented in the Rust rebuild yet (Phase 2)"
                .into(),
        },
    ]
}

// ---------------------------------------------------------------------------
// Rails snapshot models and pure computation helpers
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct RailsPeriod {
    id: i64,
    name: String,
    start_date: NaiveDate,
    end_date: NaiveDate,
}

#[derive(Debug, Clone)]
struct RailsAccount {
    id: i64,
    number: String,
    name: String,
    account_type: Option<AccountType>,
    normal_balance: Option<NormalBalance>,
    active: bool,
}

#[derive(Debug, Clone, Copy)]
struct RailsJournalLine {
    account_id: i64,
    entry_date: NaiveDate,
    status: i32,
    entry_type: i32,
    debit: Cents,
    credit: Cents,
    has_period: bool,
}

#[derive(Debug, Clone, Default)]
struct RailsTrialBalanceResult {
    totals: TrialBalanceTotalsSnapshot,
    rows: HashMap<i64, TrialBalanceAmounts>,
}

fn translate_rails_account_type(raw: i32) -> Option<AccountType> {
    Some(match raw {
        0 => AccountType::Asset,
        1 => AccountType::Liability,
        2 => AccountType::Equity,
        3 => AccountType::Revenue,
        4 => AccountType::Expense,
        _ => return None,
    })
}

fn translate_rails_normal_balance(raw: i32) -> Option<NormalBalance> {
    Some(match raw {
        0 => NormalBalance::Debit,
        1 => NormalBalance::Credit,
        _ => return None,
    })
}

fn line_matches_inclusion(status: i32, entry_type: i32, include_reversals: bool) -> bool {
    if include_reversals {
        status == RAILS_STATUS_POSTED || status == RAILS_STATUS_REVERSED
    } else {
        status == RAILS_STATUS_POSTED && entry_type != RAILS_ENTRY_TYPE_REVERSING
    }
}

/// Computes a Trial Balance directly from Rails snapshot rows.
///
/// - `include_reversals = false, include_inactive = false`: exact legacy Rails
///   `Books::Reports::TrialBalance` accrual rule (issue #28).
/// - `include_reversals = true, include_inactive = true`: exact VisiBooks
///   rebuild rule applied to the Rails snapshot.
fn compute_rails_trial_balance(
    accounts_by_id: &HashMap<i64, &RailsAccount>,
    lines: &[RailsJournalLine],
    as_of: NaiveDate,
    include_reversals: bool,
    include_inactive: bool,
) -> anyhow::Result<RailsTrialBalanceResult> {
    let mut totals_by_account: HashMap<i64, (Cents, Cents)> = HashMap::new();

    for line in lines {
        if !line.has_period || line.entry_date > as_of {
            continue;
        }
        if !line_matches_inclusion(line.status, line.entry_type, include_reversals) {
            continue;
        }
        let Some(acct) = accounts_by_id.get(&line.account_id) else {
            continue;
        };
        if !include_inactive && !acct.active {
            continue;
        }
        let entry = totals_by_account
            .entry(line.account_id)
            .or_insert((Cents::ZERO, Cents::ZERO));
        entry.0 = entry
            .0
            .checked_add(line.debit)
            .context("Rails trial balance debit total overflow")?;
        entry.1 = entry
            .1
            .checked_add(line.credit)
            .context("Rails trial balance credit total overflow")?;
    }

    let mut total_debits = Cents::ZERO;
    let mut total_credits = Cents::ZERO;
    let mut rows = HashMap::with_capacity(totals_by_account.len());

    for (account_id, (debit_total, credit_total)) in totals_by_account {
        let acct = accounts_by_id[&account_id];
        let nb = acct.normal_balance.unwrap_or(NormalBalance::Debit);
        let balance = nb.signed_balance(debit_total, credit_total);
        total_debits = total_debits
            .checked_add(debit_total)
            .context("Rails trial balance grand debit overflow")?;
        total_credits = total_credits
            .checked_add(credit_total)
            .context("Rails trial balance grand credit overflow")?;
        rows.insert(
            account_id,
            TrialBalanceAmounts {
                debit_total,
                credit_total,
                balance,
            },
        );
    }

    Ok(RailsTrialBalanceResult {
        totals: TrialBalanceTotalsSnapshot {
            total_debits,
            total_credits,
            in_balance: total_debits == total_credits,
        },
        rows,
    })
}

/// Computes one account's General Ledger snapshot over `from..=to` directly
/// from Rails snapshot rows.
///
/// - `include_reversals = false`: exact legacy Rails `Books::Reports::GeneralLedger`
///   default accrual rule (issue #31).
/// - `include_reversals = true`: exact VisiBooks rebuild rule applied to the
///   Rails snapshot.
fn compute_rails_general_ledger(
    account: &RailsAccount,
    lines_for_account: &[RailsJournalLine],
    from: NaiveDate,
    to: NaiveDate,
    include_reversals: bool,
) -> anyhow::Result<GeneralLedgerSnapshot> {
    let nb = account.normal_balance.unwrap_or(NormalBalance::Debit);
    let mut opening_debit = Cents::ZERO;
    let mut opening_credit = Cents::ZERO;
    let mut period_debits = Cents::ZERO;
    let mut period_credits = Cents::ZERO;
    let mut line_count: usize = 0;

    for line in lines_for_account {
        if !line_matches_inclusion(line.status, line.entry_type, include_reversals) {
            continue;
        }
        if line.entry_date < from {
            opening_debit = opening_debit
                .checked_add(line.debit)
                .context("Rails GL opening debit overflow")?;
            opening_credit = opening_credit
                .checked_add(line.credit)
                .context("Rails GL opening credit overflow")?;
        } else if line.entry_date <= to {
            period_debits = period_debits
                .checked_add(line.debit)
                .context("Rails GL period debit overflow")?;
            period_credits = period_credits
                .checked_add(line.credit)
                .context("Rails GL period credit overflow")?;
            line_count += 1;
        }
    }

    let opening_balance = nb.signed_balance(opening_debit, opening_credit);
    let period_delta = nb.signed_balance(period_debits, period_credits);
    let closing_balance = opening_balance
        .checked_add(period_delta)
        .context("Rails GL closing balance overflow")?;

    Ok(GeneralLedgerSnapshot {
        opening_balance,
        period_debits,
        period_credits,
        closing_balance,
        line_count,
    })
}

/// Pure 4-way classification of a Trial Balance comparison (row or totals).
///
/// Returns `None` when `rust == rails_legacy` (exact match). Otherwise returns
/// `(classification, rules, reason)`.
fn classify_tb_difference<T: Eq>(
    rails_legacy: &T,
    rails_with_reversals: &T,
    rails_with_inactive: &T,
    rails_rebuild: &T,
    rust: &T,
    force_unexplained: Option<&str>,
) -> Option<(DifferenceClassification, Vec<ExplanationRule>, String)> {
    if let Some(msg) = force_unexplained {
        return Some((DifferenceClassification::Unexplained, Vec::new(), msg.to_owned()));
    }
    if rust == rails_legacy {
        return None;
    }
    if rust == rails_rebuild {
        let rules = if rust == rails_with_reversals && rails_with_reversals != rails_legacy {
            vec![ExplanationRule::ReversalsOnOwnDate]
        } else if rust == rails_with_inactive && rails_with_inactive != rails_legacy {
            vec![ExplanationRule::InactiveAccountsRetained]
        } else {
            vec![
                ExplanationRule::ReversalsOnOwnDate,
                ExplanationRule::InactiveAccountsRetained,
            ]
        };
        let reason = format_rules_reason(&rules);
        return Some((DifferenceClassification::Explained, rules, reason));
    }
    Some((
        DifferenceClassification::Unexplained,
        Vec::new(),
        "VisiBooks does not match Rails even after applying rebuild rules".to_owned(),
    ))
}

/// Pure 2-way classification of a General Ledger comparison.
///
/// Returns `None` when `rust == rails_legacy` (exact match). Otherwise returns
/// `(classification, rules, reason)`.
fn classify_gl_difference(
    rails_legacy: &GeneralLedgerSnapshot,
    rails_rebuild: &GeneralLedgerSnapshot,
    rust: &GeneralLedgerSnapshot,
) -> Option<(DifferenceClassification, Vec<ExplanationRule>, String)> {
    if rust == rails_legacy {
        return None;
    }
    if rust == rails_rebuild {
        let rules = vec![ExplanationRule::ReversalsOnOwnDate];
        let reason = format_rules_reason(&rules);
        return Some((DifferenceClassification::Explained, rules, reason));
    }
    Some((
        DifferenceClassification::Unexplained,
        Vec::new(),
        "VisiBooks General Ledger does not match Rails even after applying rebuild rules".to_owned(),
    ))
}

fn format_rules_reason(rules: &[ExplanationRule]) -> String {
    rules
        .iter()
        .map(|r| format!("{}: {}", r.as_str(), r.description()))
        .collect::<Vec<_>>()
        .join("; ")
}

// ---------------------------------------------------------------------------
// Database loading helpers
// ---------------------------------------------------------------------------

async fn rails_table_exists(tx: &mut Tx, table: &str) -> anyhow::Result<bool> {
    let oid: Option<String> = sqlx::query_scalar("SELECT to_regclass($1)::text")
        .bind(table)
        .fetch_optional(&mut **tx)
        .await?
        .flatten();
    Ok(oid.is_some())
}

async fn load_rails_company_name(tx: &mut Tx, rails_company_id: i64) -> anyhow::Result<String> {
    let name: Option<String> = sqlx::query_scalar("SELECT name FROM teams WHERE id = $1")
        .bind(rails_company_id)
        .fetch_optional(&mut **tx)
        .await
        .context("query Rails teams table")?;
    name.with_context(|| format!("Rails company (teams.id={rails_company_id}) not found"))
}

async fn load_rails_periods(tx: &mut Tx, rails_company_id: i64) -> anyhow::Result<Vec<RailsPeriod>> {
    if !rails_table_exists(tx, RAILS_TABLE_PERIODS).await? {
        return Ok(Vec::new());
    }
    let rows = sqlx::query(
        "SELECT id, name, start_date, end_date
         FROM books_periods
         WHERE owner_type = $1 AND owner_id = $2
         ORDER BY start_date ASC, id ASC",
    )
    .bind(RAILS_OWNER_TYPE_TEAM)
    .bind(rails_company_id)
    .fetch_all(&mut **tx)
    .await
    .context("query Rails books_periods")?;

    Ok(rows
        .into_iter()
        .map(|r| RailsPeriod {
            id: r.get("id"),
            name: r.get("name"),
            start_date: r.get("start_date"),
            end_date: r.get("end_date"),
        })
        .collect())
}

async fn load_rails_accounts(tx: &mut Tx, rails_company_id: i64) -> anyhow::Result<Vec<RailsAccount>> {
    if !rails_table_exists(tx, RAILS_TABLE_ACCOUNTS).await? {
        return Ok(Vec::new());
    }
    let rows = sqlx::query(
        "SELECT id, number, name, account_type, normal_balance, active
         FROM books_accounts
         WHERE owner_type = $1 AND owner_id = $2
         ORDER BY number ASC, id ASC",
    )
    .bind(RAILS_OWNER_TYPE_TEAM)
    .bind(rails_company_id)
    .fetch_all(&mut **tx)
    .await
    .context("query Rails books_accounts")?;

    Ok(rows
        .into_iter()
        .map(|r| {
            let raw_type: i32 = r.get("account_type");
            let raw_nb: i32 = r.get("normal_balance");
            RailsAccount {
                id: r.get("id"),
                number: r.get("number"),
                name: r.get("name"),
                account_type: translate_rails_account_type(raw_type),
                normal_balance: translate_rails_normal_balance(raw_nb),
                active: r.get("active"),
            }
        })
        .collect())
}

async fn load_rails_journal_lines(tx: &mut Tx, rails_company_id: i64) -> anyhow::Result<Vec<RailsJournalLine>> {
    if !rails_table_exists(tx, RAILS_TABLE_JOURNAL_ENTRIES).await?
        || !rails_table_exists(tx, RAILS_TABLE_JOURNAL_LINES).await?
    {
        return Ok(Vec::new());
    }
    let has_periods_table = rails_table_exists(tx, RAILS_TABLE_PERIODS).await?;
    let sql = if has_periods_table {
        "SELECT jl.account_id,
                je.entry_date,
                je.status,
                je.entry_type,
                jl.debit_amount_minor,
                jl.credit_amount_minor,
                (p.id IS NOT NULL) AS has_period
         FROM books_journal_lines jl
         JOIN books_journal_entries je ON je.id = jl.journal_entry_id
         LEFT JOIN books_periods p ON p.id = je.period_id
         WHERE je.owner_type = $1
           AND je.owner_id = $2
           AND je.status IN (1, 2)
         ORDER BY je.entry_date ASC, jl.id ASC"
    } else {
        "SELECT jl.account_id,
                je.entry_date,
                je.status,
                je.entry_type,
                jl.debit_amount_minor,
                jl.credit_amount_minor,
                false AS has_period
         FROM books_journal_lines jl
         JOIN books_journal_entries je ON je.id = jl.journal_entry_id
         WHERE je.owner_type = $1
           AND je.owner_id = $2
           AND je.status IN (1, 2)
         ORDER BY je.entry_date ASC, jl.id ASC"
    };

    let rows = sqlx::query(sql)
        .bind(RAILS_OWNER_TYPE_TEAM)
        .bind(rails_company_id)
        .fetch_all(&mut **tx)
        .await
        .context("query Rails books_journal_lines")?;

    Ok(rows
        .into_iter()
        .map(|r| RailsJournalLine {
            account_id: r.get("account_id"),
            entry_date: r.get("entry_date"),
            status: r.get("status"),
            entry_type: r.get("entry_type"),
            debit: Cents(r.get("debit_amount_minor")),
            credit: Cents(r.get("credit_amount_minor")),
            has_period: r.get("has_period"),
        })
        .collect())
}

// ---------------------------------------------------------------------------
// AR aging verification helpers (issue #83)
// ---------------------------------------------------------------------------

struct RailsInvoiceSnapshot {
    id: i64,
    contact_id: i64,
    contact_name: String,
    invoice_number: Option<String>,
    status: InvoiceStatus,
    issue_date: NaiveDate,
    due_date: NaiveDate,
    currency: String,
    total_cents: Cents,
    balance_due_cents: Cents,
    journal_entry_id: Option<i64>,
}

fn synthetic_rails_uuid(namespace: u128, rails_id: i64) -> Uuid {
    Uuid::from_u128((namespace << 64) | (rails_id as u64 as u128))
}

async fn load_rails_contact_names(tx: &mut Tx, rails_company_id: i64) -> anyhow::Result<HashMap<i64, String>> {
    if !rails_table_exists(tx, RAILS_TABLE_CONTACTS).await? {
        return Ok(HashMap::new());
    }
    let rows = sqlx::query(
        "SELECT id, name
         FROM books_contacts
         WHERE owner_type = $1 AND owner_id = $2",
    )
    .bind(RAILS_OWNER_TYPE_TEAM)
    .bind(rails_company_id)
    .fetch_all(&mut **tx)
    .await
    .context("query Rails books_contacts")?;

    Ok(rows
        .into_iter()
        .map(|r| (r.get::<i64, _>("id"), r.get::<String, _>("name")))
        .collect())
}

async fn load_rails_invoices(
    tx: &mut Tx,
    rails_company_id: i64,
    contact_names: &HashMap<i64, String>,
) -> anyhow::Result<Vec<RailsInvoiceSnapshot>> {
    if !rails_table_exists(tx, RAILS_TABLE_INVOICES).await? {
        return Ok(Vec::new());
    }
    let rows = sqlx::query(
        "SELECT id, contact_id, invoice_number, status, issue_date, due_date,
                currency, total_cents, balance_due_cents, journal_entry_id
         FROM books_invoices
         WHERE owner_type = $1 AND owner_id = $2
         ORDER BY id ASC",
    )
    .bind(RAILS_OWNER_TYPE_TEAM)
    .bind(rails_company_id)
    .fetch_all(&mut **tx)
    .await
    .context("query Rails books_invoices")?;

    let mut out = Vec::with_capacity(rows.len());
    for r in rows {
        let raw_status: i32 = r.get("status");
        let Some(status) = InvoiceStatus::from_rails_enum(raw_status) else {
            continue;
        };
        let contact_id: i64 = r.get("contact_id");
        let raw_currency: String = r.get("currency");
        let currency =
            invoice::normalize_currency(Some(&raw_currency)).unwrap_or_else(|_| invoice::DEFAULT_CURRENCY.to_owned());
        out.push(RailsInvoiceSnapshot {
            id: r.get("id"),
            contact_id,
            contact_name: contact_names.get(&contact_id).cloned().unwrap_or_default(),
            invoice_number: r.get("invoice_number"),
            status,
            issue_date: r.get("issue_date"),
            due_date: r.get("due_date"),
            currency,
            total_cents: Cents(r.get("total_cents")),
            balance_due_cents: Cents(r.get("balance_due_cents")),
            journal_entry_id: r.get("journal_entry_id"),
        });
    }
    Ok(out)
}

async fn load_rails_payments(
    tx: &mut Tx,
    rails_company_id: i64,
    contact_names: &HashMap<i64, String>,
) -> anyhow::Result<Vec<ArAgingPayment>> {
    if !rails_table_exists(tx, RAILS_TABLE_PAYMENTS).await? {
        return Ok(Vec::new());
    }
    let rows = sqlx::query(
        "SELECT id, contact_id, received_at::timestamptz AS received_at,
                amount_cents, currency, status, payment_reference, journal_entry_id
         FROM books_payments
         WHERE owner_type = $1 AND owner_id = $2
         ORDER BY id ASC",
    )
    .bind(RAILS_OWNER_TYPE_TEAM)
    .bind(rails_company_id)
    .fetch_all(&mut **tx)
    .await
    .context("query Rails books_payments")?;

    let mut out = Vec::with_capacity(rows.len());
    for r in rows {
        let raw_status: i32 = r.get("status");
        let Some(status) = PaymentStatus::from_rails_enum(raw_status) else {
            continue;
        };
        let id: i64 = r.get("id");
        let contact_id: i64 = r.get("contact_id");
        let received_at: DateTime<Utc> = r.get("received_at");
        let raw_currency: String = r.get("currency");
        let currency =
            invoice::normalize_currency(Some(&raw_currency)).unwrap_or_else(|_| invoice::DEFAULT_CURRENCY.to_owned());
        let je_id: Option<i64> = r.get("journal_entry_id");
        out.push(ArAgingPayment {
            id: synthetic_rails_uuid(2, id),
            contact_id: synthetic_rails_uuid(1, contact_id),
            contact_name: contact_names.get(&contact_id).cloned().unwrap_or_default(),
            currency,
            received_on: received_at.date_naive(),
            amount_cents: Cents(r.get("amount_cents")),
            status,
            payment_reference: r.get("payment_reference"),
            journal_entry_id: je_id.map(|j| synthetic_rails_uuid(4, j)),
        });
    }
    Ok(out)
}

async fn load_rails_payment_applications(
    tx: &mut Tx,
    rails_company_id: i64,
) -> anyhow::Result<Vec<ArAgingPaymentApplication>> {
    if !rails_table_exists(tx, RAILS_TABLE_PAYMENT_APPLICATIONS).await? {
        return Ok(Vec::new());
    }
    let has_payments = rails_table_exists(tx, RAILS_TABLE_PAYMENTS).await?;
    let sql = if has_payments {
        "SELECT pa.id, pa.payment_id, pa.invoice_id, pa.amount_cents,
                pa.lifecycle_status,
                pa.created_at::timestamptz AS created_at,
                p.received_at::timestamptz AS payment_received_at
         FROM books_payment_applications pa
         LEFT JOIN books_payments p ON p.id = pa.payment_id
         WHERE pa.owner_type = $1 AND pa.owner_id = $2
         ORDER BY pa.id ASC"
    } else {
        "SELECT pa.id, pa.payment_id, pa.invoice_id, pa.amount_cents,
                pa.lifecycle_status,
                pa.created_at::timestamptz AS created_at,
                NULL::timestamptz AS payment_received_at
         FROM books_payment_applications pa
         WHERE pa.owner_type = $1 AND pa.owner_id = $2
         ORDER BY pa.id ASC"
    };
    let rows = sqlx::query(sql)
        .bind(RAILS_OWNER_TYPE_TEAM)
        .bind(rails_company_id)
        .fetch_all(&mut **tx)
        .await
        .context("query Rails books_payment_applications")?;

    let mut out = Vec::with_capacity(rows.len());
    for r in rows {
        let raw_lifecycle: i32 = r.get("lifecycle_status");
        let status = match raw_lifecycle {
            0 => ApplicationStatus::Active,
            1 | 2 => ApplicationStatus::Voided,
            _ => continue,
        };
        let id: i64 = r.get("id");
        let payment_id: i64 = r.get("payment_id");
        let invoice_id: i64 = r.get("invoice_id");
        let created_at: DateTime<Utc> = r.get("created_at");
        let payment_received_at: Option<DateTime<Utc>> = r.get("payment_received_at");
        let applied_on = payment_received_at.unwrap_or(created_at).date_naive();
        out.push(ArAgingPaymentApplication {
            id: synthetic_rails_uuid(3, id),
            payment_id: synthetic_rails_uuid(2, payment_id),
            invoice_id: synthetic_rails_uuid(5, invoice_id),
            amount_cents: Cents(r.get("amount_cents")),
            applied_on,
            status,
        });
    }
    Ok(out)
}

/// Computes legacy Rails AR aging totals per currency (posted invoices with
/// `balance_due_cents > 0`, aged by `due_date`, no as-of application filter,
/// no unapplied payments).
fn compute_rails_legacy_ar_aging(
    invoices: &[RailsInvoiceSnapshot],
    as_of: NaiveDate,
) -> anyhow::Result<HashMap<String, ArAgingCurrencyTotals>> {
    let mut by_currency: HashMap<String, ArAgingCurrencyTotals> = HashMap::new();
    for inv in invoices {
        if inv.status != InvoiceStatus::Posted || !inv.balance_due_cents.is_positive() {
            continue;
        }
        let days = (as_of - inv.due_date).num_days().max(0);
        let bucket = AgingBucket::from_days(days);
        let entry = by_currency.entry(inv.currency.clone()).or_default();
        entry.invoice_count += 1;
        if inv.journal_entry_id.is_none() {
            entry.without_ledger_entry += 1;
        }
        entry
            .buckets
            .add(bucket, inv.balance_due_cents)
            .context("Rails legacy AR aging bucket overflow")?;
        entry.gross_balance_due_cents = entry
            .gross_balance_due_cents
            .checked_add(inv.balance_due_cents)
            .context("Rails legacy AR aging gross overflow")?;
        entry.net_balance_cents = entry.gross_balance_due_cents;
    }
    Ok(by_currency)
}

fn classify_ar_aging_difference(
    rails_legacy: &ArAgingCurrencyTotals,
    rails_rebuild: &ArAgingCurrencyTotals,
    rust: &ArAgingCurrencyTotals,
) -> Option<(DifferenceClassification, Vec<ExplanationRule>, String)> {
    if rust == rails_legacy {
        return None;
    }
    if rust == rails_rebuild {
        let rules = vec![ExplanationRule::ArAgingAsOfAndUnapplied];
        let reason = format_rules_reason(&rules);
        return Some((DifferenceClassification::Explained, rules, reason));
    }
    Some((
        DifferenceClassification::Unexplained,
        Vec::new(),
        "VisiBooks AR aging does not match Rails even after applying rebuild as-of and unapplied-payment rules"
            .to_owned(),
    ))
}

// ---------------------------------------------------------------------------
// Public entry points
// ---------------------------------------------------------------------------

/// Connects to both databases and verifies one imported company against Rails.
pub async fn run_verify(opts: &VerifyOptions) -> anyhow::Result<VerifyReport> {
    let rails_pool = PgPoolOptions::new()
        .max_connections(2)
        .connect(&opts.rails_url)
        .await
        .context("connect to Rails database")?;
    let target = Store::connect(&opts.target_url)
        .await
        .context("connect to target VisiBooks database")?;
    let res = run_verify_on_pools(&rails_pool, &target, opts).await;
    rails_pool.close().await;
    res
}

struct UnifiedAccount<'a> {
    rails: Option<&'a RailsAccount>,
    rust: Option<&'a TrialBalanceAccount>,
    number: String,
    name: String,
    active: bool,
}

/// Runs cutover verification against an already-connected Rails pool and
/// VisiBooks [`Store`]. Both transactions are opened read-only and rolled back
/// when complete.
pub async fn run_verify_on_pools(
    rails_pool: &PgPool,
    target: &Store,
    opts: &VerifyOptions,
) -> anyhow::Result<VerifyReport> {
    let mut rails_tx = open_rails_read_only_tx(rails_pool, opts.rails_schema.as_deref()).await?;
    let mut target_tx = target
        .begin_unscoped()
        .await
        .context("begin target VisiBooks transaction")?;
    sqlx::query("SET TRANSACTION READ ONLY")
        .execute(&mut *target_tx)
        .await
        .context("set target VisiBooks transaction read-only")?;

    let rails_company_name = load_rails_company_name(&mut rails_tx, opts.rails_company_id).await?;

    let company_id = import::find_company_by_rails_id(&mut target_tx, RAILS_TABLE_TEAMS, opts.rails_company_id)
        .await
        .context("look up imported company in import_id_map")?
        .with_context(|| {
            format!(
                "Rails company (teams.id={}) has not been imported into VisiBooks",
                opts.rails_company_id
            )
        })?;
    import::set_company_scope(&mut target_tx, company_id).await?;

    let company_name: String = sqlx::query_scalar("SELECT name FROM companies WHERE id = $1")
        .bind(company_id)
        .fetch_one(&mut *target_tx)
        .await
        .context("load VisiBooks company name")?;

    // Load Rails snapshot rows.
    let rails_periods = load_rails_periods(&mut rails_tx, opts.rails_company_id).await?;
    let rails_accounts = load_rails_accounts(&mut rails_tx, opts.rails_company_id).await?;
    let rails_lines = load_rails_journal_lines(&mut rails_tx, opts.rails_company_id).await?;

    // Load VisiBooks id maps, periods, and accounts.
    let period_id_map = import::all_for_table(&mut target_tx, company_id, RAILS_TABLE_PERIODS).await?;
    let account_id_map = import::all_for_table(&mut target_tx, company_id, RAILS_TABLE_ACCOUNTS).await?;
    let rust_periods = periods::list(&mut target_tx, None)
        .await
        .context("list VisiBooks periods")?;
    let rust_accounts_raw = accounts::list(&mut target_tx, None, None)
        .await
        .context("list VisiBooks accounts")?;

    let rust_tb_accounts: Vec<TrialBalanceAccount> = rust_accounts_raw
        .into_iter()
        .map(|a| TrialBalanceAccount {
            id: a.id,
            number: a.number,
            name: a.name,
            account_type: a.account_type,
            normal_balance: a.normal_balance,
            active: a.active,
        })
        .collect();

    let rust_period_by_id: HashMap<Uuid, &periods::Period> = rust_periods.iter().map(|p| (p.id, p)).collect();
    let rust_acct_by_id: HashMap<Uuid, &TrialBalanceAccount> = rust_tb_accounts.iter().map(|a| (a.id, a)).collect();
    let rails_acct_by_id: HashMap<i64, &RailsAccount> = rails_accounts.iter().map(|a| (a.id, a)).collect();

    let mut rails_lines_by_account: HashMap<i64, Vec<RailsJournalLine>> = HashMap::new();
    for &line in &rails_lines {
        rails_lines_by_account.entry(line.account_id).or_default().push(line);
    }

    let mut mapping_differences: Vec<MappingDifference> = Vec::new();

    // 1. Pair periods via import_id_map and flag any missing/extra/mismatched periods.
    let mut matched_rust_period_ids: HashSet<Uuid> = HashSet::new();
    let mut paired_periods: Vec<(&RailsPeriod, &periods::Period)> = Vec::new();

    for rp in &rails_periods {
        match period_id_map.get(&rp.id).copied() {
            None => {
                mapping_differences.push(MappingDifference {
                    kind: "missing_period_in_rust".into(),
                    rails_table: RAILS_TABLE_PERIODS.into(),
                    rails_id: Some(rp.id),
                    rust_id: None,
                    label: format!("{} ({}..={})", rp.name, rp.start_date, rp.end_date),
                    reason: format!(
                        "Rails period {} ('{}', {}..={}) is not mapped in import_id_map",
                        rp.id, rp.name, rp.start_date, rp.end_date
                    ),
                });
            }
            Some(rust_id) => match rust_period_by_id.get(&rust_id).copied() {
                None => {
                    mapping_differences.push(MappingDifference {
                        kind: "missing_period_in_rust".into(),
                        rails_table: RAILS_TABLE_PERIODS.into(),
                        rails_id: Some(rp.id),
                        rust_id: Some(rust_id),
                        label: format!("{} ({}..={})", rp.name, rp.start_date, rp.end_date),
                        reason: format!(
                            "Rails period {} ('{}') maps to VisiBooks period {rust_id} which does not exist",
                            rp.id, rp.name
                        ),
                    });
                }
                Some(vp) => {
                    matched_rust_period_ids.insert(rust_id);
                    if vp.start_date != rp.start_date || vp.end_date != rp.end_date {
                        mapping_differences.push(MappingDifference {
                            kind: "period_dates_mismatch".into(),
                            rails_table: RAILS_TABLE_PERIODS.into(),
                            rails_id: Some(rp.id),
                            rust_id: Some(vp.id),
                            label: format!("{} / {}", rp.name, vp.name),
                            reason: format!(
                                "Rails period {} ({}..={}) has different dates in VisiBooks ({}..={})",
                                rp.id, rp.start_date, rp.end_date, vp.start_date, vp.end_date
                            ),
                        });
                    }
                    paired_periods.push((rp, vp));
                }
            },
        }
    }

    for vp in &rust_periods {
        if !matched_rust_period_ids.contains(&vp.id) {
            mapping_differences.push(MappingDifference {
                kind: "extra_period_in_rust".into(),
                rails_table: RAILS_TABLE_PERIODS.into(),
                rails_id: None,
                rust_id: Some(vp.id),
                label: format!("{} ({}..={})", vp.name, vp.start_date, vp.end_date),
                reason: format!(
                    "VisiBooks period {} ('{}', {}..={}) has no corresponding Rails period",
                    vp.id, vp.name, vp.start_date, vp.end_date
                ),
            });
        }
    }

    // 2. Pair accounts via import_id_map and flag any missing/extra/mismatched accounts.
    let mut matched_rust_acct_ids: HashSet<Uuid> = HashSet::new();
    let mut unified_accounts: Vec<UnifiedAccount<'_>> = Vec::new();

    for ra in &rails_accounts {
        match account_id_map.get(&ra.id).copied() {
            None => {
                mapping_differences.push(MappingDifference {
                    kind: "missing_account_in_rust".into(),
                    rails_table: RAILS_TABLE_ACCOUNTS.into(),
                    rails_id: Some(ra.id),
                    rust_id: None,
                    label: format!("{} {}", ra.number, ra.name),
                    reason: format!(
                        "Rails account {} ({} {}) is not mapped in import_id_map",
                        ra.id, ra.number, ra.name
                    ),
                });
                unified_accounts.push(UnifiedAccount {
                    rails: Some(ra),
                    rust: None,
                    number: ra.number.clone(),
                    name: ra.name.clone(),
                    active: ra.active,
                });
            }
            Some(rust_id) => match rust_acct_by_id.get(&rust_id).copied() {
                None => {
                    mapping_differences.push(MappingDifference {
                        kind: "missing_account_in_rust".into(),
                        rails_table: RAILS_TABLE_ACCOUNTS.into(),
                        rails_id: Some(ra.id),
                        rust_id: Some(rust_id),
                        label: format!("{} {}", ra.number, ra.name),
                        reason: format!(
                            "Rails account {} ({} {}) maps to VisiBooks account {rust_id} which does not exist",
                            ra.id, ra.number, ra.name
                        ),
                    });
                    unified_accounts.push(UnifiedAccount {
                        rails: Some(ra),
                        rust: None,
                        number: ra.number.clone(),
                        name: ra.name.clone(),
                        active: ra.active,
                    });
                }
                Some(va) => {
                    matched_rust_acct_ids.insert(rust_id);
                    if ra.account_type != Some(va.account_type)
                        || ra.normal_balance != Some(va.normal_balance)
                        || ra.active != va.active
                    {
                        mapping_differences.push(MappingDifference {
                            kind: "account_metadata_mismatch".into(),
                            rails_table: RAILS_TABLE_ACCOUNTS.into(),
                            rails_id: Some(ra.id),
                            rust_id: Some(va.id),
                            label: format!("{} {}", va.number, va.name),
                            reason: format!(
                                "Rails account {} (type={:?}, normal_balance={:?}, active={}) differs from \
                                 VisiBooks account {} (type={}, normal_balance={}, active={})",
                                ra.id,
                                ra.account_type.map(AccountType::as_str),
                                ra.normal_balance.map(NormalBalance::as_str),
                                ra.active,
                                va.id,
                                va.account_type.as_str(),
                                va.normal_balance.as_str(),
                                va.active
                            ),
                        });
                    }
                    unified_accounts.push(UnifiedAccount {
                        rails: Some(ra),
                        rust: Some(va),
                        number: va.number.clone(),
                        name: va.name.clone(),
                        active: va.active,
                    });
                }
            },
        }
    }

    for va in &rust_tb_accounts {
        if !matched_rust_acct_ids.contains(&va.id) {
            mapping_differences.push(MappingDifference {
                kind: "extra_account_in_rust".into(),
                rails_table: RAILS_TABLE_ACCOUNTS.into(),
                rails_id: None,
                rust_id: Some(va.id),
                label: format!("{} {}", va.number, va.name),
                reason: format!(
                    "VisiBooks account {} ({} {}) has no corresponding Rails account",
                    va.id, va.number, va.name
                ),
            });
            unified_accounts.push(UnifiedAccount {
                rails: None,
                rust: Some(va),
                number: va.number.clone(),
                name: va.name.clone(),
                active: va.active,
            });
        }
    }

    unified_accounts.sort_by(|a, b| {
        a.number
            .cmp(&b.number)
            .then_with(|| a.rails.map(|r| r.id).cmp(&b.rails.map(|r| r.id)))
            .then_with(|| a.rust.map(|r| r.id).cmp(&b.rust.map(|r| r.id)))
    });

    // 3. Verify Trial Balance and General Ledger for every mapped period.
    let mut period_verifications: Vec<PeriodVerification> = Vec::with_capacity(paired_periods.len());

    for (rp, vp) in paired_periods {
        // --- Trial Balance as of period end ---
        let rust_tb_lines = reports::posted_lines_as_of(&mut target_tx, vp.end_date, None)
            .await
            .with_context(|| format!("load VisiBooks posted lines as of {}", vp.end_date))?;
        let rust_tb = ledger::trial_balance(&rust_tb_lines, &rust_tb_accounts, vp.end_date)
            .with_context(|| format!("compute VisiBooks trial balance as of {}", vp.end_date))?;
        let rust_tb_rows: HashMap<Uuid, TrialBalanceAmounts> = rust_tb
            .accounts
            .iter()
            .map(|r| {
                (
                    r.account_id,
                    TrialBalanceAmounts {
                        debit_total: r.debit_total,
                        credit_total: r.credit_total,
                        balance: r.balance,
                    },
                )
            })
            .collect();
        let rust_totals = TrialBalanceTotalsSnapshot {
            total_debits: rust_tb.total_debits,
            total_credits: rust_tb.total_credits,
            in_balance: rust_tb.in_balance,
        };

        let rails_tb_legacy = compute_rails_trial_balance(&rails_acct_by_id, &rails_lines, rp.end_date, false, false)?;
        let rails_tb_with_reversals =
            compute_rails_trial_balance(&rails_acct_by_id, &rails_lines, rp.end_date, true, false)?;
        let rails_tb_with_inactive =
            compute_rails_trial_balance(&rails_acct_by_id, &rails_lines, rp.end_date, false, true)?;
        let rails_tb_rebuild = compute_rails_trial_balance(&rails_acct_by_id, &rails_lines, rp.end_date, true, true)?;

        let mut tb_exact_matches = 0usize;
        let mut tb_explained = 0usize;
        let mut tb_unexplained = 0usize;

        let force_unbalanced = (!rust_totals.in_balance)
            .then_some("VisiBooks trial balance is out of balance (total_debits != total_credits)");
        let totals_difference = classify_tb_difference(
            &rails_tb_legacy.totals,
            &rails_tb_with_reversals.totals,
            &rails_tb_with_inactive.totals,
            &rails_tb_rebuild.totals,
            &rust_totals,
            force_unbalanced,
        )
        .map(|(classification, rules, reason)| {
            match classification {
                DifferenceClassification::Explained => tb_explained += 1,
                DifferenceClassification::Unexplained => tb_unexplained += 1,
            }
            TrialBalanceTotalsDifference {
                classification,
                rules,
                reason,
                rails_legacy: rails_tb_legacy.totals,
                rails_under_rebuild_rules: rails_tb_rebuild.totals,
                rust: rust_totals,
                unexplained_debit_delta: rust_totals.total_debits - rails_tb_rebuild.totals.total_debits,
                unexplained_credit_delta: rust_totals.total_credits - rails_tb_rebuild.totals.total_credits,
            }
        });

        let mut tb_accounts_compared = 0usize;
        let mut tb_row_differences: Vec<TrialBalanceRowDifference> = Vec::new();

        for ua in &unified_accounts {
            let legacy_opt = ua.rails.and_then(|r| rails_tb_legacy.rows.get(&r.id).copied());
            let with_rev_opt = ua.rails.and_then(|r| rails_tb_with_reversals.rows.get(&r.id).copied());
            let with_inact_opt = ua.rails.and_then(|r| rails_tb_with_inactive.rows.get(&r.id).copied());
            let rebuild_opt = ua.rails.and_then(|r| rails_tb_rebuild.rows.get(&r.id).copied());
            let rust_opt = ua.rust.and_then(|v| rust_tb_rows.get(&v.id).copied());

            if legacy_opt.is_none() && rebuild_opt.is_none() && rust_opt.is_none() {
                continue;
            }
            tb_accounts_compared += 1;

            let legacy_amt = legacy_opt.unwrap_or_default();
            let with_rev_amt = with_rev_opt.unwrap_or_default();
            let with_inact_amt = with_inact_opt.unwrap_or_default();
            let rebuild_amt = rebuild_opt.unwrap_or_default();
            let rust_amt = rust_opt.unwrap_or_default();

            match classify_tb_difference(
                &legacy_amt,
                &with_rev_amt,
                &with_inact_amt,
                &rebuild_amt,
                &rust_amt,
                None,
            ) {
                None => tb_exact_matches += 1,
                Some((classification, rules, reason)) => {
                    match classification {
                        DifferenceClassification::Explained => tb_explained += 1,
                        DifferenceClassification::Unexplained => tb_unexplained += 1,
                    }
                    tb_row_differences.push(TrialBalanceRowDifference {
                        rails_account_id: ua.rails.map(|r| r.id),
                        rust_account_id: ua.rust.map(|v| v.id),
                        account_number: ua.number.clone(),
                        account_name: ua.name.clone(),
                        active: ua.active,
                        classification,
                        rules,
                        reason,
                        rails_legacy: legacy_amt,
                        rails_under_rebuild_rules: rebuild_amt,
                        rust: rust_amt,
                        unexplained_debit_delta: rust_amt.debit_total - rebuild_amt.debit_total,
                        unexplained_credit_delta: rust_amt.credit_total - rebuild_amt.credit_total,
                        unexplained_balance_delta: rust_amt.balance - rebuild_amt.balance,
                    });
                }
            }
        }

        let trial_balance = TrialBalanceVerification {
            as_of: vp.end_date,
            rails_legacy_totals: rails_tb_legacy.totals,
            rails_rebuild_totals: rails_tb_rebuild.totals,
            rust_totals,
            accounts_compared: tb_accounts_compared,
            exact_matches: tb_exact_matches,
            explained_differences: tb_explained,
            unexplained_differences: tb_unexplained,
            totals_difference,
            row_differences: tb_row_differences,
        };

        // --- General Ledger per account for this period ---
        let range_filter = RangeLineFilter {
            from: vp.start_date,
            to: vp.end_date,
            account_id: None,
            exclude_closing: false,
            segment: None,
        };
        let rust_period_lines = reports::posted_detail_lines_in_range(&mut target_tx, &range_filter, None, None)
            .await
            .with_context(|| {
                format!(
                    "load VisiBooks general ledger lines for period '{}' ({}..={})",
                    vp.name, vp.start_date, vp.end_date
                )
            })?;

        let mut rust_lines_by_account: HashMap<Uuid, Vec<general_ledger::PostedDetailLine>> = HashMap::new();
        for line in rust_period_lines {
            rust_lines_by_account.entry(line.account_id).or_default().push(line);
        }

        let mut gl_exact_matches = 0usize;
        let mut gl_explained = 0usize;
        let mut gl_unexplained = 0usize;
        let mut gl_differences: Vec<GeneralLedgerAccountDifference> = Vec::new();

        for ua in &unified_accounts {
            let (rails_legacy_gl, rails_rebuild_gl) = match ua.rails {
                Some(ra) => {
                    let acct_lines = rails_lines_by_account.get(&ra.id).map(Vec::as_slice).unwrap_or(&[]);
                    (
                        compute_rails_general_ledger(ra, acct_lines, rp.start_date, rp.end_date, false)?,
                        compute_rails_general_ledger(ra, acct_lines, rp.start_date, rp.end_date, true)?,
                    )
                }
                None => (GeneralLedgerSnapshot::default(), GeneralLedgerSnapshot::default()),
            };

            let rust_gl = match ua.rust {
                Some(va) => {
                    let opening_totals =
                        reports::posted_account_totals_before(&mut target_tx, va.id, vp.start_date, None)
                            .await
                            .with_context(|| {
                                format!(
                                    "load VisiBooks opening balance for account {} before {}",
                                    va.number, vp.start_date
                                )
                            })?;
                    let acct_lines = rust_lines_by_account.get(&va.id).map(Vec::as_slice).unwrap_or(&[]);
                    let gl = general_ledger::account_general_ledger(
                        va,
                        opening_totals,
                        acct_lines,
                        vp.start_date,
                        vp.end_date,
                        false,
                    )
                    .with_context(|| {
                        format!(
                            "compute VisiBooks general ledger for account {} in period '{}'",
                            va.number, vp.name
                        )
                    })?;
                    let mut period_debits = Cents::ZERO;
                    let mut period_credits = Cents::ZERO;
                    for l in &gl.lines {
                        period_debits = period_debits
                            .checked_add(l.debit)
                            .context("VisiBooks GL period debit overflow")?;
                        period_credits = period_credits
                            .checked_add(l.credit)
                            .context("VisiBooks GL period credit overflow")?;
                    }
                    GeneralLedgerSnapshot {
                        opening_balance: gl.opening_balance,
                        period_debits,
                        period_credits,
                        closing_balance: gl.closing_balance,
                        line_count: gl.line_count,
                    }
                }
                None => GeneralLedgerSnapshot::default(),
            };

            match classify_gl_difference(&rails_legacy_gl, &rails_rebuild_gl, &rust_gl) {
                None => gl_exact_matches += 1,
                Some((classification, rules, reason)) => {
                    match classification {
                        DifferenceClassification::Explained => gl_explained += 1,
                        DifferenceClassification::Unexplained => gl_unexplained += 1,
                    }
                    gl_differences.push(GeneralLedgerAccountDifference {
                        rails_account_id: ua.rails.map(|r| r.id),
                        rust_account_id: ua.rust.map(|v| v.id),
                        account_number: ua.number.clone(),
                        account_name: ua.name.clone(),
                        active: ua.active,
                        classification,
                        rules,
                        reason,
                        rails_legacy: rails_legacy_gl,
                        rails_under_rebuild_rules: rails_rebuild_gl,
                        rust: rust_gl,
                        unexplained_opening_delta: rust_gl.opening_balance - rails_rebuild_gl.opening_balance,
                        unexplained_debit_delta: rust_gl.period_debits - rails_rebuild_gl.period_debits,
                        unexplained_credit_delta: rust_gl.period_credits - rails_rebuild_gl.period_credits,
                        unexplained_closing_delta: rust_gl.closing_balance - rails_rebuild_gl.closing_balance,
                        unexplained_line_count_delta: (rust_gl.line_count as i64)
                            - (rails_rebuild_gl.line_count as i64),
                    });
                }
            }
        }

        let general_ledger = GeneralLedgerVerification {
            from: vp.start_date,
            to: vp.end_date,
            accounts_compared: unified_accounts.len(),
            exact_matches: gl_exact_matches,
            explained_differences: gl_explained,
            unexplained_differences: gl_unexplained,
            account_differences: gl_differences,
        };

        period_verifications.push(PeriodVerification {
            rails_period_id: rp.id,
            rust_period_id: vp.id,
            period_name: vp.name.clone(),
            start_date: vp.start_date,
            end_date: vp.end_date,
            trial_balance,
            general_ledger,
        });
    }

    // 4. Verify AR aging as of the verification date using the single domain function.
    let ar_as_of = opts.now.date_naive();
    let rails_contact_names = load_rails_contact_names(&mut rails_tx, opts.rails_company_id).await?;
    let rails_invoices = load_rails_invoices(&mut rails_tx, opts.rails_company_id, &rails_contact_names).await?;
    let rails_payments = load_rails_payments(&mut rails_tx, opts.rails_company_id, &rails_contact_names).await?;
    let rails_payment_apps = load_rails_payment_applications(&mut rails_tx, opts.rails_company_id).await?;

    let rails_legacy_ar = compute_rails_legacy_ar_aging(&rails_invoices, ar_as_of)?;
    let rails_domain_invoices: Vec<ArAgingInvoice> = rails_invoices
        .iter()
        .map(|i| ArAgingInvoice {
            id: synthetic_rails_uuid(5, i.id),
            contact_id: synthetic_rails_uuid(1, i.contact_id),
            contact_name: i.contact_name.clone(),
            invoice_number: i.invoice_number.clone(),
            status: i.status,
            issue_date: i.issue_date,
            due_date: i.due_date,
            currency: i.currency.clone(),
            total_cents: i.total_cents,
            journal_entry_id: i.journal_entry_id.map(|j| synthetic_rails_uuid(4, j)),
        })
        .collect();
    // SEAM(#73): Credit notes and credit note applications will be passed here once #73 lands.
    let rails_rebuild_ar_report = ar_aging::compute_ar_aging(ArAgingInput {
        as_of: ar_as_of,
        date_basis: AgingDateBasis::DueDate,
        invoices: &rails_domain_invoices,
        payment_applications: &rails_payment_apps,
        payments: &rails_payments,
        credit_notes: &[],
        credit_note_applications: &[],
        control_account: None,
    })
    .context("compute Rails AR aging under rebuild rules")?;
    let rails_rebuild_ar: HashMap<String, ArAgingCurrencyTotals> = rails_rebuild_ar_report
        .currencies
        .into_iter()
        .map(|g| (g.currency, g.totals))
        .collect();

    let rust_ar_inputs =
        store_ar_aging::load_ar_aging_inputs(&mut target_tx, company_id, ar_as_of, &ArAgingQueryFilter::default())
            .await
            .context("load VisiBooks AR aging inputs")?;
    let rust_ar_report = ar_aging::compute_ar_aging(rust_ar_inputs.as_domain_input(ar_as_of, AgingDateBasis::DueDate))
        .context("compute VisiBooks AR aging")?;
    let rust_ar: HashMap<String, ArAgingCurrencyTotals> = rust_ar_report
        .currencies
        .into_iter()
        .map(|g| (g.currency, g.totals))
        .collect();

    let all_ar_currencies: BTreeSet<String> = rails_legacy_ar
        .keys()
        .chain(rails_rebuild_ar.keys())
        .chain(rust_ar.keys())
        .cloned()
        .collect();

    let mut ar_exact_matches = 0usize;
    let mut ar_explained = 0usize;
    let mut ar_unexplained = 0usize;
    let mut ar_currency_differences = Vec::new();

    for currency in &all_ar_currencies {
        let legacy_totals = rails_legacy_ar.get(currency).copied().unwrap_or_default();
        let rebuild_totals = rails_rebuild_ar.get(currency).copied().unwrap_or_default();
        let rust_totals = rust_ar.get(currency).copied().unwrap_or_default();

        match classify_ar_aging_difference(&legacy_totals, &rebuild_totals, &rust_totals) {
            None => ar_exact_matches += 1,
            Some((classification, rules, reason)) => {
                match classification {
                    DifferenceClassification::Explained => ar_explained += 1,
                    DifferenceClassification::Unexplained => ar_unexplained += 1,
                }
                ar_currency_differences.push(ArAgingCurrencyDifference {
                    currency: currency.clone(),
                    classification,
                    rules,
                    reason,
                    rails_legacy: legacy_totals,
                    rails_under_rebuild_rules: rebuild_totals,
                    rust: rust_totals,
                    unexplained_gross_delta: rust_totals.gross_balance_due_cents
                        - rebuild_totals.gross_balance_due_cents,
                    unexplained_unapplied_payments_delta: rust_totals.unapplied_payments_cents
                        - rebuild_totals.unapplied_payments_cents,
                    unexplained_net_delta: rust_totals.net_balance_cents - rebuild_totals.net_balance_cents,
                    unexplained_invoice_count_delta: (rust_totals.invoice_count as i64)
                        - (rebuild_totals.invoice_count as i64),
                });
            }
        }
    }

    let ar_aging = ArAgingVerification {
        as_of: ar_as_of,
        currencies_compared: all_ar_currencies.len(),
        exact_matches: ar_exact_matches,
        explained_differences: ar_explained,
        unexplained_differences: ar_unexplained,
        issue_date_collapsed: rust_ar_report.issue_date_collapsed,
        rust_control_tie_out: rust_ar_report.control_tie_out,
        currency_differences: ar_currency_differences,
    };

    target_tx.rollback().await.ok();
    rails_tx.rollback().await.ok();

    let not_checked = default_not_checked();
    let trial_balance_rows_checked: usize = period_verifications
        .iter()
        .map(|p| p.trial_balance.accounts_compared)
        .sum();
    let general_ledger_checks: usize = period_verifications
        .iter()
        .map(|p| p.general_ledger.accounts_compared)
        .sum();
    let exact_matches: usize = period_verifications
        .iter()
        .map(|p| p.trial_balance.exact_matches + p.general_ledger.exact_matches)
        .sum::<usize>()
        + ar_aging.exact_matches;
    let explained_differences: usize = period_verifications
        .iter()
        .map(|p| p.trial_balance.explained_differences + p.general_ledger.explained_differences)
        .sum::<usize>()
        + ar_aging.explained_differences;
    let unexplained_differences: usize = mapping_differences.len()
        + period_verifications
            .iter()
            .map(|p| p.trial_balance.unexplained_differences + p.general_ledger.unexplained_differences)
            .sum::<usize>()
        + ar_aging.unexplained_differences;

    let summary = VerifySummary {
        periods_checked: period_verifications.len(),
        accounts_checked: unified_accounts.len(),
        trial_balance_rows_checked,
        general_ledger_checks,
        ar_aging_currencies_checked: ar_aging.currencies_compared,
        exact_matches,
        explained_differences,
        unexplained_differences,
        not_checked_areas: not_checked.len(),
    };

    Ok(VerifyReport {
        schema_version: VERIFY_REPORT_SCHEMA_VERSION,
        verified_at: opts.now,
        rails_company_id: opts.rails_company_id,
        rails_company_name,
        company_id,
        company_name,
        passed: summary.unexplained_differences == 0,
        summary,
        mapping_differences,
        periods: period_verifications,
        ar_aging,
        not_checked,
    })
}

// ---------------------------------------------------------------------------
// Human-readable text summary and file output helpers
// ---------------------------------------------------------------------------

fn format_signed_cents(c: Cents) -> String {
    if c.is_positive() {
        format!("+{c}")
    } else {
        c.to_string()
    }
}

fn format_signed_i64(n: i64) -> String {
    if n > 0 { format!("+{n}") } else { n.to_string() }
}

fn format_rules_list(rules: &[ExplanationRule]) -> String {
    rules.iter().map(|r| r.as_str()).collect::<Vec<_>>().join(", ")
}

impl VerifyReport {
    /// Renders a human-readable cutover verification summary suitable for
    /// saving alongside the JSON report and reviewing before sign-off.
    pub fn to_text_summary(&self) -> String {
        let mut out = String::new();
        let status = if self.passed { "PASS" } else { "FAIL" };
        let _ = writeln!(out, "VisiBooks Cutover Verification Report");
        let _ = writeln!(out, "=====================================");
        let _ = writeln!(
            out,
            "Result:        {status} ({} unexplained difference(s), {} explained difference(s))",
            self.summary.unexplained_differences, self.summary.explained_differences
        );
        let _ = writeln!(out, "Verified at:   {}", self.verified_at.to_rfc3339());
        let _ = writeln!(
            out,
            "Company:       {} (Rails teams.id={} '{}' -> VisiBooks {})",
            self.company_name, self.rails_company_id, self.rails_company_name, self.company_id
        );
        let _ = writeln!(out);

        let _ = writeln!(out, "Summary");
        let _ = writeln!(out, "-------");
        let _ = writeln!(out, "Periods checked:           {}", self.summary.periods_checked);
        let _ = writeln!(out, "Accounts checked:          {}", self.summary.accounts_checked);
        let _ = writeln!(
            out,
            "Trial balance rows:        {}",
            self.summary.trial_balance_rows_checked
        );
        let _ = writeln!(out, "General ledger checks:     {}", self.summary.general_ledger_checks);
        let _ = writeln!(
            out,
            "AR aging currencies:       {}",
            self.summary.ar_aging_currencies_checked
        );
        let _ = writeln!(out, "Exact matches:             {}", self.summary.exact_matches);
        let _ = writeln!(out, "Explained differences:     {}", self.summary.explained_differences);
        let _ = writeln!(
            out,
            "Unexplained differences:   {}",
            self.summary.unexplained_differences
        );
        let _ = writeln!(out, "Not checked (not built):   {}", self.summary.not_checked_areas);
        let _ = writeln!(out);

        if !self.mapping_differences.is_empty() {
            let _ = writeln!(out, "Mapping Differences (UNEXPLAINED)");
            let _ = writeln!(out, "---------------------------------");
            for m in &self.mapping_differences {
                let _ = writeln!(out, "- [{}] {}: {}", m.kind, m.label, m.reason);
            }
            let _ = writeln!(out);
        }

        for p in &self.periods {
            let _ = writeln!(
                out,
                "Period: {} ({} .. {}) [Rails id={} -> Rust {}]",
                p.period_name, p.start_date, p.end_date, p.rails_period_id, p.rust_period_id
            );

            let tb = &p.trial_balance;
            let _ = writeln!(
                out,
                "  Trial Balance (as of {}): {} accounts compared ({} exact, {} explained, {} unexplained)",
                tb.as_of, tb.accounts_compared, tb.exact_matches, tb.explained_differences, tb.unexplained_differences
            );
            let _ = writeln!(
                out,
                "    Rails legacy totals:   Dr {:>12}  Cr {:>12}  (in_balance={})",
                tb.rails_legacy_totals.total_debits,
                tb.rails_legacy_totals.total_credits,
                tb.rails_legacy_totals.in_balance
            );
            let _ = writeln!(
                out,
                "    Rails rebuild totals:  Dr {:>12}  Cr {:>12}  (in_balance={})",
                tb.rails_rebuild_totals.total_debits,
                tb.rails_rebuild_totals.total_credits,
                tb.rails_rebuild_totals.in_balance
            );
            let _ = writeln!(
                out,
                "    Rust totals:           Dr {:>12}  Cr {:>12}  (in_balance={})",
                tb.rust_totals.total_debits, tb.rust_totals.total_credits, tb.rust_totals.in_balance
            );
            if let Some(td) = &tb.totals_difference {
                let tag = match td.classification {
                    DifferenceClassification::Explained => "EXPLAINED",
                    DifferenceClassification::Unexplained => "UNEXPLAINED",
                };
                if td.rules.is_empty() {
                    let _ = writeln!(
                        out,
                        "    [{tag}] Totals mismatch — {} (unexplained delta: Dr {}, Cr {})",
                        td.reason,
                        format_signed_cents(td.unexplained_debit_delta),
                        format_signed_cents(td.unexplained_credit_delta)
                    );
                } else {
                    let _ = writeln!(
                        out,
                        "    [{tag}] Totals differ from legacy Rails — rule(s): {}",
                        format_rules_list(&td.rules)
                    );
                }
            }
            for row in &tb.row_differences {
                let tag = match row.classification {
                    DifferenceClassification::Explained => "EXPLAINED",
                    DifferenceClassification::Unexplained => "UNEXPLAINED",
                };
                let _ = writeln!(
                    out,
                    "    [{tag}] Account {} {} (active={}):",
                    row.account_number, row.account_name, row.active
                );
                let _ = writeln!(
                    out,
                    "      Rails legacy:  Dr {:>12}  Cr {:>12}  Bal {:>12}",
                    row.rails_legacy.debit_total, row.rails_legacy.credit_total, row.rails_legacy.balance
                );
                let _ = writeln!(
                    out,
                    "      Rails rebuild: Dr {:>12}  Cr {:>12}  Bal {:>12}",
                    row.rails_under_rebuild_rules.debit_total,
                    row.rails_under_rebuild_rules.credit_total,
                    row.rails_under_rebuild_rules.balance
                );
                let _ = writeln!(
                    out,
                    "      Rust:          Dr {:>12}  Cr {:>12}  Bal {:>12}",
                    row.rust.debit_total, row.rust.credit_total, row.rust.balance
                );
                if row.rules.is_empty() {
                    let _ = writeln!(
                        out,
                        "      Unexplained delta (Rust - Rails rebuild): Dr {}  Cr {}  Bal {}",
                        format_signed_cents(row.unexplained_debit_delta),
                        format_signed_cents(row.unexplained_credit_delta),
                        format_signed_cents(row.unexplained_balance_delta)
                    );
                } else {
                    let _ = writeln!(out, "      Rule(s): {} ({})", format_rules_list(&row.rules), row.reason);
                }
            }

            let gl = &p.general_ledger;
            let _ = writeln!(
                out,
                "  General Ledger ({} .. {}): {} accounts compared ({} exact, {} explained, {} unexplained)",
                gl.from,
                gl.to,
                gl.accounts_compared,
                gl.exact_matches,
                gl.explained_differences,
                gl.unexplained_differences
            );
            for diff in &gl.account_differences {
                let tag = match diff.classification {
                    DifferenceClassification::Explained => "EXPLAINED",
                    DifferenceClassification::Unexplained => "UNEXPLAINED",
                };
                let _ = writeln!(
                    out,
                    "    [{tag}] Account {} {} (active={}):",
                    diff.account_number, diff.account_name, diff.active
                );
                let _ = writeln!(
                    out,
                    "      Rails legacy:  Open {:>12}  Dr {:>12}  Cr {:>12}  Close {:>12}  Lines {}",
                    diff.rails_legacy.opening_balance,
                    diff.rails_legacy.period_debits,
                    diff.rails_legacy.period_credits,
                    diff.rails_legacy.closing_balance,
                    diff.rails_legacy.line_count
                );
                let _ = writeln!(
                    out,
                    "      Rails rebuild: Open {:>12}  Dr {:>12}  Cr {:>12}  Close {:>12}  Lines {}",
                    diff.rails_under_rebuild_rules.opening_balance,
                    diff.rails_under_rebuild_rules.period_debits,
                    diff.rails_under_rebuild_rules.period_credits,
                    diff.rails_under_rebuild_rules.closing_balance,
                    diff.rails_under_rebuild_rules.line_count
                );
                let _ = writeln!(
                    out,
                    "      Rust:          Open {:>12}  Dr {:>12}  Cr {:>12}  Close {:>12}  Lines {}",
                    diff.rust.opening_balance,
                    diff.rust.period_debits,
                    diff.rust.period_credits,
                    diff.rust.closing_balance,
                    diff.rust.line_count
                );
                if diff.rules.is_empty() {
                    let _ = writeln!(
                        out,
                        "      Unexplained delta (Rust - Rails rebuild): Open {}  Dr {}  Cr {}  Close {}  Lines {}",
                        format_signed_cents(diff.unexplained_opening_delta),
                        format_signed_cents(diff.unexplained_debit_delta),
                        format_signed_cents(diff.unexplained_credit_delta),
                        format_signed_cents(diff.unexplained_closing_delta),
                        format_signed_i64(diff.unexplained_line_count_delta)
                    );
                } else {
                    let _ = writeln!(
                        out,
                        "      Rule(s): {} ({})",
                        format_rules_list(&diff.rules),
                        diff.reason
                    );
                }
            }
            let _ = writeln!(out);
        }

        let _ = writeln!(
            out,
            "AR Aging (as of {}): {} currency group(s) compared ({} exact, {} explained, {} unexplained)",
            self.ar_aging.as_of,
            self.ar_aging.currencies_compared,
            self.ar_aging.exact_matches,
            self.ar_aging.explained_differences,
            self.ar_aging.unexplained_differences
        );
        if self.ar_aging.issue_date_collapsed {
            let _ = writeln!(
                out,
                "  [WARNING] issue_date_collapsed: at least half of open invoices share one issue date"
            );
        }
        if let Some(tie) = &self.ar_aging.rust_control_tie_out {
            let tie_label = if tie.ties { "TIES" } else { "DIFFERS" };
            let _ = writeln!(
                out,
                "  Control account tie-out ({}, {}): Subledger net {} vs Control {} (diff {})",
                tie.currency,
                tie_label,
                tie.subledger_net_cents,
                tie.control_balance_cents,
                format_signed_cents(tie.difference_cents)
            );
        }
        for diff in &self.ar_aging.currency_differences {
            let tag = match diff.classification {
                DifferenceClassification::Explained => "EXPLAINED",
                DifferenceClassification::Unexplained => "UNEXPLAINED",
            };
            let _ = writeln!(out, "  [{tag}] Currency {}:", diff.currency);
            let _ = writeln!(
                out,
                "    Rails legacy:  Gross {:>12}  Unapplied {:>12}  Net {:>12}  Invoices {}",
                diff.rails_legacy.gross_balance_due_cents,
                diff.rails_legacy.unapplied_payments_cents,
                diff.rails_legacy.net_balance_cents,
                diff.rails_legacy.invoice_count
            );
            let _ = writeln!(
                out,
                "    Rails rebuild: Gross {:>12}  Unapplied {:>12}  Net {:>12}  Invoices {}",
                diff.rails_under_rebuild_rules.gross_balance_due_cents,
                diff.rails_under_rebuild_rules.unapplied_payments_cents,
                diff.rails_under_rebuild_rules.net_balance_cents,
                diff.rails_under_rebuild_rules.invoice_count
            );
            let _ = writeln!(
                out,
                "    Rust:          Gross {:>12}  Unapplied {:>12}  Net {:>12}  Invoices {}",
                diff.rust.gross_balance_due_cents,
                diff.rust.unapplied_payments_cents,
                diff.rust.net_balance_cents,
                diff.rust.invoice_count
            );
            if diff.rules.is_empty() {
                let _ = writeln!(
                    out,
                    "    Unexplained delta (Rust - Rails rebuild): Gross {}  Unapplied {}  Net {}  Invoices {}",
                    format_signed_cents(diff.unexplained_gross_delta),
                    format_signed_cents(diff.unexplained_unapplied_payments_delta),
                    format_signed_cents(diff.unexplained_net_delta),
                    format_signed_i64(diff.unexplained_invoice_count_delta)
                );
            } else {
                let _ = writeln!(out, "    Rule(s): {} ({})", format_rules_list(&diff.rules), diff.reason);
            }
        }
        let _ = writeln!(out);

        let _ = writeln!(out, "Not Checked (Pending Future Phases)");
        let _ = writeln!(out, "-----------------------------------");
        for item in &self.not_checked {
            let _ = writeln!(out, "- {} [{}]: {}", item.area, item.status, item.reason);
        }

        out
    }
}

fn append_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut os: OsString = path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

/// Resolves the `(json_path, text_summary_path)` pair from a CLI `--output`
/// argument and an optional explicit `--summary-output` override.
///
/// - Existing directory (or path ending in `/` or `\`): `<dir>/verify-report.json`
///   and `<dir>/verify-report.txt`.
/// - Path ending in `.json`: `<path>` and `<path-stem>.txt`.
/// - Path ending in `.txt`: `<path-stem>.json` and `<path>`.
/// - Any other path prefix (e.g. `cutover/company-42`): `<prefix>.json` and
///   `<prefix>.txt`.
pub fn resolve_output_paths(out: &Path, summary_out: Option<&Path>) -> (PathBuf, PathBuf) {
    let raw = out.to_string_lossy();
    let ends_with_sep = raw.ends_with('/') || raw.ends_with(std::path::MAIN_SEPARATOR);
    let (json_path, default_text_path) = if out.is_dir() || ends_with_sep {
        (out.join("verify-report.json"), out.join("verify-report.txt"))
    } else if out.extension().and_then(|e| e.to_str()) == Some("json") {
        (out.to_path_buf(), out.with_extension("txt"))
    } else if out.extension().and_then(|e| e.to_str()) == Some("txt") {
        (out.with_extension("json"), out.to_path_buf())
    } else {
        (append_suffix(out, ".json"), append_suffix(out, ".txt"))
    };

    let text_path = summary_out.map(Path::to_path_buf).unwrap_or(default_text_path);
    (json_path, text_path)
}

/// Writes both the pretty-printed JSON report and the human-readable text
/// summary to disk, creating parent directories if needed.
pub fn write_verify_outputs(
    report: &VerifyReport,
    out: &Path,
    summary_out: Option<&Path>,
) -> anyhow::Result<(PathBuf, PathBuf)> {
    let (json_path, text_path) = resolve_output_paths(out, summary_out);

    for path in [&json_path, &text_path] {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent).with_context(|| format!("create output directory {}", parent.display()))?;
        }
    }

    let mut json = serde_json::to_string_pretty(report).context("serialize verification report JSON")?;
    json.push('\n');
    std::fs::write(&json_path, json)
        .with_context(|| format!("write verification JSON report to {}", json_path.display()))?;

    let summary = report.to_text_summary();
    std::fs::write(&text_path, summary)
        .with_context(|| format!("write verification text summary to {}", text_path.display()))?;

    Ok((json_path, text_path))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(y: i32, m: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, day).unwrap()
    }

    #[test]
    fn resolves_output_paths_for_json_prefix_txt_and_dir() {
        let (j, t) = resolve_output_paths(Path::new("/tmp/cutover/co-42.json"), None);
        assert_eq!(j, PathBuf::from("/tmp/cutover/co-42.json"));
        assert_eq!(t, PathBuf::from("/tmp/cutover/co-42.txt"));

        let (j, t) = resolve_output_paths(Path::new("/tmp/cutover/co-42"), None);
        assert_eq!(j, PathBuf::from("/tmp/cutover/co-42.json"));
        assert_eq!(t, PathBuf::from("/tmp/cutover/co-42.txt"));

        let (j, t) = resolve_output_paths(Path::new("/tmp/cutover/"), None);
        assert_eq!(j, PathBuf::from("/tmp/cutover/verify-report.json"));
        assert_eq!(t, PathBuf::from("/tmp/cutover/verify-report.txt"));

        let (j, t) = resolve_output_paths(
            Path::new("/tmp/cutover/co-42.json"),
            Some(Path::new("/tmp/notes/summary.txt")),
        );
        assert_eq!(j, PathBuf::from("/tmp/cutover/co-42.json"));
        assert_eq!(t, PathBuf::from("/tmp/notes/summary.txt"));
    }

    #[test]
    fn classifies_exact_explained_and_unexplained_tb_differences() {
        let legacy = TrialBalanceAmounts {
            debit_total: Cents(10_000),
            credit_total: Cents::ZERO,
            balance: Cents(10_000),
        };
        let with_rev = TrialBalanceAmounts {
            debit_total: Cents(15_000),
            credit_total: Cents(5_000),
            balance: Cents(10_000),
        };
        let with_inact = legacy;
        let rebuild = with_rev;

        // Exact match with legacy
        assert_eq!(
            classify_tb_difference(&legacy, &with_rev, &with_inact, &rebuild, &legacy, None),
            None
        );

        // Explained by reversals_on_own_date
        let (cls, rules, _) =
            classify_tb_difference(&legacy, &with_rev, &with_inact, &rebuild, &with_rev, None).unwrap();
        assert_eq!(cls, DifferenceClassification::Explained);
        assert_eq!(rules, vec![ExplanationRule::ReversalsOnOwnDate]);

        // Tampered Rust value -> unexplained
        let tampered = TrialBalanceAmounts {
            debit_total: Cents(15_100),
            credit_total: Cents(5_000),
            balance: Cents(10_100),
        };
        let (cls, rules, _) =
            classify_tb_difference(&legacy, &with_rev, &with_inact, &rebuild, &tampered, None).unwrap();
        assert_eq!(cls, DifferenceClassification::Unexplained);
        assert!(rules.is_empty());
    }

    #[test]
    fn classifies_combined_inactive_and_reversal_difference() {
        let zero = TrialBalanceAmounts::default();
        let posted_only = TrialBalanceAmounts {
            debit_total: Cents(10_000),
            credit_total: Cents::ZERO,
            balance: Cents(10_000),
        };
        let posted_and_rev = TrialBalanceAmounts {
            debit_total: Cents(12_000),
            credit_total: Cents(2_000),
            balance: Cents(10_000),
        };

        // Inactive account with both normal and reversed lines:
        // legacy = 0, with_reversals = 0 (still inactive), with_inactive = posted_only, rebuild = posted_and_rev
        let (cls, rules, _) =
            classify_tb_difference(&zero, &zero, &posted_only, &posted_and_rev, &posted_and_rev, None).unwrap();
        assert_eq!(cls, DifferenceClassification::Explained);
        assert_eq!(
            rules,
            vec![
                ExplanationRule::ReversalsOnOwnDate,
                ExplanationRule::InactiveAccountsRetained
            ]
        );
    }

    #[test]
    fn rails_trial_balance_and_gl_follow_legacy_vs_rebuild_rules() {
        let cash = RailsAccount {
            id: 1,
            number: "1000".into(),
            name: "Cash".into(),
            account_type: Some(AccountType::Asset),
            normal_balance: Some(NormalBalance::Debit),
            active: true,
        };
        let old_rev = RailsAccount {
            id: 2,
            number: "4000".into(),
            name: "Legacy Sales".into(),
            account_type: Some(AccountType::Revenue),
            normal_balance: Some(NormalBalance::Credit),
            active: false,
        };
        let accts = HashMap::from([(1, &cash), (2, &old_rev)]);
        let lines = vec![
            // Normal posted entry in Jan
            RailsJournalLine {
                account_id: 1,
                entry_date: d(2026, 1, 5),
                status: RAILS_STATUS_POSTED,
                entry_type: 0,
                debit: Cents(50_000),
                credit: Cents::ZERO,
                has_period: true,
            },
            RailsJournalLine {
                account_id: 2,
                entry_date: d(2026, 1, 5),
                status: RAILS_STATUS_POSTED,
                entry_type: 0,
                debit: Cents::ZERO,
                credit: Cents(50_000),
                has_period: true,
            },
            // Reversed entry in Jan, void-reversed in Feb
            RailsJournalLine {
                account_id: 1,
                entry_date: d(2026, 1, 20),
                status: RAILS_STATUS_REVERSED,
                entry_type: 0,
                debit: Cents(10_000),
                credit: Cents::ZERO,
                has_period: true,
            },
            RailsJournalLine {
                account_id: 1,
                entry_date: d(2026, 2, 3),
                status: RAILS_STATUS_POSTED,
                entry_type: RAILS_ENTRY_TYPE_REVERSING,
                debit: Cents::ZERO,
                credit: Cents(10_000),
                has_period: true,
            },
        ];

        // Legacy TB as of Jan 31: drops inactive account 2, excludes reversed entry -> unbalanced!
        let tb_legacy = compute_rails_trial_balance(&accts, &lines, d(2026, 1, 31), false, false).unwrap();
        assert_eq!(tb_legacy.rows.len(), 1);
        assert_eq!(tb_legacy.rows[&1].debit_total, Cents(50_000));
        assert!(!tb_legacy.totals.in_balance);

        // Rebuild TB as of Jan 31: keeps inactive account 2, includes reversed original on Jan 20.
        let tb_rebuild = compute_rails_trial_balance(&accts, &lines, d(2026, 1, 31), true, true).unwrap();
        assert_eq!(tb_rebuild.rows.len(), 2);
        assert_eq!(tb_rebuild.rows[&1].debit_total, Cents(60_000));
        assert_eq!(tb_rebuild.rows[&2].credit_total, Cents(50_000));

        // GL for Cash in Feb: legacy has opening 50_000 and 0 lines; rebuild has opening 60_000, Cr 10_000, closing 50_000, 1 line.
        let cash_lines: Vec<RailsJournalLine> = lines.iter().copied().filter(|l| l.account_id == 1).collect();
        let gl_legacy = compute_rails_general_ledger(&cash, &cash_lines, d(2026, 2, 1), d(2026, 2, 28), false).unwrap();
        assert_eq!(gl_legacy.opening_balance, Cents(50_000));
        assert_eq!(gl_legacy.closing_balance, Cents(50_000));
        assert_eq!(gl_legacy.line_count, 0);

        let gl_rebuild = compute_rails_general_ledger(&cash, &cash_lines, d(2026, 2, 1), d(2026, 2, 28), true).unwrap();
        assert_eq!(gl_rebuild.opening_balance, Cents(60_000));
        assert_eq!(gl_rebuild.period_credits, Cents(10_000));
        assert_eq!(gl_rebuild.closing_balance, Cents(50_000));
        assert_eq!(gl_rebuild.line_count, 1);
    }
}
