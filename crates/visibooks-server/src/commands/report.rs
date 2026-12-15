use chrono::NaiveDate;
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;
use visibooks_domain::ledger::{self, TrialBalanceAccount};
use visibooks_domain::settings::AccountingBasis;
use visibooks_store::{accounts, reports, settings};

use super::{CommandError, Cx, parse};

const REPORT_SCHEMA_VERSION: u32 = 1;

pub async fn run(cx: &mut Cx<'_>, name: &str, input: Value) -> Result<Value, CommandError> {
    match name {
        "report.trial_balance" => trial_balance(cx, parse(input)?).await,
        _ => Err(CommandError::Unknown(name.to_owned())),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TrialBalanceInput {
    as_of: Option<NaiveDate>,
    basis: Option<AccountingBasis>,
    segment_type_id: Option<Uuid>,
    segment_id: Option<Uuid>,
}

async fn trial_balance(cx: &mut Cx<'_>, input: TrialBalanceInput) -> Result<Value, CommandError> {
    let as_of = input.as_of.unwrap_or_else(|| cx.now.date_naive());
    let basis = match input.basis {
        Some(b) => b,
        None => settings::get_or_default(&mut cx.tx, cx.company_id).await?.default_basis,
    };

    if basis == AccountingBasis::Cash {
        return Err(CommandError::refused(
            "cash_basis_not_yet_supported",
            "cash-basis trial balance is not yet supported (tracked in issue #39); pass basis=\"accrual\" for accrual reporting",
        ));
    }

    if input.segment_type_id.is_some() || input.segment_id.is_some() {
        return Err(CommandError::refused(
            "not_yet_supported",
            "segment_type_id and segment_id filters are not yet supported until line segments are added to journal lines (issue #12)",
        ));
    }

    // Load all accounts (active and inactive) so inactive accounts with
    // historical activity on or before as_of are never silently dropped.
    let all_accounts = accounts::list(&mut cx.tx, None, None).await?;
    let tb_accounts: Vec<TrialBalanceAccount> = all_accounts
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

    let lines = reports::posted_lines_as_of(&mut cx.tx, as_of).await?;
    let report = ledger::trial_balance(&lines, &tb_accounts, as_of)
        .map_err(|e| CommandError::Internal(anyhow::anyhow!("trial balance calculation failed: {e}")))?;

    Ok(json!({
        "as_of": report.as_of,
        "basis": basis,
        "total_debits": report.total_debits,
        "total_credits": report.total_credits,
        "difference": report.difference,
        "in_balance": report.in_balance,
        "accounts": report.accounts,
        "meta": {
            "generated_at": cx.now,
            "schema_version": REPORT_SCHEMA_VERSION,
            "params": {
                "as_of": report.as_of,
                "basis": basis,
            },
        },
    }))
}
