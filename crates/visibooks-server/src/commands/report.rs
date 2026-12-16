use chrono::{DateTime, Datelike, NaiveDate, Utc};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use uuid::Uuid;
use visibooks_domain::general_ledger::{
    self, ACCOUNT_ACTIVITY_DEFAULT_LIMIT, ACCOUNT_ACTIVITY_MAX_LIMIT, ActivityCursor, GENERAL_LEDGER_MAX_LINES,
    GeneralLedgerError,
};
use visibooks_domain::ledger::{self, TrialBalanceAccount};
use visibooks_domain::settings::AccountingBasis;
use visibooks_store::reports::{RangeLineFilter, SegmentFilter};
use visibooks_store::{accounts, periods, reports, segments, settings};

use super::period as period_cmd;
use super::{CommandError, Cx, parse};

const REPORT_SCHEMA_VERSION: u32 = 1;

pub async fn run(cx: &mut Cx<'_>, name: &str, input: Value) -> Result<Value, CommandError> {
    match name {
        "report.trial_balance" => trial_balance(cx, parse(input)?).await,
        "report.balance_sheet" => balance_sheet(cx, parse(input)?).await,
        "report.snapshot" => snapshot(cx, parse(input)?).await,
        "report.general_ledger" => general_ledger(cx, parse(input)?).await,
        "report.account_activity" => account_activity(cx, parse(input)?).await,
        "report.close_readiness" => close_readiness(cx, parse(input)?).await,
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

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CloseReadinessInput {
    period_id: Uuid,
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

// ── General ledger & account activity (issue #31) ─────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GeneralLedgerInput {
    account_id: Option<Uuid>,
    account_number: Option<String>,
    from: Option<NaiveDate>,
    to: Option<NaiveDate>,
    basis: Option<AccountingBasis>,
    segment_type_id: Option<Uuid>,
    segment_id: Option<Uuid>,
    #[serde(default)]
    exclude_closing: bool,
    max_lines: Option<i64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AccountActivityInput {
    account_id: Option<Uuid>,
    account_number: Option<String>,
    from: Option<NaiveDate>,
    to: Option<NaiveDate>,
    segment_type_id: Option<Uuid>,
    segment_id: Option<Uuid>,
    limit: Option<i64>,
    cursor: Option<String>,
}

fn to_report_account(a: accounts::Account) -> TrialBalanceAccount {
    TrialBalanceAccount {
        id: a.id,
        number: a.number,
        name: a.name,
        account_type: a.account_type,
        normal_balance: a.normal_balance,
        active: a.active,
    }
}

async fn resolve_optional_account(
    cx: &mut Cx<'_>,
    account_id: Option<Uuid>,
    account_number: Option<String>,
) -> Result<Option<TrialBalanceAccount>, CommandError> {
    match (account_id, account_number) {
        (Some(_), Some(_)) => Err(CommandError::Invalid(
            "provide at most one of account_id or account_number".into(),
        )),
        (Some(id), None) => {
            let acct = accounts::get_by_id(&mut cx.tx, id)
                .await?
                .ok_or(CommandError::NotFound("account"))?;
            Ok(Some(to_report_account(acct)))
        }
        (None, Some(raw)) => {
            let num = raw.trim();
            if num.is_empty() || num.chars().count() > 50 {
                return Err(CommandError::Invalid("account_number must be 1-50 characters".into()));
            }
            let acct = accounts::get_by_number(&mut cx.tx, num)
                .await?
                .ok_or(CommandError::NotFound("account"))?;
            Ok(Some(to_report_account(acct)))
        }
        (None, None) => Ok(None),
    }
}

async fn general_ledger(cx: &mut Cx<'_>, input: GeneralLedgerInput) -> Result<Value, CommandError> {
    let today = cx.now.date_naive();
    let from = input
        .from
        .unwrap_or_else(|| NaiveDate::from_ymd_opt(today.year(), today.month(), 1).expect("first of month is valid"));
    let to = input.to.unwrap_or(today);
    if from > to {
        return Err(CommandError::Invalid("from date must be on or before to date".into()));
    }

    let max_lines = match input.max_lines {
        Some(n) if n < 1 || n > GENERAL_LEDGER_MAX_LINES as i64 => {
            return Err(CommandError::Invalid(format!(
                "max_lines must be between 1 and {GENERAL_LEDGER_MAX_LINES}"
            )));
        }
        Some(n) => n as usize,
        None => GENERAL_LEDGER_MAX_LINES,
    };

    let basis = resolve_basis(cx, input.basis, "general ledger").await?;
    let segment = resolve_segment_filter(cx, input.segment_type_id, input.segment_id).await?;
    let account = resolve_optional_account(cx, input.account_id, input.account_number).await?;

    if let Some(acct) = account {
        let filter = RangeLineFilter {
            from,
            to,
            account_id: Some(acct.id),
            exclude_closing: input.exclude_closing,
            segment,
        };
        let opening_totals = if input.exclude_closing {
            ledger::AccountTotals {
                account_id: acct.id,
                debit: visibooks_domain::Cents::ZERO,
                credit: visibooks_domain::Cents::ZERO,
            }
        } else {
            reports::posted_account_totals_before(&mut cx.tx, acct.id, from, segment).await?
        };
        let lines = reports::posted_detail_lines_in_range(&mut cx.tx, &filter, None, None).await?;
        let report =
            general_ledger::account_general_ledger(&acct, opening_totals, &lines, from, to, input.exclude_closing)
                .map_err(|e| CommandError::Internal(anyhow::anyhow!("general ledger calculation failed: {e}")))?;

        let mut params = Map::new();
        params.insert("account_id".into(), json!(acct.id));
        params.insert("from".into(), json!(report.from));
        params.insert("to".into(), json!(report.to));
        params.insert("basis".into(), json!(basis));
        params.insert("exclude_closing".into(), json!(report.exclude_closing));
        if let Some(seg) = segment {
            if let Some(type_id) = seg.segment_type_id {
                params.insert("segment_type_id".into(), json!(type_id));
            }
            if let Some(seg_id) = seg.segment_id {
                params.insert("segment_id".into(), json!(seg_id));
            }
        }

        return Ok(json!({
            "account": report.account,
            "from": report.from,
            "to": report.to,
            "basis": basis,
            "exclude_closing": report.exclude_closing,
            "opening_balance": report.opening_balance,
            "closing_balance": report.closing_balance,
            "line_count": report.line_count,
            "lines": report.lines,
            "meta": {
                "generated_at": cx.now,
                "schema_version": REPORT_SCHEMA_VERSION,
                "params": params,
            },
        }));
    }

    // All-accounts general ledger: enforce cap before materializing all rows.
    let filter = RangeLineFilter {
        from,
        to,
        account_id: None,
        exclude_closing: input.exclude_closing,
        segment,
    };
    let count = reports::count_posted_lines_in_range(&mut cx.tx, &filter).await?;
    if count as usize > max_lines {
        let err = GeneralLedgerError::ReportTooLarge {
            count: count as usize,
            cap: max_lines,
            from,
            to,
        };
        return Err(CommandError::refused(err.code(), err.to_string()));
    }

    let all_accounts = load_report_accounts(cx).await?;
    let lines = reports::posted_detail_lines_in_range(&mut cx.tx, &filter, None, None).await?;
    let report =
        general_ledger::all_accounts_general_ledger(&all_accounts, &lines, from, to, input.exclude_closing, max_lines)
            .map_err(|e| match e {
                GeneralLedgerError::ReportTooLarge { .. } => CommandError::refused(e.code(), e.to_string()),
                GeneralLedgerError::Ledger(le) => {
                    CommandError::Internal(anyhow::anyhow!("general ledger failed: {le}"))
                }
            })?;

    let mut params = Map::new();
    params.insert("from".into(), json!(report.from));
    params.insert("to".into(), json!(report.to));
    params.insert("basis".into(), json!(basis));
    params.insert("exclude_closing".into(), json!(report.exclude_closing));
    if input.max_lines.is_some() {
        params.insert("max_lines".into(), json!(max_lines));
    }
    if let Some(seg) = segment {
        if let Some(type_id) = seg.segment_type_id {
            params.insert("segment_type_id".into(), json!(type_id));
        }
        if let Some(seg_id) = seg.segment_id {
            params.insert("segment_id".into(), json!(seg_id));
        }
    }

    Ok(json!({
        "from": report.from,
        "to": report.to,
        "basis": basis,
        "exclude_closing": report.exclude_closing,
        "line_count": report.line_count,
        "max_lines": report.max_lines,
        "lines": report.lines,
        "meta": {
            "generated_at": cx.now,
            "schema_version": REPORT_SCHEMA_VERSION,
            "params": params,
        },
    }))
}

async fn account_activity(cx: &mut Cx<'_>, input: AccountActivityInput) -> Result<Value, CommandError> {
    let acct = resolve_optional_account(cx, input.account_id, input.account_number)
        .await?
        .ok_or_else(|| CommandError::Invalid("provide either account_id or account_number".into()))?;

    let today = cx.now.date_naive();
    let from = input
        .from
        .unwrap_or_else(|| NaiveDate::from_ymd_opt(today.year(), 1, 1).expect("January 1 is always valid"));
    let to = input.to.unwrap_or(today);
    if from > to {
        return Err(CommandError::Invalid("from date must be on or before to date".into()));
    }

    let limit = match input.limit {
        Some(n) if n < 1 || n > ACCOUNT_ACTIVITY_MAX_LIMIT as i64 => {
            return Err(CommandError::Invalid(format!(
                "limit must be between 1 and {ACCOUNT_ACTIVITY_MAX_LIMIT}"
            )));
        }
        Some(n) => n as usize,
        None => ACCOUNT_ACTIVITY_DEFAULT_LIMIT,
    };

    let cursor = match input.cursor.as_deref() {
        Some(raw) => Some(ActivityCursor::decode(raw).map_err(|_| CommandError::Invalid("invalid cursor".into()))?),
        None => None,
    };

    let segment = resolve_segment_filter(cx, input.segment_type_id, input.segment_id).await?;
    let filter = RangeLineFilter {
        from,
        to,
        account_id: Some(acct.id),
        exclude_closing: false,
        segment,
    };

    // Fetch limit + 1 rows so we know whether additional lines exist without a
    // separate count query and never truncate silently.
    let fetched = reports::posted_detail_lines_in_range(&mut cx.tx, &filter, cursor, Some((limit + 1) as i64)).await?;
    let report = general_ledger::account_activity(&acct, &fetched, from, to, cursor, limit)
        .map_err(|e| CommandError::Internal(anyhow::anyhow!("account activity calculation failed: {e}")))?;

    let mut params = Map::new();
    params.insert("account_id".into(), json!(acct.id));
    params.insert("from".into(), json!(report.from));
    params.insert("to".into(), json!(report.to));
    params.insert("limit".into(), json!(limit));
    if let Some(raw_cursor) = input.cursor {
        params.insert("cursor".into(), json!(raw_cursor));
    }
    if let Some(seg) = segment {
        if let Some(type_id) = seg.segment_type_id {
            params.insert("segment_type_id".into(), json!(type_id));
        }
        if let Some(seg_id) = seg.segment_id {
            params.insert("segment_id".into(), json!(seg_id));
        }
    }

    Ok(json!({
        "account": report.account,
        "from": report.from,
        "to": report.to,
        "line_count": report.line_count,
        "net_change": report.net_change,
        "truncated": report.truncated,
        "next_cursor": report.next_cursor,
        "lines": report.lines,
        "meta": {
            "generated_at": cx.now,
            "schema_version": REPORT_SCHEMA_VERSION,
            "params": params,
        },
    }))
}

async fn close_readiness(cx: &mut Cx<'_>, input: CloseReadinessInput) -> Result<Value, CommandError> {
    let period = periods::get(&mut cx.tx, input.period_id)
        .await?
        .ok_or(CommandError::NotFound("period"))?;

    let report =
        period_cmd::evaluate_close_readiness(&period_cmd::close_checks(), &mut cx.tx, cx.company_id, &period, cx.now)
            .await?;

    serde_json::to_value(report).map_err(|e| CommandError::Internal(e.into()))
}
