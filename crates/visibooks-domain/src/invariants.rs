//! Ledger invariant checks: assertions about whether a company's books can be
//! trusted, independent of workload.
//!
//! Every check answers with structured evidence and a fix hint, never a bare
//! boolean. Pure rules live here with no I/O and no clock; feature areas supply
//! the database queries and register into the server's isolated check runner.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::Cents;
use crate::account::AccountSubType;
use crate::ledger::{AccountTotals, EntryStatus, LedgerError, PostedLine, Side};
use crate::settings::AccountingBasis;

/// Canonical check names matching the VisiBooks invariant catalog.
pub const CHECK_TRIAL_BALANCE_TIES: &str = "trial_balance_ties";
pub const CHECK_SUBLEDGER_MATCHES_CONTROL: &str = "subledger_matches_control";
pub const CHECK_VENDORS_HOLD_CREDIT: &str = "vendors_hold_credit";
pub const CHECK_APPLIED_PAYMENTS_REACHED_THE_LEDGER: &str = "applied_payments_reached_the_ledger";
pub const CHECK_CLEARING_COMES_BACK_TO_ZERO: &str = "clearing_comes_back_to_zero";
pub const CHECK_INVENTORY_TIES_TO_ITS_MOVEMENTS: &str = "inventory_ties_to_its_movements";
pub const CHECK_NOTHING_IS_ISSUED_FROM_AN_EMPTY_SHELF: &str = "nothing_is_issued_from_an_empty_shelf";
pub const CHECK_BALANCES_VISIBLE_IN_REPORTS: &str = "balances_visible_in_reports";
pub const CHECK_FUNDED_ACCOUNTS_HAVE_FEEDS: &str = "funded_accounts_have_feeds";
pub const CHECK_FEEDS_ARE_CURRENT: &str = "feeds_are_current";
pub const CHECK_PENDING_ROWS_CAN_POST: &str = "pending_rows_can_post";
pub const CHECK_PROVIDER_AGREES_WITH_THE_ROW: &str = "provider_agrees_with_the_row";
pub const CHECK_DISPUTES_GET_SETTLED: &str = "disputes_get_settled";
pub const CHECK_BLOCKED_DOCUMENTS_GET_LOOKED_AT: &str = "blocked_documents_get_looked_at";
pub const CHECK_BASIS_MATCHES_THE_BOOKS: &str = "basis_matches_the_books";
pub const CHECK_CONTACTS_ARE_DISTINCT: &str = "contacts_are_distinct";
pub const CHECK_INTERCOMPANY_BALANCES_AGREE: &str = "intercompany_balances_agree";
pub use crate::balance_check::CHECK_STATEMENT_BALANCE_CHECKS;
pub use crate::feed_health::{CHECK_BALANCE_CHECK_UNAVAILABLE, CHECK_BANK_BALANCE_DRIFT, CHECK_DISCONNECTED_FEED};
pub use crate::ledger_checks::{
    CHECK_DUPLICATE_TRANSACTIONS, CHECK_LEAF_ONLY_POSTING, CHECK_ONE_CURRENCY_PER_ACCOUNT, CHECK_UNUSED_ACCOUNTS,
    CHECK_YEAR_END_CLOSE_ZEROES_PL,
};

/// Severity of an invariant failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    /// The books are wrong now.
    Critical,
    /// The books are at risk of becoming wrong.
    Warning,
}

impl Severity {
    pub fn as_str(self) -> &'static str {
        match self {
            Severity::Critical => "critical",
            Severity::Warning => "warning",
        }
    }
}

/// One finding produced when an invariant check fails.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckFailure {
    pub check: String,
    pub severity: Severity,
    pub summary: String,
    pub evidence: Value,
    pub fix_hint: String,
}

/// A check that could not complete because it raised an error.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckError {
    pub check: String,
    pub error: String,
}

/// A registered check that did not run (either its backing feature has not
/// landed yet, runtime preconditions were not met, or it is an optional check
/// disabled for this company).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkippedCheck {
    pub check: String,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue: Option<u32>,
}

/// Outcome of running a single invariant check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckOutcome {
    /// Check passed with no findings.
    Passed,
    /// Check found one or more invariant violations.
    Failed(Vec<CheckFailure>),
    /// Check did not run (backing feature not yet available, runtime
    /// precondition unmet, or optional check disabled for this company).
    Skipped { reason: String, issue: Option<u32> },
    /// Check raised an unexpected error and was isolated from the other checks.
    Errored(String),
}

impl CheckOutcome {
    /// Returns [`CheckOutcome::Failed`] containing a single failure.
    pub fn failed(failure: CheckFailure) -> Self {
        CheckOutcome::Failed(vec![failure])
    }

    /// Converts a list of failures into [`CheckOutcome::Passed`] when empty or
    /// [`CheckOutcome::Failed`] when non-empty.
    pub fn from_failures(failures: Vec<CheckFailure>) -> Self {
        if failures.is_empty() {
            CheckOutcome::Passed
        } else {
            CheckOutcome::Failed(failures)
        }
    }
}

/// Company identified in an [`InvariantReport`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReportEntity {
    pub id: Uuid,
    pub name: String,
}

/// Metadata attached to an [`InvariantReport`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReportMeta {
    pub generated_at: DateTime<Utc>,
}

/// Complete output of `ledger.check_invariants`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InvariantReport {
    pub entity: ReportEntity,
    /// True when there are no `critical` failures.
    pub ok: bool,
    /// True when there are no failures at all (`critical` or `warning`).
    pub clean: bool,
    pub critical_count: usize,
    pub warning_count: usize,
    pub failures: Vec<CheckFailure>,
    pub passed: Vec<String>,
    pub skipped: Vec<SkippedCheck>,
    pub errored: Vec<CheckError>,
    pub meta: ReportMeta,
}

impl InvariantReport {
    /// Builds a report from an ordered stream of `(check_name, outcome)` pairs.
    pub fn build(
        entity: ReportEntity,
        generated_at: DateTime<Utc>,
        outcomes: impl IntoIterator<Item = (String, CheckOutcome)>,
    ) -> Self {
        let mut failures = Vec::new();
        let mut passed = Vec::new();
        let mut skipped = Vec::new();
        let mut errored = Vec::new();

        for (check, outcome) in outcomes {
            match outcome {
                CheckOutcome::Passed => passed.push(check),
                CheckOutcome::Failed(mut found) => {
                    if found.is_empty() {
                        passed.push(check);
                    } else {
                        failures.append(&mut found);
                    }
                }
                CheckOutcome::Skipped { reason, issue } => {
                    skipped.push(SkippedCheck { check, reason, issue });
                }
                CheckOutcome::Errored(error) => {
                    errored.push(CheckError { check, error });
                }
            }
        }

        let critical_count = failures.iter().filter(|f| f.severity == Severity::Critical).count();
        let warning_count = failures.iter().filter(|f| f.severity == Severity::Warning).count();
        let ok = critical_count == 0;
        let clean = failures.is_empty();

        Self {
            entity,
            ok,
            clean,
            critical_count,
            warning_count,
            failures,
            passed,
            skipped,
            errored,
            meta: ReportMeta { generated_at },
        }
    }
}

/// Pure input row describing one account and its aggregated posted debit/credit
/// totals, used by account-level invariant checks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountBalanceSnapshot {
    pub number: String,
    pub name: String,
    pub sub_type: Option<AccountSubType>,
    pub active: bool,
    pub totals: AccountTotals,
}

/// Formats integer [`Cents`] as dollars (e.g. `Cents(5000)` -> `"$50.00"`,
/// `Cents(-7500)` -> `"-$75.00"`) without floating-point arithmetic.
pub fn format_dollars(cents: Cents) -> String {
    let sign = if cents.is_negative() { "-" } else { "" };
    let abs = cents.0.unsigned_abs();
    format!("{sign}${}.{:02}", abs / 100, abs % 100)
}

/// `trial_balance_ties` (accrual): verifies that every posted or reversed
/// line in the ledger balances (`sum(debits) == sum(credits)`). This is the
/// same set of lines `report.trial_balance` reads, so a pass here means the
/// report ties. Draft lines are ignored.
pub fn check_trial_balance_ties(lines: &[PostedLine]) -> Result<CheckOutcome, LedgerError> {
    let (mut debits, mut credits) = (Cents::ZERO, Cents::ZERO);
    for line in lines.iter().filter(|l| l.status != EntryStatus::Draft) {
        let total = match line.side {
            Side::Debit => &mut debits,
            Side::Credit => &mut credits,
        };
        *total = total.checked_add(line.amount).ok_or(LedgerError::AmountOverflow)?;
    }
    if debits == credits {
        return Ok(CheckOutcome::Passed);
    }
    let difference = debits - credits;
    Ok(CheckOutcome::failed(CheckFailure {
        check: CHECK_TRIAL_BALANCE_TIES.to_owned(),
        severity: Severity::Critical,
        summary: format!("Accrual trial balance is out by {}", format_dollars(difference)),
        evidence: json!({
            "basis": "accrual",
            "debits_minor": debits,
            "credits_minor": credits,
            "difference_minor": difference,
        }),
        fix_hint: "A posted entry is unbalanced. Find it before trusting any report.".to_owned(),
    }))
}

/// `trial_balance_ties` (cash basis): verifies that the transformed cash-basis
/// lines balance (`sum(debits) == sum(credits)`).
pub fn check_cash_trial_balance_ties(lines: &[PostedLine]) -> Result<CheckOutcome, LedgerError> {
    let (mut debits, mut credits) = (Cents::ZERO, Cents::ZERO);
    for line in lines.iter().filter(|l| l.status != EntryStatus::Draft) {
        let total = match line.side {
            Side::Debit => &mut debits,
            Side::Credit => &mut credits,
        };
        *total = total.checked_add(line.amount).ok_or(LedgerError::AmountOverflow)?;
    }
    if debits == credits {
        return Ok(CheckOutcome::Passed);
    }
    let difference = debits - credits;
    Ok(CheckOutcome::failed(CheckFailure {
        check: CHECK_TRIAL_BALANCE_TIES.to_owned(),
        severity: Severity::Critical,
        summary: format!("Cash-basis trial balance is out by {}", format_dollars(difference)),
        evidence: json!({
            "basis": "cash",
            "debits_minor": debits,
            "credits_minor": credits,
            "difference_minor": difference,
        }),
        fix_hint: "Cash-basis lines do not balance. Inspect unapplied payments or AR/AP postings.".to_owned(),
    }))
}

/// Runs both accrual and cash-basis `trial_balance_ties` checks, returning
/// `Passed` only when both bases tie and collecting failures from both bases
/// otherwise.
pub fn check_trial_balance_ties_both(
    accrual_lines: &[PostedLine],
    cash_lines: &[PostedLine],
) -> Result<CheckOutcome, LedgerError> {
    let mut failures = Vec::new();
    if let CheckOutcome::Failed(mut f) = check_trial_balance_ties(accrual_lines)? {
        failures.append(&mut f);
    }
    if let CheckOutcome::Failed(mut f) = check_cash_trial_balance_ties(cash_lines)? {
        failures.append(&mut f);
    }
    Ok(CheckOutcome::from_failures(failures))
}

/// `balances_visible_in_reports`: flags inactive accounts carrying a non-zero
/// posted balance (`debit - credit`), which would be omitted from reports that
/// filter out inactive accounts.
pub fn check_balances_visible_in_reports(accounts: &[AccountBalanceSnapshot]) -> CheckOutcome {
    let mut hidden: Vec<(&str, &str, Cents)> = accounts
        .iter()
        .filter(|a| !a.active)
        .filter_map(|a| {
            let bal = a.totals.net_debit();
            (!bal.is_zero()).then_some((a.number.as_str(), a.name.as_str(), bal))
        })
        .collect();

    if hidden.is_empty() {
        return CheckOutcome::Passed;
    }

    hidden.sort_by(|a, b| (a.0, a.1).cmp(&(b.0, b.1)));

    let total: Cents = hidden.iter().map(|(_, _, bal)| *bal).sum();
    let evidence_accounts: Vec<Value> = hidden
        .iter()
        .map(|(number, name, bal)| {
            json!({
                "account": format!("{number} {name}"),
                "balance_minor": bal,
            })
        })
        .collect();

    CheckOutcome::failed(CheckFailure {
        check: CHECK_BALANCES_VISIBLE_IN_REPORTS.to_owned(),
        severity: Severity::Critical,
        summary: format!(
            "{} inactive account(s) carry a balance and are omitted from reports",
            hidden.len()
        ),
        evidence: json!({
            "accounts": evidence_accounts,
            "total_minor": total,
        }),
        fix_hint: "Reports exclude inactive accounts, so the balance sheet will not tie. \
                   Reactivate them, or clear the balance. Posting to an inactive account \
                   should not have been permitted."
            .to_owned(),
    })
}

/// `basis_matches_the_books`: warns when a company configured for cash-basis
/// reporting carries non-zero AR or AP balances.
pub fn check_basis_matches_the_books(
    default_basis: AccountingBasis,
    accounts: &[AccountBalanceSnapshot],
) -> CheckOutcome {
    if default_basis != AccountingBasis::Cash {
        return CheckOutcome::Passed;
    }

    let mut carried: Vec<(&str, &str, Cents)> = accounts
        .iter()
        .filter(|a| {
            matches!(
                a.sub_type,
                Some(AccountSubType::AccountsReceivable | AccountSubType::AccountsPayable)
            )
        })
        .filter_map(|a| {
            let bal = a.totals.net_credit().abs();
            (!bal.is_zero()).then_some((a.number.as_str(), a.name.as_str(), bal))
        })
        .collect();

    if carried.is_empty() {
        return CheckOutcome::Passed;
    }

    carried.sort_by(|a, b| (a.0, a.1).cmp(&(b.0, b.1)));

    let total: Cents = carried.iter().map(|(_, _, bal)| *bal).sum();
    let evidence_accounts: Vec<Value> = carried
        .iter()
        .map(|(number, name, bal)| {
            json!({
                "account": format!("{number} {name}"),
                "balance_minor": bal,
            })
        })
        .collect();

    CheckOutcome::failed(CheckFailure {
        check: CHECK_BASIS_MATCHES_THE_BOOKS.to_owned(),
        severity: Severity::Warning,
        summary: format!(
            "Reported on cash basis while carrying {} of AR/AP",
            format_dollars(total)
        ),
        evidence: json!({
            "basis": default_basis.as_str(),
            "accounts": evidence_accounts,
        }),
        fix_hint: "Receivables and payables do not belong on a cash-basis balance sheet. \
                   Confirm the basis against how this entity actually files — a blanket \
                   default is not evidence."
            .to_owned(),
    })
}

/// Pure inputs for [`check_subledger_matches_control`] comparing one control
/// account (AP or AR) against its document subledger (bills or invoices).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ControlTieOutInput {
    /// Human-readable control account label (e.g. `"2000 Accounts Payable"`).
    pub account_label: String,
    /// Subledger plural label (`"bills"` for AP, `"invoices"` for AR).
    pub subledger_label: &'static str,
    /// Net posted GL balance on the control account in its normal direction
    /// (`credits - debits` for AP; `debits - credits` for AR).
    pub ledger_minor: Cents,
    /// Sum of `balance_due_cents` across open documents (`balance_due_cents > 0`).
    pub open_documents_minor: Cents,
    /// Count of open documents (`balance_due_cents > 0`).
    pub open_documents_count: usize,
    /// Portion of `ledger_minor` originating from the active opening entry
    /// (`kind = 'opening'`, normal-direction net balance).
    pub from_opening_entry_minor: Cents,
    /// Sum of `balance_due_cents` across open documents with `journal_entry_id IS NULL`.
    pub documents_not_posted_minor: Cents,
    /// Count of open documents with `journal_entry_id IS NULL`.
    pub documents_not_posted_count: usize,
    /// Sum of unapplied posted debit-note (AP) or credit-note (AR) balances.
    pub unapplied_notes_minor: Cents,
    /// Sum of unapplied vendor credit held on account (AP only; zero for AR).
    pub held_as_credit_minor: Cents,
}

fn to_sentence(parts: &[String]) -> String {
    match parts {
        [] => String::new(),
        [only] => only.clone(),
        [first, second] => format!("{first} and {second}"),
        [init @ .., last] => format!("{}, and {last}", init.join(", ")),
    }
}

/// `subledger_matches_control` (issue #92 for AP; AR twin in #70/#73):
/// verifies that a control account's GL balance equals its subledger:
/// `subledger = open_documents - unapplied_notes - held_as_credit`.
///
/// When they disagree, decomposes the difference into:
/// - `from_opening_entry_minor`: opening lump with no documents behind it,
/// - `documents_not_posted_minor` / `documents_not_posted_count`: open
///   documents that never posted to the ledger,
/// - `held_as_credit_minor`: credit held by vendors on account,
/// - `unapplied_minor = (gl - opening) - (sub - unposted)`: genuinely
///   unapplied payments (negative = relieved in the ledger without being
///   applied; positive = applied without a ledger entry).
///
/// Severity: `critical` (blocks close) only when open documents never posted to
/// the ledger; otherwise `warning`. A control balance with no documents behind
/// it (an opening lump brought over at cutover, or a bank payment categorized to
/// the control account but not applied) is reported every close but does not
/// block it: an imported company's opening A/P can only be worked off.
pub fn check_subledger_matches_control(input: &ControlTieOutInput) -> Result<CheckOutcome, LedgerError> {
    let gl = input.ledger_minor;
    let sub = input
        .open_documents_minor
        .checked_sub(input.unapplied_notes_minor)
        .and_then(|v| v.checked_sub(input.held_as_credit_minor))
        .ok_or(LedgerError::AmountOverflow)?;

    if gl == sub {
        return Ok(CheckOutcome::Passed);
    }

    let difference = gl.checked_sub(sub).ok_or(LedgerError::AmountOverflow)?;
    let opening = input.from_opening_entry_minor;
    let unposted = input.documents_not_posted_minor;
    let unapplied_notes = input.unapplied_notes_minor;
    let held = input.held_as_credit_minor;

    let gl_ex_opening = gl.checked_sub(opening).ok_or(LedgerError::AmountOverflow)?;
    let sub_ex_unposted = sub.checked_sub(unposted).ok_or(LedgerError::AmountOverflow)?;
    let unapplied = gl_ex_opening
        .checked_sub(sub_ex_unposted)
        .ok_or(LedgerError::AmountOverflow)?;

    let label = input.subledger_label;
    let mut parts: Vec<String> = Vec::new();
    if !opening.is_zero() {
        parts.push(format!(
            "{} from the opening entry, which has no {label} behind it",
            format_dollars(opening)
        ));
    }
    if !unposted.is_zero() {
        parts.push(format!(
            "{} of open {label} never posted to the ledger",
            format_dollars(unposted)
        ));
    }
    if !held.is_zero() {
        parts.push(format!(
            "{} held by vendors as credit on account (see vendors_hold_credit)",
            format_dollars(held)
        ));
    }
    if !unapplied.is_zero() {
        let abs_unapplied = unapplied
            .0
            .checked_abs()
            .map(Cents)
            .ok_or(LedgerError::AmountOverflow)?;
        let direction = if unapplied.is_negative() {
            "relieved in the ledger without being applied"
        } else {
            "applied without a ledger entry"
        };
        parts.push(format!("{} {direction}", format_dollars(abs_unapplied)));
    }

    let fix_hint = if parts.is_empty() {
        format!("Payments are posting to the control account without being applied to {label}.")
    } else {
        format!(
            "Made up of {}. Only the last is a reconciling item — \
             the opening lump can only be worked off, and unposted documents need posting, not matching.",
            to_sentence(&parts)
        )
    };

    Ok(CheckOutcome::failed(CheckFailure {
        check: CHECK_SUBLEDGER_MATCHES_CONTROL.to_owned(),
        severity: if unposted.is_zero() {
            Severity::Warning
        } else {
            Severity::Critical
        },
        summary: format!(
            "{} is {} away from its {label}",
            input.account_label,
            format_dollars(difference)
        ),
        evidence: json!({
            "account": input.account_label,
            "subledger": label,
            "ledger_minor": gl,
            "subledger_minor": sub,
            "difference_minor": difference,
            "open_documents": input.open_documents_count,
            "from_opening_entry_minor": opening,
            "documents_not_posted_minor": unposted,
            "documents_not_posted_count": input.documents_not_posted_count,
            "unapplied_credit_notes_minor": unapplied_notes,
            "held_as_credit_minor": held,
            "unapplied_minor": unapplied,
        }),
        fix_hint,
    }))
}

/// Reason recorded on [`SkippedCheck`] when an optional invariant check is off
/// for the company.
pub const SKIP_REASON_DISABLED_FOR_COMPANY: &str = "disabled_for_company";

/// Optional invariant checks that are off by default per company and must be
/// opted into via `company_settings.enabled_optional_checks`.
pub const OPTIONAL_CHECKS: &[&str] = &[CHECK_UNUSED_ACCOUNTS];

/// Validates and normalizes `company_settings.enabled_optional_checks`.
///
/// Every entry must match a check in [`OPTIONAL_CHECKS`]. Returns a sorted,
/// deduplicated list so storage and event diffs are canonical.
pub fn validate_enabled_optional_checks(checks: &[String]) -> Result<Vec<String>, String> {
    let mut normalized = std::collections::BTreeSet::new();
    for raw in checks {
        let name = raw.as_str();
        if !OPTIONAL_CHECKS.contains(&name) {
            return Err(format!(
                "unknown optional check {:?}; available optional checks: {}",
                raw,
                OPTIONAL_CHECKS.join(", ")
            ));
        }
        normalized.insert(name.to_owned());
    }
    Ok(normalized.into_iter().collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use proptest::prelude::*;

    fn d(year: i32, month: u32, day: u32) -> chrono::NaiveDate {
        chrono::NaiveDate::from_ymd_opt(year, month, day).unwrap()
    }

    fn ts() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 3, 15, 10, 0, 0).unwrap()
    }

    fn acc(n: u128) -> Uuid {
        Uuid::from_u128(n)
    }

    fn snapshot(
        id: Uuid,
        number: &str,
        name: &str,
        sub_type: Option<AccountSubType>,
        active: bool,
        debit: i64,
        credit: i64,
    ) -> AccountBalanceSnapshot {
        AccountBalanceSnapshot {
            number: number.to_owned(),
            name: name.to_owned(),
            sub_type,
            active,
            totals: AccountTotals {
                account_id: id,
                debit: Cents(debit),
                credit: Cents(credit),
            },
        }
    }

    #[test]
    fn format_dollars_handles_positive_negative_and_zero() {
        assert_eq!(format_dollars(Cents(0)), "$0.00");
        assert_eq!(format_dollars(Cents(5)), "$0.05");
        assert_eq!(format_dollars(Cents(5000)), "$50.00");
        assert_eq!(format_dollars(Cents(-7500)), "-$75.00");
        assert_eq!(format_dollars(Cents(-1)), "-$0.01");
    }

    #[test]
    fn trial_balance_ties_passes_empty_and_balanced_lines() {
        assert_eq!(check_trial_balance_ties(&[]).unwrap(), CheckOutcome::Passed);

        let lines = vec![
            PostedLine {
                account_id: acc(1),
                side: Side::Debit,
                amount: Cents(5000),
                date: d(2026, 3, 10),
                status: EntryStatus::Posted,
                entry_type: crate::ledger::EntryType::Standard,
            },
            PostedLine {
                account_id: acc(2),
                side: Side::Credit,
                amount: Cents(5000),
                date: d(2026, 3, 10),
                status: EntryStatus::Posted,
                entry_type: crate::ledger::EntryType::Standard,
            },
        ];
        assert_eq!(check_trial_balance_ties(&lines).unwrap(), CheckOutcome::Passed);
        assert_eq!(check_cash_trial_balance_ties(&lines).unwrap(), CheckOutcome::Passed);
        assert_eq!(
            check_trial_balance_ties_both(&lines, &lines).unwrap(),
            CheckOutcome::Passed
        );
    }

    #[test]
    fn cash_trial_balance_ties_reports_critical_failure_with_cash_evidence() {
        let balanced = vec![
            PostedLine {
                account_id: acc(1),
                side: Side::Debit,
                amount: Cents(5_000),
                date: d(2026, 3, 10),
                status: EntryStatus::Posted,
                entry_type: crate::ledger::EntryType::Standard,
            },
            PostedLine {
                account_id: acc(2),
                side: Side::Credit,
                amount: Cents(5_000),
                date: d(2026, 3, 10),
                status: EntryStatus::Posted,
                entry_type: crate::ledger::EntryType::Standard,
            },
        ];
        let unbalanced_cash = vec![PostedLine {
            account_id: acc(1),
            side: Side::Debit,
            amount: Cents(2_500),
            date: d(2026, 3, 10),
            status: EntryStatus::Posted,
            entry_type: crate::ledger::EntryType::Standard,
        }];

        let CheckOutcome::Failed(failures) = check_trial_balance_ties_both(&balanced, &unbalanced_cash).unwrap() else {
            panic!("expected unbalanced cash trial balance to fail");
        };
        assert_eq!(failures.len(), 1);
        assert_eq!(failures[0].check, CHECK_TRIAL_BALANCE_TIES);
        assert_eq!(failures[0].severity, Severity::Critical);
        assert_eq!(failures[0].summary, "Cash-basis trial balance is out by $25.00");
        assert_eq!(
            failures[0].evidence,
            json!({
                "basis": "cash",
                "debits_minor": 2_500,
                "credits_minor": 0,
                "difference_minor": 2_500,
            })
        );
    }

    #[test]
    fn trial_balance_ties_reports_critical_failure_with_evidence_when_unbalanced() {
        let lines = vec![
            PostedLine {
                account_id: acc(1),
                side: Side::Debit,
                amount: Cents(10_000),
                date: d(2026, 3, 10),
                status: EntryStatus::Posted,
                entry_type: crate::ledger::EntryType::Standard,
            },
            PostedLine {
                account_id: acc(2),
                side: Side::Credit,
                amount: Cents(7_500),
                date: d(2026, 3, 10),
                status: EntryStatus::Posted,
                entry_type: crate::ledger::EntryType::Standard,
            },
        ];
        let CheckOutcome::Failed(failures) = check_trial_balance_ties(&lines).unwrap() else {
            panic!("expected unbalanced trial balance to fail");
        };
        assert_eq!(failures.len(), 1);
        let f = &failures[0];
        assert_eq!(f.check, CHECK_TRIAL_BALANCE_TIES);
        assert_eq!(f.severity, Severity::Critical);
        assert_eq!(f.summary, "Accrual trial balance is out by $25.00");
        assert_eq!(
            f.evidence,
            json!({
                "basis": "accrual",
                "debits_minor": 10_000,
                "credits_minor": 7_500,
                "difference_minor": 2_500,
            })
        );
        assert!(f.fix_hint.contains("unbalanced"));
    }

    #[test]
    fn balances_visible_in_reports_catches_inactive_account_with_balance() {
        let accounts = vec![
            snapshot(acc(1), "5000", "COGS", Some(AccountSubType::Cogs), true, 7_500, 0),
            snapshot(acc(2), "1010", "Checking", Some(AccountSubType::Bank), false, 0, 7_500),
            snapshot(
                acc(3),
                "1020",
                "Closed Zero",
                Some(AccountSubType::Bank),
                false,
                500,
                500,
            ),
        ];

        let CheckOutcome::Failed(failures) = check_balances_visible_in_reports(&accounts) else {
            panic!("expected failure for inactive account carrying a balance");
        };
        assert_eq!(failures.len(), 1);
        let f = &failures[0];
        assert_eq!(f.check, CHECK_BALANCES_VISIBLE_IN_REPORTS);
        assert_eq!(f.severity, Severity::Critical);
        assert_eq!(
            f.summary,
            "1 inactive account(s) carry a balance and are omitted from reports"
        );
        assert_eq!(
            f.evidence,
            json!({
                "accounts": [{ "account": "1010 Checking", "balance_minor": -7_500 }],
                "total_minor": -7_500,
            })
        );
        assert!(f.fix_hint.contains("Reactivate them"));
    }

    #[test]
    fn balances_visible_in_reports_passes_when_inactive_accounts_have_zero_balance() {
        let accounts = vec![
            snapshot(acc(1), "1010", "Checking", Some(AccountSubType::Bank), true, 5_000, 0),
            snapshot(
                acc(2),
                "1020",
                "Old Bank",
                Some(AccountSubType::Bank),
                false,
                1_000,
                1_000,
            ),
        ];
        assert_eq!(check_balances_visible_in_reports(&accounts), CheckOutcome::Passed);
    }

    #[test]
    fn basis_matches_the_books_warns_on_cash_basis_with_ar_or_ap_balance() {
        let accounts = vec![
            snapshot(
                acc(1),
                "2000",
                "Accounts Payable",
                Some(AccountSubType::AccountsPayable),
                true,
                0,
                4_000,
            ),
            snapshot(
                acc(2),
                "1100",
                "Accounts Receivable",
                Some(AccountSubType::AccountsReceivable),
                true,
                2_500,
                0,
            ),
            snapshot(acc(3), "1010", "Checking", Some(AccountSubType::Bank), true, 10_000, 0),
        ];

        // Accrual basis passes even with AR/AP balances.
        assert_eq!(
            check_basis_matches_the_books(AccountingBasis::Accrual, &accounts),
            CheckOutcome::Passed
        );

        // Cash basis warns with both accounts sorted by number.
        let CheckOutcome::Failed(failures) = check_basis_matches_the_books(AccountingBasis::Cash, &accounts) else {
            panic!("expected warning for cash basis carrying AR/AP");
        };
        assert_eq!(failures.len(), 1);
        let f = &failures[0];
        assert_eq!(f.check, CHECK_BASIS_MATCHES_THE_BOOKS);
        assert_eq!(f.severity, Severity::Warning);
        assert_eq!(f.summary, "Reported on cash basis while carrying $65.00 of AR/AP");
        assert_eq!(
            f.evidence,
            json!({
                "basis": "cash",
                "accounts": [
                    { "account": "1100 Accounts Receivable", "balance_minor": 2_500 },
                    { "account": "2000 Accounts Payable", "balance_minor": 4_000 },
                ],
            })
        );
        assert!(f.fix_hint.contains("how this entity actually files"));
    }

    #[test]
    fn basis_matches_the_books_passes_on_cash_basis_when_arap_is_zero() {
        let accounts = vec![
            snapshot(
                acc(1),
                "2000",
                "Accounts Payable",
                Some(AccountSubType::AccountsPayable),
                true,
                4_000,
                4_000,
            ),
            snapshot(acc(2), "1010", "Checking", Some(AccountSubType::Bank), true, 10_000, 0),
        ];
        assert_eq!(
            check_basis_matches_the_books(AccountingBasis::Cash, &accounts),
            CheckOutcome::Passed
        );
    }

    #[test]
    fn report_build_sets_ok_clean_and_counts_accurately() {
        let entity = ReportEntity {
            id: acc(99),
            name: "Assert LLC".to_owned(),
        };

        // Warning only -> ok = true, clean = false.
        let warning_failure = CheckFailure {
            check: CHECK_BASIS_MATCHES_THE_BOOKS.to_owned(),
            severity: Severity::Warning,
            summary: "warn".to_owned(),
            evidence: json!({}),
            fix_hint: "fix".to_owned(),
        };
        let r_warn = InvariantReport::build(
            entity.clone(),
            ts(),
            vec![
                (CHECK_TRIAL_BALANCE_TIES.to_owned(), CheckOutcome::Passed),
                (
                    CHECK_BASIS_MATCHES_THE_BOOKS.to_owned(),
                    CheckOutcome::failed(warning_failure.clone()),
                ),
                (
                    CHECK_CONTACTS_ARE_DISTINCT.to_owned(),
                    CheckOutcome::Skipped {
                        reason: "not yet implemented".to_owned(),
                        issue: Some(67),
                    },
                ),
            ],
        );
        assert!(r_warn.ok);
        assert!(!r_warn.clean);
        assert_eq!(r_warn.critical_count, 0);
        assert_eq!(r_warn.warning_count, 1);
        assert_eq!(r_warn.passed, vec![CHECK_TRIAL_BALANCE_TIES]);
        assert_eq!(r_warn.skipped.len(), 1);
        assert_eq!(r_warn.skipped[0].issue, Some(67));
        assert!(r_warn.errored.is_empty());

        // Critical + warning + errored -> ok = false, clean = false.
        let critical_failure = CheckFailure {
            check: CHECK_BALANCES_VISIBLE_IN_REPORTS.to_owned(),
            severity: Severity::Critical,
            summary: "crit".to_owned(),
            evidence: json!({}),
            fix_hint: "fix".to_owned(),
        };
        let r_crit = InvariantReport::build(
            entity,
            ts(),
            vec![
                (
                    CHECK_TRIAL_BALANCE_TIES.to_owned(),
                    CheckOutcome::Errored("boom".to_owned()),
                ),
                (
                    CHECK_BALANCES_VISIBLE_IN_REPORTS.to_owned(),
                    CheckOutcome::failed(critical_failure),
                ),
                (
                    CHECK_BASIS_MATCHES_THE_BOOKS.to_owned(),
                    CheckOutcome::failed(warning_failure),
                ),
            ],
        );
        assert!(!r_crit.ok);
        assert!(!r_crit.clean);
        assert_eq!(r_crit.critical_count, 1);
        assert_eq!(r_crit.warning_count, 1);
        assert_eq!(r_crit.errored.len(), 1);
        assert_eq!(r_crit.errored[0].check, CHECK_TRIAL_BALANCE_TIES);
        assert_eq!(r_crit.errored[0].error, "boom");
    }

    proptest! {
        #[test]
        fn balanced_random_entries_always_pass_trial_balance_ties(
            entries in prop::collection::vec((1u128..12, 1u128..12, 1i64..1_000_000, 0u32..365), 0..80)
        ) {
            let mut lines = Vec::with_capacity(entries.len() * 2);
            let base = d(2026, 1, 1);
            for (dr, cr, amt, day_offset) in entries {
                let date = base + chrono::Duration::days(i64::from(day_offset));
                lines.push(PostedLine {
                    account_id: acc(dr),
                    side: Side::Debit,
                    amount: Cents(amt),
                    date,
                    status: EntryStatus::Posted,
                    entry_type: crate::ledger::EntryType::Standard,
                });
                lines.push(PostedLine {
                    account_id: acc(cr),
                    side: Side::Credit,
                    amount: Cents(amt),
                    date,
                    status: EntryStatus::Posted,
                    entry_type: crate::ledger::EntryType::Standard,
                });
            }
            prop_assert_eq!(check_trial_balance_ties(&lines).unwrap(), CheckOutcome::Passed);
        }

        #[test]
        fn unbalanced_lines_always_fail_with_exact_difference(
            debits in 1i64..1_000_000,
            credits in 1i64..1_000_000,
        ) {
            prop_assume!(debits != credits);
            let lines = vec![
                PostedLine {
                    account_id: acc(1),
                    side: Side::Debit,
                    amount: Cents(debits),
                    date: d(2026, 1, 1),
                    status: EntryStatus::Posted,
                    entry_type: crate::ledger::EntryType::Standard,
                },
                PostedLine {
                    account_id: acc(2),
                    side: Side::Credit,
                    amount: Cents(credits),
                    date: d(2026, 1, 1),
                    status: EntryStatus::Posted,
                    entry_type: crate::ledger::EntryType::Standard,
                },
            ];
            let CheckOutcome::Failed(failures) = check_trial_balance_ties(&lines).unwrap() else {
                prop_assert!(false, "expected failure");
                unreachable!();
            };
            prop_assert_eq!(failures.len(), 1);
            prop_assert_eq!(failures[0].severity, Severity::Critical);
            prop_assert_eq!(&failures[0].evidence["debits_minor"], &json!(debits));
            prop_assert_eq!(&failures[0].evidence["credits_minor"], &json!(credits));
            prop_assert_eq!(&failures[0].evidence["difference_minor"], &json!(debits - credits));
        }

        #[test]
        fn report_counts_and_flags_are_consistent(
            severities in prop::collection::vec(prop_oneof![Just(Severity::Critical), Just(Severity::Warning)], 0..20),
            pass_count in 0usize..10,
            error_count in 0usize..5,
            skip_count in 0usize..5,
        ) {
            let mut outcomes = Vec::new();
            for i in 0..pass_count {
                outcomes.push((format!("pass_{i}"), CheckOutcome::Passed));
            }
            for (i, sev) in severities.iter().copied().enumerate() {
                outcomes.push((
                    format!("fail_{i}"),
                    CheckOutcome::failed(CheckFailure {
                        check: format!("fail_{i}"),
                        severity: sev,
                        summary: "s".to_owned(),
                        evidence: json!({}),
                        fix_hint: "h".to_owned(),
                    }),
                ));
            }
            for i in 0..error_count {
                outcomes.push((format!("err_{i}"), CheckOutcome::Errored("e".to_owned())));
            }
            for i in 0..skip_count {
                outcomes.push((
                    format!("skip_{i}"),
                    CheckOutcome::Skipped {
                        reason: "r".to_owned(),
                        issue: Some(15),
                    },
                ));
            }
            let report = InvariantReport::build(
                ReportEntity { id: acc(1), name: "Co".to_owned() },
                ts(),
                outcomes,
            );
            prop_assert_eq!(report.critical_count + report.warning_count, report.failures.len());
            prop_assert_eq!(report.ok, report.critical_count == 0);
            prop_assert_eq!(report.clean, report.failures.is_empty());
            prop_assert_eq!(report.passed.len(), pass_count);
            prop_assert_eq!(report.errored.len(), error_count);
            prop_assert_eq!(report.skipped.len(), skip_count);
        }

        #[test]
        fn control_tie_out_decomposition_always_sums_to_difference(
            gl in -10_000_000i64..10_000_000,
            open_docs in 0i64..10_000_000,
            opening in -5_000_000i64..5_000_000,
            unposted in 0i64..5_000_000,
            unapplied_notes in 0i64..2_000_000,
            held in 0i64..2_000_000,
        ) {
            let input = ControlTieOutInput {
                account_label: "2000 Accounts Payable".to_owned(),
                subledger_label: "bills",
                ledger_minor: Cents(gl),
                open_documents_minor: Cents(open_docs),
                open_documents_count: usize::from(open_docs > 0),
                from_opening_entry_minor: Cents(opening),
                documents_not_posted_minor: Cents(unposted),
                documents_not_posted_count: usize::from(unposted > 0),
                unapplied_notes_minor: Cents(unapplied_notes),
                held_as_credit_minor: Cents(held),
            };
            let sub = open_docs - unapplied_notes - held;
            let outcome = check_subledger_matches_control(&input).unwrap();
            if gl == sub {
                prop_assert_eq!(outcome, CheckOutcome::Passed);
            } else {
                let CheckOutcome::Failed(failures) = outcome else {
                    prop_assert!(false, "expected failure when gl != sub");
                    unreachable!();
                };
                prop_assert_eq!(failures.len(), 1);
                let ev = &failures[0].evidence;
                let diff = ev["difference_minor"].as_i64().unwrap();
                let ev_opening = ev["from_opening_entry_minor"].as_i64().unwrap();
                let ev_unposted = ev["documents_not_posted_minor"].as_i64().unwrap();
                let ev_unapplied = ev["unapplied_minor"].as_i64().unwrap();
                prop_assert_eq!(diff, gl - sub);
                prop_assert_eq!(ev_opening - ev_unposted + ev_unapplied, diff);
            }
        }
    }

    #[test]
    fn subledger_matches_control_passes_when_gl_equals_net_subledger() {
        // Exact match with posted bills.
        let matching = ControlTieOutInput {
            account_label: "2000 Accounts Payable".to_owned(),
            subledger_label: "bills",
            ledger_minor: Cents(100_000),
            open_documents_minor: Cents(100_000),
            open_documents_count: 1,
            from_opening_entry_minor: Cents::ZERO,
            documents_not_posted_minor: Cents::ZERO,
            documents_not_posted_count: 0,
            unapplied_notes_minor: Cents::ZERO,
            held_as_credit_minor: Cents::ZERO,
        };
        assert_eq!(
            check_subledger_matches_control(&matching).unwrap(),
            CheckOutcome::Passed
        );

        // Exact match when vendor credit held and unapplied debit notes explain negative/reduced GL.
        let with_credit_and_notes = ControlTieOutInput {
            account_label: "2000 Accounts Payable".to_owned(),
            subledger_label: "bills",
            ledger_minor: Cents(-6_000),
            open_documents_minor: Cents::ZERO,
            open_documents_count: 0,
            from_opening_entry_minor: Cents::ZERO,
            documents_not_posted_minor: Cents::ZERO,
            documents_not_posted_count: 0,
            unapplied_notes_minor: Cents(2_000),
            held_as_credit_minor: Cents(4_000),
        };
        assert_eq!(
            check_subledger_matches_control(&with_credit_and_notes).unwrap(),
            CheckOutcome::Passed
        );
    }

    #[test]
    fn subledger_matches_control_warns_without_blocking_when_no_unposted_documents() {
        // Opening A/P lump brought over at cutover plus a bank payment categorized to A/P
        // but never applied: reported, but not a close blocker.
        let input = ControlTieOutInput {
            account_label: "2000 Accounts Payable".to_owned(),
            subledger_label: "bills",
            ledger_minor: Cents(78_000),
            open_documents_minor: Cents(30_000),
            open_documents_count: 1,
            from_opening_entry_minor: Cents(90_000),
            documents_not_posted_minor: Cents::ZERO,
            documents_not_posted_count: 0,
            unapplied_notes_minor: Cents::ZERO,
            held_as_credit_minor: Cents::ZERO,
        };
        let CheckOutcome::Failed(failures) = check_subledger_matches_control(&input).unwrap() else {
            panic!("expected failure");
        };
        assert_eq!(failures[0].severity, Severity::Warning);
        assert_eq!(failures[0].evidence["unapplied_minor"], -42_000);
    }

    #[test]
    fn subledger_matches_control_decomposes_opening_unposted_held_and_unapplied() {
        // Mirrors Rails invariant_check_spec.rb: 90k opening, 30k posted bill, 12k unapplied bank debit, 4k unposted bill.
        let input = ControlTieOutInput {
            account_label: "2000 Accounts Payable".to_owned(),
            subledger_label: "bills",
            ledger_minor: Cents(108_000),
            open_documents_minor: Cents(34_000),
            open_documents_count: 2,
            from_opening_entry_minor: Cents(90_000),
            documents_not_posted_minor: Cents(4_000),
            documents_not_posted_count: 1,
            unapplied_notes_minor: Cents::ZERO,
            held_as_credit_minor: Cents::ZERO,
        };
        let CheckOutcome::Failed(failures) = check_subledger_matches_control(&input).unwrap() else {
            panic!("expected failure");
        };
        assert_eq!(failures.len(), 1);
        let f = &failures[0];
        assert_eq!(f.check, CHECK_SUBLEDGER_MATCHES_CONTROL);
        assert_eq!(f.severity, Severity::Critical);
        assert_eq!(f.summary, "2000 Accounts Payable is $740.00 away from its bills");
        assert_eq!(
            f.evidence,
            json!({
                "account": "2000 Accounts Payable",
                "subledger": "bills",
                "ledger_minor": 108_000,
                "subledger_minor": 34_000,
                "difference_minor": 74_000,
                "open_documents": 2,
                "from_opening_entry_minor": 90_000,
                "documents_not_posted_minor": 4_000,
                "documents_not_posted_count": 1,
                "unapplied_credit_notes_minor": 0,
                "held_as_credit_minor": 0,
                "unapplied_minor": -12_000,
            })
        );
        assert!(f.fix_hint.contains("$900.00 from the opening entry"));
        assert!(f.fix_hint.contains("$40.00 of open bills never posted to the ledger"));
        assert!(
            f.fix_hint
                .contains("$120.00 relieved in the ledger without being applied")
        );
        assert!(f.fix_hint.contains("Only the last is a reconciling item"));

        // Held vendor credit + unapplied payment.
        let with_held = ControlTieOutInput {
            account_label: "2000 Accounts Payable".to_owned(),
            subledger_label: "bills",
            ledger_minor: Cents(-4_000),
            open_documents_minor: Cents(12_000),
            open_documents_count: 1,
            from_opening_entry_minor: Cents::ZERO,
            documents_not_posted_minor: Cents::ZERO,
            documents_not_posted_count: 0,
            unapplied_notes_minor: Cents::ZERO,
            held_as_credit_minor: Cents(4_000),
        };
        let CheckOutcome::Failed(held_failures) = check_subledger_matches_control(&with_held).unwrap() else {
            panic!("expected failure");
        };
        let hf = &held_failures[0];
        assert_eq!(hf.evidence["held_as_credit_minor"], json!(4_000));
        assert_eq!(hf.evidence["unapplied_minor"], json!(-12_000));
        assert!(hf.fix_hint.contains("held by vendors as credit on account"));

        // Positive unapplied: applied in subledger without a ledger entry.
        let applied_without_gl = ControlTieOutInput {
            account_label: "2000 Accounts Payable".to_owned(),
            subledger_label: "bills",
            ledger_minor: Cents(100_000),
            open_documents_minor: Cents(40_000),
            open_documents_count: 1,
            from_opening_entry_minor: Cents::ZERO,
            documents_not_posted_minor: Cents::ZERO,
            documents_not_posted_count: 0,
            unapplied_notes_minor: Cents::ZERO,
            held_as_credit_minor: Cents::ZERO,
        };
        let CheckOutcome::Failed(aw_failures) = check_subledger_matches_control(&applied_without_gl).unwrap() else {
            panic!("expected failure");
        };
        assert_eq!(aw_failures[0].evidence["unapplied_minor"], json!(60_000));
        assert!(
            aw_failures[0]
                .fix_hint
                .contains("$600.00 applied without a ledger entry")
        );
    }

    #[test]
    fn validate_enabled_optional_checks_accepts_known_dedups_and_rejects_unknown() {
        assert_eq!(validate_enabled_optional_checks(&[]).unwrap(), Vec::<String>::new());
        assert_eq!(
            validate_enabled_optional_checks(&[CHECK_UNUSED_ACCOUNTS.to_owned()]).unwrap(),
            vec![CHECK_UNUSED_ACCOUNTS.to_owned()]
        );
        assert_eq!(
            validate_enabled_optional_checks(&[CHECK_UNUSED_ACCOUNTS.to_owned(), CHECK_UNUSED_ACCOUNTS.to_owned()])
                .unwrap(),
            vec![CHECK_UNUSED_ACCOUNTS.to_owned()]
        );

        for bad in ["not_a_check", CHECK_TRIAL_BALANCE_TIES, "", " unused_accounts "] {
            let err = validate_enabled_optional_checks(&[bad.to_owned()]).unwrap_err();
            assert!(err.contains("unknown optional check"), "unexpected error: {err}");
        }
    }

    #[test]
    fn skipped_check_omits_issue_when_none() {
        let disabled = SkippedCheck {
            check: CHECK_UNUSED_ACCOUNTS.to_owned(),
            reason: SKIP_REASON_DISABLED_FOR_COMPANY.to_owned(),
            issue: None,
        };
        let v = serde_json::to_value(&disabled).unwrap();
        assert_eq!(
            v,
            json!({
                "check": CHECK_UNUSED_ACCOUNTS,
                "reason": SKIP_REASON_DISABLED_FOR_COMPANY,
            })
        );
        let round_trip: SkippedCheck = serde_json::from_value(v).unwrap();
        assert_eq!(round_trip, disabled);
    }
}
