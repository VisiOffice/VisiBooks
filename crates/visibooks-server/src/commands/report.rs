use chrono::{DateTime, Datelike, NaiveDate, Utc};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use uuid::Uuid;
use visibooks_domain::ledger::{self, TrialBalanceAccount};
use visibooks_domain::settings::AccountingBasis;
use visibooks_store::reports::SegmentFilter;
use visibooks_store::{accounts, reports, segments, settings};

use super::{CommandError, Cx, parse};

const REPORT_SCHEMA_VERSION: u32 = 1;

pub async fn run(cx: &mut Cx<'_>, name: &str, input: Value) -> Result<Value, CommandError> {
    match name {
        "report.trial_balance" => trial_balance(cx, parse(input)?).await,
        "report.balance_sheet" => balance_sheet(cx, parse(input)?).await,
        "report.snapshot" => snapshot(cx, parse(input)?).await,
        _ => Err(CommandError::Unknown(name.to_owned())),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AsOfReportInput {
    as_of: Option<NaiveDate>,
    basis: Option<AccountingBasis>,
    segment_type_id: Option<Uuid>,
    segment_id: Option<Uuid>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SnapshotInput {
    as_of: Option<NaiveDate>,
    from: Option<NaiveDate>,
    basis: Option<AccountingBasis>,
}

async fn resolve_basis(
    cx: &mut Cx<'_>,
    explicit: Option<AccountingBasis>,
    report_label: &str,
) -> Result<AccountingBasis, CommandError> {
    let basis = match explicit {
        Some(b) => b,
        None => settings::get_or_default(&mut cx.tx, cx.company_id).await?.default_basis,
    };

    if basis == AccountingBasis::Cash {
        return Err(CommandError::refused(
            "cash_basis_not_yet_supported",
            format!(
                "cash-basis {report_label} is not yet supported (tracked in issue #39); pass basis=\"accrual\" for accrual reporting"
            ),
        ));
    }

    Ok(basis)
}

async fn resolve_segment_filter(
    cx: &mut Cx<'_>,
    segment_type_id: Option<Uuid>,
    segment_id: Option<Uuid>,
) -> Result<Option<SegmentFilter>, CommandError> {
    if segment_type_id.is_none() && segment_id.is_none() {
        return Ok(None);
    }

    if let Some(type_id) = segment_type_id
        && segments::get_type_by_id(&mut cx.tx, type_id).await?.is_none()
    {
        return Err(CommandError::NotFound("segment_type"));
    }

    if let Some(seg_id) = segment_id {
        let seg = segments::get_segment_by_id(&mut cx.tx, seg_id)
            .await?
            .ok_or(CommandError::NotFound("segment"))?;
        if let Some(type_id) = segment_type_id
            && seg.segment_type_id != type_id
        {
            return Err(CommandError::refused(
                "segment_wrong_type",
                "segment does not belong to the given segment_type_id",
            ));
        }
    }

    Ok(Some(SegmentFilter {
        segment_type_id,
        segment_id,
    }))
}

async fn load_report_accounts(cx: &mut Cx<'_>) -> Result<Vec<TrialBalanceAccount>, CommandError> {
    // Load all accounts (active and inactive) so inactive accounts with
    // historical activity on or before as_of are never silently dropped.
    let all_accounts = accounts::list(&mut cx.tx, None, None).await?;
    Ok(all_accounts
        .into_iter()
        .map(|a| TrialBalanceAccount {
            id: a.id,
            number: a.number,
            name: a.name,
            account_type: a.account_type,
            normal_balance: a.normal_balance,
            active: a.active,
        })
        .collect())
}

fn as_of_meta(now: DateTime<Utc>, as_of: NaiveDate, basis: AccountingBasis, segment: Option<SegmentFilter>) -> Value {
    let mut params = Map::new();
    params.insert("as_of".into(), json!(as_of));
    params.insert("basis".into(), json!(basis));
    if let Some(filter) = segment {
        if let Some(type_id) = filter.segment_type_id {
            params.insert("segment_type_id".into(), json!(type_id));
        }
        if let Some(seg_id) = filter.segment_id {
            params.insert("segment_id".into(), json!(seg_id));
        }
    }
    json!({
        "generated_at": now,
        "schema_version": REPORT_SCHEMA_VERSION,
        "params": params,
    })
}

async fn trial_balance(cx: &mut Cx<'_>, input: AsOfReportInput) -> Result<Value, CommandError> {
    let as_of = input.as_of.unwrap_or_else(|| cx.now.date_naive());
    let basis = resolve_basis(cx, input.basis, "trial balance").await?;
    let segment = resolve_segment_filter(cx, input.segment_type_id, input.segment_id).await?;

    let tb_accounts = load_report_accounts(cx).await?;
    let lines = reports::posted_lines_as_of(&mut cx.tx, as_of, segment).await?;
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
        "meta": as_of_meta(cx.now, report.as_of, basis, segment),
    }))
}

async fn balance_sheet(cx: &mut Cx<'_>, input: AsOfReportInput) -> Result<Value, CommandError> {
    let as_of = input.as_of.unwrap_or_else(|| cx.now.date_naive());
    let basis = resolve_basis(cx, input.basis, "balance sheet").await?;
    let segment = resolve_segment_filter(cx, input.segment_type_id, input.segment_id).await?;

    let tb_accounts = load_report_accounts(cx).await?;
    let lines = reports::posted_lines_as_of(&mut cx.tx, as_of, segment).await?;
    let report = ledger::balance_sheet(&lines, &tb_accounts, as_of)
        .map_err(|e| CommandError::Internal(anyhow::anyhow!("balance sheet calculation failed: {e}")))?;

    Ok(json!({
        "as_of": report.as_of,
        "basis": basis,
        "assets": report.assets,
        "asset_total": report.asset_total,
        "liabilities": report.liabilities,
        "liability_total": report.liability_total,
        "equity": report.equity,
        "equity_total": report.equity_total,
        "current_earnings": report.current_earnings,
        "equity_plus_earnings": report.equity_plus_earnings,
        "liabilities_plus_equity": report.liabilities_plus_equity,
        "in_balance": report.in_balance,
        "meta": as_of_meta(cx.now, report.as_of, basis, segment),
    }))
}

async fn snapshot(cx: &mut Cx<'_>, input: SnapshotInput) -> Result<Value, CommandError> {
    let as_of = input.as_of.unwrap_or_else(|| cx.now.date_naive());
    let from = input
        .from
        .unwrap_or_else(|| NaiveDate::from_ymd_opt(as_of.year(), 1, 1).expect("January 1 is always valid"));
    if from > as_of {
        return Err(CommandError::Invalid(
            "from date must be on or before as_of date".into(),
        ));
    }

    let basis = resolve_basis(cx, input.basis, "snapshot").await?;

    let tb_accounts = load_report_accounts(cx).await?;
    let lines = reports::posted_lines_as_of(&mut cx.tx, as_of, None).await?;
    let bs = ledger::balance_sheet(&lines, &tb_accounts, as_of)
        .map_err(|e| CommandError::Internal(anyhow::anyhow!("balance sheet calculation failed: {e}")))?;
    let pl = ledger::profit_loss_totals(&lines, &tb_accounts, from, as_of)
        .map_err(|e| CommandError::Internal(anyhow::anyhow!("profit & loss calculation failed: {e}")))?;
    let draft_entries = reports::count_draft_entries(&mut cx.tx).await?;

    Ok(json!({
        "as_of": as_of,
        "period": {
            "from": pl.from,
            "to": pl.to,
        },
        "basis": basis,
        "balance_sheet": {
            "assets": bs.asset_total,
            "liabilities": bs.liability_total,
            "equity": bs.equity_total,
            "current_earnings": bs.current_earnings,
            "equity_plus_earnings": bs.equity_plus_earnings,
            "liabilities_plus_equity": bs.liabilities_plus_equity,
            "in_balance": bs.in_balance,
        },
        "profit_loss": {
            "revenue": pl.revenue,
            "expenses": pl.expenses,
            "net_income": pl.net_income,
        },
        "workload": {
            "draft_entries": draft_entries,
        },
        "not_yet_available": [
            {
                "field": "workload.pending_transactions",
                "issue": 50,
                "reason": "imported bank feed transactions are not yet available (issue #50)",
            },
            {
                "field": "workload.pending_by_feed",
                "issue": 50,
                "reason": "imported bank feed transactions are not yet available (issue #50)",
            },
        ],
        "meta": {
            "generated_at": cx.now,
            "schema_version": REPORT_SCHEMA_VERSION,
            "params": {
                "as_of": as_of,
                "from": from,
                "basis": basis,
            },
        },
    }))
}
