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
use visibooks_domain::cash_basis::{self, CashBasisAccountMeta};
use visibooks_domain::feed_health as domain_feed_health;
use visibooks_domain::invariants::{
    self as domain, AccountBalanceSnapshot, CHECK_APPLIED_PAYMENTS_REACHED_THE_LEDGER, CHECK_BALANCE_CHECK_UNAVAILABLE,
    CHECK_BALANCES_VISIBLE_IN_REPORTS, CHECK_BANK_BALANCE_DRIFT, CHECK_BASIS_MATCHES_THE_BOOKS,
    CHECK_BLOCKED_DOCUMENTS_GET_LOOKED_AT, CHECK_CLEARING_COMES_BACK_TO_ZERO, CHECK_CONTACTS_ARE_DISTINCT,
    CHECK_DISCONNECTED_FEED, CHECK_DISPUTES_GET_SETTLED, CHECK_FEEDS_ARE_CURRENT, CHECK_FUNDED_ACCOUNTS_HAVE_FEEDS,
    CHECK_INTERCOMPANY_BALANCES_AGREE, CHECK_INVENTORY_TIES_TO_ITS_MOVEMENTS,
    CHECK_NOTHING_IS_ISSUED_FROM_AN_EMPTY_SHELF, CHECK_PENDING_ROWS_CAN_POST, CHECK_PROVIDER_AGREES_WITH_THE_ROW,
    CHECK_SUBLEDGER_MATCHES_CONTROL, CHECK_TRIAL_BALANCE_TIES, CHECK_VENDORS_HOLD_CREDIT, CheckOutcome,
    InvariantReport, ReportEntity,
};
use visibooks_domain::ledger::AccountTotals;
use visibooks_domain::settings::AccountingBasis;
use visibooks_store::{
    Tx, accounts, bills, clearing, feed_health, inventory, journal, payments, reports, settings, vendor_credits,
    vendor_payments,
};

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
    RegisteredCheck::Active {
        name: CHECK_SUBLEDGER_MATCHES_CONTROL,
        run: subledger_matches_control,
    },
    RegisteredCheck::Active {
        name: CHECK_VENDORS_HOLD_CREDIT,
        run: vendors_hold_credit,
    },
    RegisteredCheck::Active {
        name: CHECK_APPLIED_PAYMENTS_REACHED_THE_LEDGER,
        run: applied_payments_reached_the_ledger,
    },
    RegisteredCheck::Active {
        name: CHECK_CLEARING_COMES_BACK_TO_ZERO,
        run: clearing_comes_back_to_zero,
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
    RegisteredCheck::Active {
        name: CHECK_FUNDED_ACCOUNTS_HAVE_FEEDS,
        run: funded_accounts_have_feeds,
    },
    RegisteredCheck::Active {
        name: CHECK_FEEDS_ARE_CURRENT,
        run: feeds_are_current,
    },
    RegisteredCheck::Active {
        name: CHECK_PENDING_ROWS_CAN_POST,
        run: pending_rows_can_post,
    },
    RegisteredCheck::Active {
        name: CHECK_PROVIDER_AGREES_WITH_THE_ROW,
        run: provider_agrees_with_the_row,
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
    RegisteredCheck::Active {
        name: CHECK_BANK_BALANCE_DRIFT,
        run: bank_balance_drift,
    },
    RegisteredCheck::Active {
        name: CHECK_BALANCE_CHECK_UNAVAILABLE,
        run: balance_check_unavailable,
    },
    RegisteredCheck::Active {
        name: CHECK_DISCONNECTED_FEED,
        run: disconnected_feed,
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

/// `trial_balance_ties`: verifies that both the accrual trial balance and the
/// transformed cash-basis trial balance tie (`sum(debits) == sum(credits)`),
/// reading through the single report inclusion rule and cash-basis transform.
pub fn trial_balance_ties<'a>(cx: &'a mut CheckContext<'_>) -> CheckFuture<'a> {
    Box::pin(async move {
        // Every posted or reversed line, as report.trial_balance reads them.
        let all_time = chrono::NaiveDate::from_ymd_opt(9999, 12, 31).expect("valid date");
        let accrual_lines = reports::posted_lines_as_of(cx.tx, all_time, None).await?;

        let all_accounts = accounts::list(cx.tx, None, None).await?;
        let metas: Vec<CashBasisAccountMeta> = all_accounts
            .into_iter()
            .map(|a| CashBasisAccountMeta {
                id: a.id,
                sub_type: a.sub_type,
            })
            .collect();
        let cb_input =
            reports::load_cash_basis_inputs(cx.tx, metas, all_time, reports::ReportLineFilter::default(), None).await?;
        let cb_ledger = cash_basis::transform_to_cash_basis(&cb_input)?;
        let cash_lines = cb_ledger.to_as_of_posted_lines(all_time)?;

        Ok(domain::check_trial_balance_ties_both(&accrual_lines, &cash_lines)?)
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

/// `funded_accounts_have_feeds`: warns on bank, cash, or credit-card GL
/// accounts carrying a non-zero posted balance with no mapped feed.
pub fn funded_accounts_have_feeds<'a>(cx: &'a mut CheckContext<'_>) -> CheckFuture<'a> {
    Box::pin(async move {
        let all_accounts = accounts::list(cx.tx, None, None).await?;
        let balances = journal::account_balances(cx.tx, None).await?;
        let fed_ids = feed_health::load_fed_account_ids(cx.tx).await?;
        let snapshots = to_snapshots(all_accounts, &balances);
        Ok(domain_feed_health::check_funded_accounts_have_feeds(
            &snapshots, &fed_ids,
        ))
    })
}

/// `feeds_are_current`: warns when any feed with >= 5 distinct posting dates
/// has gone quiet past `max(4 * median_gap, 10)` days.
pub fn feeds_are_current<'a>(cx: &'a mut CheckContext<'_>) -> CheckFuture<'a> {
    Box::pin(async move {
        let inputs = feed_health::load_feed_cadence_inputs(cx.tx).await?;
        Ok(domain_feed_health::check_feeds_are_current(
            &inputs,
            cx.now.date_naive(),
        ))
    })
}

/// `pending_rows_can_post`: warns when pending feed rows predate
/// `company_settings.ledger_start_date` and can never post.
pub fn pending_rows_can_post<'a>(cx: &'a mut CheckContext<'_>) -> CheckFuture<'a> {
    Box::pin(async move {
        let company_settings = settings::get_or_default(cx.tx, cx.company_id).await?;
        let Some(start) = company_settings.ledger_start_date else {
            return Ok(CheckOutcome::Passed);
        };
        let rows = feed_health::load_pre_ledger_pending_rows(cx.tx, start).await?;
        Ok(domain_feed_health::check_pending_rows_can_post(Some(start), &rows))
    })
}

/// `provider_agrees_with_the_row`: flags non-pending, non-ignored rows whose
/// provider payload now reports `void` (critical) or `posted` at a different
/// amount (warning), excluding rows acknowledged for that exact status + amount.
pub fn provider_agrees_with_the_row<'a>(cx: &'a mut CheckContext<'_>) -> CheckFuture<'a> {
    Box::pin(async move {
        let rows = feed_health::load_provider_agreement_rows(cx.tx).await?;
        Ok(domain_feed_health::check_provider_agrees_with_the_row(&rows))
    })
}

/// `bank_balance_drift`: warns when a mapped feed with a stored balance at most
/// 3 days old disagrees with `(posted GL balance + pending feed rows)` by > 1¢.
pub fn bank_balance_drift<'a>(cx: &'a mut CheckContext<'_>) -> CheckFuture<'a> {
    Box::pin(async move {
        let inputs = feed_health::load_balance_drift_inputs(cx.tx).await?;
        Ok(domain_feed_health::check_bank_balance_drift(&inputs, cx.now))
    })
}

/// `balance_check_unavailable`: warns when a mapped feed's `balance_error` is
/// `balances_permission_missing`.
pub fn balance_check_unavailable<'a>(cx: &'a mut CheckContext<'_>) -> CheckFuture<'a> {
    Box::pin(async move {
        let inputs = feed_health::load_balance_check_unavailable_inputs(cx.tx).await?;
        Ok(domain_feed_health::check_balance_check_unavailable(&inputs))
    })
}

/// `disconnected_feed`: critical when a non-disabled connection is in `error`,
/// warning when it has not synced in 5+ days.
pub fn disconnected_feed<'a>(cx: &'a mut CheckContext<'_>) -> CheckFuture<'a> {
    Box::pin(async move {
        let inputs = feed_health::load_connection_health_inputs(cx.tx).await?;
        Ok(domain_feed_health::check_disconnected_feed(&inputs, cx.now))
    })
}

/// `applied_payments_reached_the_ledger`: flags any non-void customer or vendor
/// payment whose clearing GL posting failed so the subledger never silently
/// diverges from A/R or A/P.
pub fn applied_payments_reached_the_ledger<'a>(cx: &'a mut CheckContext<'_>) -> CheckFuture<'a> {
    Box::pin(async move {
        let customer = payments::failed_gl_summary(cx.tx).await?;
        let vendor = vendor_payments::failed_gl_summary(cx.tx).await?;
        let buckets = [
            visibooks_domain::payment::FailedPaymentGlBucket {
                label: "customer payments",
                count: customer.count,
                total_cents: customer.total_cents,
                oldest_at: customer.oldest_at,
                reasons: customer.reasons,
            },
            visibooks_domain::payment::FailedPaymentGlBucket {
                label: "vendor payments",
                count: vendor.count,
                total_cents: vendor.total_cents,
                oldest_at: vendor.oldest_at,
                reasons: vendor.reasons,
            },
        ];
        Ok(visibooks_domain::payment::check_applied_payments_reached_the_ledger(
            &buckets,
        ))
    })
}

/// `subledger_matches_control` (issue #92 for AP): verifies that the Accounts
/// Payable control account GL balance (`credits - debits` across all
/// `accounts_payable` accounts) equals the AP subledger
/// (`open_bills - unapplied_debit_notes - vendor_credit_held`), decomposing any
/// difference into opening entry, unposted bills, vendor credit held, and
/// genuinely unapplied payments.
///
/// SEAM(#70, #73): Add the Accounts Receivable (`accounts_receivable` /
/// `"invoices"`) check alongside AP once AR tie-out and credit notes land.
/// SEAM(#90): Wire unapplied posted debit-note balances once debit notes land.
pub fn subledger_matches_control<'a>(cx: &'a mut CheckContext<'_>) -> CheckFuture<'a> {
    Box::pin(async move {
        let mut ap_accounts: Vec<accounts::Account> = accounts::list(cx.tx, None, None)
            .await?
            .into_iter()
            .filter(|a| a.sub_type == Some(AccountSubType::AccountsPayable))
            .collect();
        if ap_accounts.is_empty() {
            return Ok(CheckOutcome::Passed);
        }
        ap_accounts.sort_by(|a, b| {
            (a.number.as_str(), a.name.as_str(), a.id).cmp(&(b.number.as_str(), b.name.as_str(), b.id))
        });

        let ap_ids: Vec<Uuid> = ap_accounts.iter().map(|a| a.id).collect();
        let ap_id_set: std::collections::HashSet<Uuid> = ap_ids.iter().copied().collect();
        let account_label = ap_accounts
            .iter()
            .map(|a| format!("{} {}", a.number, a.name))
            .collect::<Vec<_>>()
            .join(", ");

        // Single report inclusion rule: posted and reversed entries of every type.
        let all_time = chrono::NaiveDate::from_ymd_opt(9999, 12, 31).expect("valid date");
        let lines = reports::posted_lines_as_of(cx.tx, all_time, None).await?;
        let mut gl_minor = Cents::ZERO;
        for line in &lines {
            if ap_id_set.contains(&line.account_id) {
                match line.side {
                    visibooks_domain::ledger::Side::Credit => {
                        gl_minor = gl_minor
                            .checked_add(line.amount)
                            .ok_or_else(|| anyhow::anyhow!("AP control ledger balance overflow"))?;
                    }
                    visibooks_domain::ledger::Side::Debit => {
                        gl_minor = gl_minor
                            .checked_sub(line.amount)
                            .ok_or_else(|| anyhow::anyhow!("AP control ledger balance overflow"))?;
                    }
                }
            }
        }

        let opening_balances = journal::opening_entry_account_balances(cx.tx, &ap_ids).await?;
        let mut from_opening = Cents::ZERO;
        for totals in opening_balances.values() {
            let net = totals
                .credit
                .checked_sub(totals.debit)
                .ok_or_else(|| anyhow::anyhow!("AP opening entry balance overflow"))?;
            from_opening = from_opening
                .checked_add(net)
                .ok_or_else(|| anyhow::anyhow!("AP opening entry balance overflow"))?;
        }

        // Read open bill balances ONLY through `store::bills` so #88/#90 balance changes flow through.
        let subledger = bills::ap_subledger_summary(cx.tx).await?;
        // SEAM(#90): Subtract unapplied posted debit-note balances once debit notes land.
        let unapplied_debit_notes = Cents::ZERO;
        let vendor_credit_held = vendor_credits::total_held_cents(cx.tx).await?;

        let input = domain::ControlTieOutInput {
            account_label,
            subledger_label: "bills",
            ledger_minor: gl_minor,
            open_documents_minor: subledger.open_bills_balance,
            open_documents_count: subledger.open_bills_count,
            from_opening_entry_minor: from_opening,
            documents_not_posted_minor: subledger.unposted_bills_balance,
            documents_not_posted_count: subledger.unposted_bills_count,
            unapplied_notes_minor: unapplied_debit_notes,
            held_as_credit_minor: vendor_credit_held,
        };

        Ok(domain::check_subledger_matches_control(&input)?)
    })
}

/// `clearing_comes_back_to_zero`: flags a non-zero balance sitting in the
/// payment clearing account (warning up to 30 days; critical after 30 days).
pub fn clearing_comes_back_to_zero<'a>(cx: &'a mut CheckContext<'_>) -> CheckFuture<'a> {
    Box::pin(async move {
        let company_settings = settings::get_or_default(cx.tx, cx.company_id).await?;
        let account = match company_settings.payment_clearing_account_id {
            Some(id) => accounts::get_by_id(cx.tx, id).await?,
            None => payments::find_undeposited_asset_account(cx.tx).await?,
        };
        let Some(account) = account else {
            return Ok(CheckOutcome::Passed);
        };

        let all_time = chrono::NaiveDate::from_ymd_opt(9999, 12, 31).expect("valid date");
        let lines = reports::posted_lines_as_of(cx.tx, all_time, None).await?;
        let mut balance_minor: i64 = 0;
        for line in &lines {
            if line.account_id == account.id {
                match line.side {
                    visibooks_domain::ledger::Side::Debit => balance_minor += line.amount.0,
                    visibooks_domain::ledger::Side::Credit => balance_minor -= line.amount.0,
                }
            }
        }
        if balance_minor == 0 {
            return Ok(CheckOutcome::Passed);
        }

        let summary = clearing::awaiting_invariant_summary(cx.tx, account.id).await?;
        let input = visibooks_domain::clearing::ClearingInvariantInput {
            account_number: account.number,
            account_name: account.name,
            balance_cents: Cents(balance_minor),
            awaiting_customer_count: summary.customer_count,
            awaiting_vendor_count: summary.vendor_count,
            oldest_awaiting_at: summary.oldest_at,
        };
        Ok(visibooks_domain::clearing::check_clearing_comes_back_to_zero(
            Some(&input),
            cx.now.date_naive(),
        ))
    })
}

/// `vendors_hold_credit` (issue #91): lists every vendor holding unapplied
/// credit on account from overpayments or duplicate payments. Warning severity,
/// escalating to critical once the oldest held credit is over 90 days old.
pub fn vendors_hold_credit<'a>(cx: &'a mut CheckContext<'_>) -> CheckFuture<'a> {
    Box::pin(async move {
        let inputs = vendor_credits::load_credit_inputs(cx.tx, None).await?;
        let summary = visibooks_domain::vendor_credit::summarize_by_vendor(&inputs, cx.now.date_naive());
        Ok(visibooks_domain::vendor_credit::check_vendors_hold_credit(&summary))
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
        assert_eq!(DEFAULT_CHECKS.len(), 20);
    }
}
