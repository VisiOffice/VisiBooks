//! Modular ledger invariant runner.
//!
//! Each check runs inside its own Postgres savepoint so a failing or
//! SQL-erroring check is isolated, rolled back cleanly, and reported in
//! `errored` without poisoning the transaction or hiding the other checks.
//!
//! Feature areas register their checks in [`DEFAULT_CHECKS`] as their data
//! models land, replacing the corresponding [`RegisteredCheck::NotYetAvailable`]
//! placeholder.

use std::future::Future;
use std::pin::Pin;

use chrono::{DateTime, Utc};
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::account::{AccountSubType, AccountType};
use visibooks_domain::invariants::{
    self as domain, AccountBalanceSnapshot, CHECK_APPLIED_PAYMENTS_REACHED_THE_LEDGER,
    CHECK_BALANCES_VISIBLE_IN_REPORTS, CHECK_BASIS_MATCHES_THE_BOOKS, CHECK_BLOCKED_DOCUMENTS_GET_LOOKED_AT,
    CHECK_CLEARING_COMES_BACK_TO_ZERO, CHECK_CONTACTS_ARE_DISTINCT, CHECK_DISPUTES_GET_SETTLED,
    CHECK_FEEDS_ARE_CURRENT, CHECK_FUNDED_ACCOUNTS_HAVE_FEEDS, CHECK_INTERCOMPANY_BALANCES_AGREE,
    CHECK_INVENTORY_TIES_TO_ITS_MOVEMENTS, CHECK_NOTHING_IS_ISSUED_FROM_AN_EMPTY_SHELF, CHECK_PENDING_ROWS_CAN_POST,
    CHECK_PROVIDER_AGREES_WITH_THE_ROW, CHECK_SUBLEDGER_MATCHES_CONTROL, CHECK_TRIAL_BALANCE_TIES,
    CHECK_VENDORS_HOLD_CREDIT, CheckOutcome, InvariantReport, ReportEntity,
};
use visibooks_domain::ledger::AccountTotals;
use visibooks_domain::settings::AccountingBasis;
use visibooks_store::{Tx, accounts, inventory, journal, reports, settings};

/// Read-only context supplied to each invariant check inside its savepoint.
pub struct CheckContext<'a> {
    pub tx: &'a mut Tx,
    pub company_id: Uuid,
    pub now: DateTime<Utc>,
}

pub type CheckFuture<'a> = Pin<Box<dyn Future<Output = anyhow::Result<CheckOutcome>> + Send + 'a>>;
pub type CheckFn = for<'a> fn(&'a mut CheckContext<'_>) -> CheckFuture<'a>;

/// One check registered with the invariant runner.
#[derive(Clone, Copy)]
pub enum RegisteredCheck {
    /// Active check whose backing tables and rules exist.
    Active { name: &'static str, run: CheckFn },
    /// Check from the VisiBooks catalog whose backing feature has not landed yet.
    NotYetAvailable {
        name: &'static str,
        issue: u32,
        reason: &'static str,
    },
}

impl RegisteredCheck {
    pub const fn name(&self) -> &'static str {
        match self {
            RegisteredCheck::Active { name, .. } | RegisteredCheck::NotYetAvailable { name, .. } => name,
        }
    }
}

/// Canonical ordered registry of all VisiBooks invariant checks.
///
/// Active checks run in isolated savepoints; checks whose features belong to
/// later phases are registered as [`RegisteredCheck::NotYetAvailable`] with the
/// tracking issue that will implement them.
pub const DEFAULT_CHECKS: &[RegisteredCheck] = &[
    RegisteredCheck::Active {
        name: CHECK_TRIAL_BALANCE_TIES,
        run: trial_balance_ties,
    },
    RegisteredCheck::NotYetAvailable {
        name: CHECK_SUBLEDGER_MATCHES_CONTROL,
        issue: 92,
        reason: "AP/AR subledgers are not yet available (AP tie-out in #92; AR in #70/#73)",
    },
    RegisteredCheck::NotYetAvailable {
        name: CHECK_VENDORS_HOLD_CREDIT,
        issue: 91,
        reason: "vendor payments and credit on account are not yet available",
    },
    RegisteredCheck::NotYetAvailable {
        name: CHECK_APPLIED_PAYMENTS_REACHED_THE_LEDGER,
        issue: 74,
        reason: "customer and vendor payment GL postings are not yet available (#74, #89)",
    },
    RegisteredCheck::NotYetAvailable {
        name: CHECK_CLEARING_COMES_BACK_TO_ZERO,
        issue: 58,
        reason: "payment clearing settlement is not yet available",
    },
    RegisteredCheck::Active {
        name: CHECK_INVENTORY_TIES_TO_ITS_MOVEMENTS,
        run: inventory_ties_to_its_movements,
    },
    RegisteredCheck::Active {
        name: CHECK_NOTHING_IS_ISSUED_FROM_AN_EMPTY_SHELF,
        run: nothing_is_issued_from_an_empty_shelf,
    },
    RegisteredCheck::Active {
        name: CHECK_BALANCES_VISIBLE_IN_REPORTS,
        run: balances_visible_in_reports,
    },
    RegisteredCheck::NotYetAvailable {
        name: CHECK_FUNDED_ACCOUNTS_HAVE_FEEDS,
        issue: 46,
        reason: "bank and card feeds are not yet available",
    },
    RegisteredCheck::NotYetAvailable {
        name: CHECK_FEEDS_ARE_CURRENT,
        issue: 46,
        reason: "bank and card feeds are not yet available",
    },
    RegisteredCheck::NotYetAvailable {
        name: CHECK_PENDING_ROWS_CAN_POST,
        issue: 48,
        reason: "imported feed transactions are not yet available",
    },
    RegisteredCheck::NotYetAvailable {
        name: CHECK_PROVIDER_AGREES_WITH_THE_ROW,
        issue: 46,
        reason: "bank and card feed syncs are not yet available",
    },
    RegisteredCheck::NotYetAvailable {
        name: CHECK_DISPUTES_GET_SETTLED,
        issue: 130,
        reason: "AP bill disputes belong to the Payvy boundary decision",
    },
    RegisteredCheck::NotYetAvailable {
        name: CHECK_BLOCKED_DOCUMENTS_GET_LOOKED_AT,
        issue: 130,
        reason: "AP blocked invoice documents belong to the Payvy boundary decision",
    },
    RegisteredCheck::Active {
        name: CHECK_BASIS_MATCHES_THE_BOOKS,
        run: basis_matches_the_books,
    },
    RegisteredCheck::NotYetAvailable {
        name: CHECK_CONTACTS_ARE_DISTINCT,
        issue: 67,
        reason: "contacts and duplicate detection are not yet available",
    },
    RegisteredCheck::NotYetAvailable {
        name: CHECK_INTERCOMPANY_BALANCES_AGREE,
        issue: 109,
        reason: "intercompany balance comparison and consolidation are not yet available",
    },
];

/// Runs [`DEFAULT_CHECKS`] against one company inside `tx`.
pub async fn run_default_checks(
    tx: &mut Tx,
    company_id: Uuid,
    entity_name: String,
    now: DateTime<Utc>,
) -> Result<InvariantReport, sqlx::Error> {
    run_checks(tx, company_id, entity_name, now, DEFAULT_CHECKS).await
}

/// Runs `checks` in order, isolating every active check in its own Postgres
/// savepoint so an error in one check never aborts or hides the remaining checks.
pub async fn run_checks(
    tx: &mut Tx,
    company_id: Uuid,
    entity_name: String,
    now: DateTime<Utc>,
    checks: &[RegisteredCheck],
) -> Result<InvariantReport, sqlx::Error> {
    let mut outcomes = Vec::with_capacity(checks.len());

    for check in checks {
        match *check {
            RegisteredCheck::NotYetAvailable { name, issue, reason } => {
                outcomes.push((
                    name.to_owned(),
                    CheckOutcome::Skipped {
                        reason: reason.to_owned(),
                        issue,
                    },
                ));
            }
            RegisteredCheck::Active { name, run } => {
                let outcome = run_isolated(tx, company_id, now, run).await?;
                outcomes.push((name.to_owned(), outcome));
            }
        }
    }

    Ok(InvariantReport::build(
        ReportEntity {
            id: company_id,
            name: entity_name,
        },
        now,
        outcomes,
    ))
}

async fn run_isolated(
    tx: &mut Tx,
    company_id: Uuid,
    now: DateTime<Utc>,
    run: CheckFn,
) -> Result<CheckOutcome, sqlx::Error> {
    sqlx::query("SAVEPOINT inv_check").execute(&mut **tx).await?;
    let mut check_cx = CheckContext { tx, company_id, now };
    let result = run(&mut check_cx).await;
    match result {
        Ok(outcome) => {
            sqlx::query("RELEASE SAVEPOINT inv_check").execute(&mut **tx).await?;
            Ok(outcome)
        }
        Err(err) => {
            sqlx::query("ROLLBACK TO SAVEPOINT inv_check")
                .execute(&mut **tx)
                .await?;
            sqlx::query("RELEASE SAVEPOINT inv_check").execute(&mut **tx).await?;
            Ok(CheckOutcome::Errored(format!("{err:#}")))
        }
    }
}

/// `trial_balance_ties` (accrual): verifies posted non-reversing lines balance
/// using `visibooks_domain::ledger::trial_balance`.
///
/// The cash-basis counterpart lands with cash-basis reporting (issue #39).
pub fn trial_balance_ties<'a>(cx: &'a mut CheckContext<'_>) -> CheckFuture<'a> {
    Box::pin(async move {
        // Every posted or reversed line, as report.trial_balance reads them.
        let all_time = chrono::NaiveDate::from_ymd_opt(9999, 12, 31).expect("valid date");
        let lines = reports::posted_lines_as_of(cx.tx, all_time, None).await?;
        Ok(domain::check_trial_balance_ties(&lines)?)
    })
}

/// `balances_visible_in_reports`: flags inactive accounts carrying a non-zero
/// posted balance.
pub fn balances_visible_in_reports<'a>(cx: &'a mut CheckContext<'_>) -> CheckFuture<'a> {
    Box::pin(async move {
        let inactive = accounts::list(cx.tx, Some(false), None).await?;
        if inactive.is_empty() {
            return Ok(CheckOutcome::Passed);
        }
        let balances = journal::account_balances(cx.tx, None).await?;
        let snapshots = to_snapshots(inactive, &balances);
        Ok(domain::check_balances_visible_in_reports(&snapshots))
    })
}

/// `basis_matches_the_books`: warns when `company_settings.default_basis` is
/// `cash` while AR or AP accounts carry a non-zero balance.
pub fn basis_matches_the_books<'a>(cx: &'a mut CheckContext<'_>) -> CheckFuture<'a> {
    Box::pin(async move {
        let company_settings = settings::get_or_default(cx.tx, cx.company_id).await?;
        if company_settings.default_basis != AccountingBasis::Cash {
            return Ok(CheckOutcome::Passed);
        }
        let all_accounts = accounts::list(cx.tx, None, None).await?;
        let balances = journal::account_balances(cx.tx, None).await?;
        let snapshots = to_snapshots(all_accounts, &balances);
        Ok(domain::check_basis_matches_the_books(
            company_settings.default_basis,
            &snapshots,
        ))
    })
}

fn to_snapshots(
    accts: Vec<accounts::Account>,
    balances: &std::collections::BTreeMap<Uuid, AccountTotals>,
) -> Vec<AccountBalanceSnapshot> {
    accts
        .into_iter()
        .map(|a| {
            let totals = balances.get(&a.id).copied().unwrap_or(AccountTotals {
                account_id: a.id,
                debit: Cents::ZERO,
                credit: Cents::ZERO,
            });
            AccountBalanceSnapshot {
                number: a.number,
                name: a.name,
                sub_type: a.sub_type,
                active: a.active,
                totals,
            }
        })
        .collect()
}

/// `inventory_ties_to_its_movements`: verifies that the net GL balance of all
/// stock accounts (all `asset`/`inventory` accounts plus any item-specific
/// `inventory_account_id`) equals the sum of `inventory_movements.value_cents`.
pub fn inventory_ties_to_its_movements<'a>(cx: &'a mut CheckContext<'_>) -> CheckFuture<'a> {
    Box::pin(async move {
        let (movements_value, movement_count) = inventory::company_movement_totals(cx.tx).await?;
        if movement_count == 0 {
            return Ok(CheckOutcome::Passed);
        }

        let named_ids = inventory::distinct_item_inventory_account_ids(cx.tx).await?;
        let named_set: std::collections::HashSet<Uuid> = named_ids.into_iter().collect();
        let all_accounts = accounts::list(cx.tx, None, None).await?;
        let stock_accounts: Vec<accounts::Account> = all_accounts
            .into_iter()
            .filter(|a| {
                named_set.contains(&a.id)
                    || (a.account_type == AccountType::Asset && a.sub_type == Some(AccountSubType::Inventory))
            })
            .collect();
        if stock_accounts.is_empty() {
            return Ok(CheckOutcome::Passed);
        }

        let stock_ids: std::collections::HashSet<Uuid> = stock_accounts.iter().map(|a| a.id).collect();
        let all_time = chrono::NaiveDate::from_ymd_opt(9999, 12, 31).expect("valid date");
        let lines = reports::posted_lines_as_of(cx.tx, all_time, None).await?;
        let mut gl_minor: i64 = 0;
        for line in &lines {
            if stock_ids.contains(&line.account_id) {
                match line.side {
                    visibooks_domain::ledger::Side::Debit => gl_minor += line.amount.0,
                    visibooks_domain::ledger::Side::Credit => gl_minor -= line.amount.0,
                }
            }
        }

        let labels: Vec<String> = stock_accounts
            .into_iter()
            .map(|a| format!("{} {}", a.number, a.name))
            .collect();

        Ok(visibooks_domain::inventory::check_inventory_ties_to_movements(
            Cents(gl_minor),
            movements_value,
            movement_count,
            labels,
        ))
    })
}

/// `nothing_is_issued_from_an_empty_shelf`: flags items in negative on-hand or
/// carrying unreversed provisional movements, escalating from `warning` to
/// `critical` once the oldest unresolved movement is more than 7 days old.
pub fn nothing_is_issued_from_an_empty_shelf<'a>(cx: &'a mut CheckContext<'_>) -> CheckFuture<'a> {
    Box::pin(async move {
        let snapshot = inventory::empty_shelf_snapshot(cx.tx).await?;
        Ok(visibooks_domain::inventory::check_empty_shelf_deficits(
            &snapshot.deficits,
            snapshot.provisional_count,
            snapshot.provisional_value_abs,
            snapshot.affected_item_count,
            snapshot.oldest_on,
            cx.now.date_naive(),
        ))
    })
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    #[test]
    fn default_checks_have_unique_names_and_valid_issues() {
        let mut seen = HashSet::new();
        for check in DEFAULT_CHECKS {
            let name = check.name();
            assert!(seen.insert(name), "duplicate invariant check: {name}");
            if let RegisteredCheck::NotYetAvailable { issue, reason, .. } = check {
                assert!(*issue > 0, "skipped check {name} must cite an issue");
                assert!(!reason.trim().is_empty(), "skipped check {name} must state a reason");
            }
        }
        assert_eq!(DEFAULT_CHECKS.len(), 17);
    }
}
