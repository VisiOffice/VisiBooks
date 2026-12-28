use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Datelike, NaiveDate, Utc};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use uuid::Uuid;
use visibooks_domain::ap_aging::{self, ApAgingBillInput, ApAgingError};
use visibooks_domain::ar_aging::{self as domain_ar_aging, AgingDateBasis};
use visibooks_domain::bill;
use visibooks_domain::cash_basis::{self, CashBasisAccountMeta, CashBasisLedger};
use visibooks_domain::cash_flow::{self, CashFlowAccount};
use visibooks_domain::feed_health as domain_feed_health;
use visibooks_domain::general_ledger::{
    self, ACCOUNT_ACTIVITY_DEFAULT_LIMIT, ACCOUNT_ACTIVITY_MAX_LIMIT, ActivityCursor, GENERAL_LEDGER_MAX_LINES,
    GeneralLedgerError,
};
use visibooks_domain::ledger::{self, TrialBalanceAccount};
use visibooks_domain::profit_loss::{
    self, GroupedPostedLine, ProfitLoss, ProfitLossAccount, ProfitLossByContact, ProfitLossBySegment,
    ProfitLossCompare, ProfitLossGroupBy, ProfitLossVariance,
};
use visibooks_domain::settings::AccountingBasis;
use visibooks_domain::vendor_1099::{self, Vendor1099Error};
use visibooks_store::ar_aging::{self as store_ar_aging, ArAgingQueryFilter};
use visibooks_store::reports::{RangeLineFilter, ReportLineFilter, SegmentFilter};
use visibooks_store::{
    accounts, bills, contacts, feed_health as store_feed_health, periods, reports, segments, settings,
    vendor_1099 as store_vendor_1099,
};

use super::contact_statement as contact_statement_cmd;
use super::period as period_cmd;
use super::{CommandError, Cx, parse};

const REPORT_SCHEMA_VERSION: u32 = 1;

pub async fn run(cx: &mut Cx<'_>, name: &str, input: Value) -> Result<Value, CommandError> {
    match name {
        "report.trial_balance" => trial_balance(cx, parse(input)?).await,
        "report.balance_sheet" => balance_sheet(cx, parse(input)?).await,
        "report.profit_loss" => profit_loss_command(cx, parse(input)?).await,
        "report.cash_flow" => cash_flow_command(cx, parse(input)?).await,
        "report.snapshot" => snapshot(cx, parse(input)?).await,
        "report.general_ledger" => general_ledger(cx, parse(input)?).await,
        "report.account_activity" => account_activity(cx, parse(input)?).await,
        "report.close_readiness" => close_readiness(cx, parse(input)?).await,
        "report.job_transactions" => job_transactions(cx, parse(input)?).await,
        "report.feed_health" => feed_health(cx, parse(input)?).await,
        "report.ar_aging" => ar_aging(cx, parse(input)?).await,
        "report.ap_aging" => ap_aging_command(cx, parse(input)?).await,
        "report.vendor_1099" => vendor_1099_command(cx, parse(input)?).await,
        "report.contact_statement" => contact_statement_report(cx, parse(input)?).await,
        "report.exceptions" => super::exceptions::report_exceptions(cx, input).await,
        "report.health_digest" => super::exceptions::report_health_digest(cx, input).await,
        "report.exception_trends" => super::exceptions::report_exception_trends(cx, input).await,
        "report.process_insights" => super::exceptions::report_process_insights(cx, input).await,
        "report.consolidation" => consolidation_report(cx, parse(input)?).await,
        "report.profit_loss_explanation" => super::pl_explanation::profit_loss_explanation_command(cx, input).await,
        "report.profit_loss_narrative" => super::pl_explanation::profit_loss_narrative_command(cx, input).await,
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
struct ProfitLossInput {
    from: Option<NaiveDate>,
    to: Option<NaiveDate>,
    basis: Option<AccountingBasis>,
    segment_type_id: Option<Uuid>,
    segment_id: Option<Uuid>,
    contact_id: Option<Uuid>,
    group_by: Option<ProfitLossGroupBy>,
    group_by_segment_type_id: Option<Uuid>,
    compare: Option<ProfitLossCompare>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CashFlowInput {
    from: Option<NaiveDate>,
    to: Option<NaiveDate>,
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

pub(super) async fn resolve_basis(
    cx: &mut Cx<'_>,
    explicit: Option<AccountingBasis>,
) -> Result<AccountingBasis, CommandError> {
    match explicit {
        Some(b) => Ok(b),
        None => Ok(settings::get_or_default(&mut cx.tx, cx.company_id).await?.default_basis),
    }
}

pub(super) async fn load_cash_basis_ledger(
    cx: &mut Cx<'_>,
    cutoff: NaiveDate,
    filter: ReportLineFilter,
    group_by_segment_type_id: Option<Uuid>,
) -> Result<CashBasisLedger, CommandError> {
    let all_accounts = accounts::list(&mut cx.tx, None, None).await?;
    let metas: Vec<CashBasisAccountMeta> = all_accounts
        .into_iter()
        .map(|a| CashBasisAccountMeta {
            id: a.id,
            sub_type: a.sub_type,
        })
        .collect();
    let input = reports::load_cash_basis_inputs(&mut cx.tx, metas, cutoff, filter, group_by_segment_type_id).await?;
    cash_basis::transform_to_cash_basis(&input)
        .map_err(|e| CommandError::Internal(anyhow::anyhow!("cash-basis transformation failed: {e}")))
}

pub(super) async fn resolve_segment_filter(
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

pub(super) async fn resolve_contact_filter(
    cx: &mut Cx<'_>,
    contact_id: Option<Uuid>,
) -> Result<Option<Uuid>, CommandError> {
    let Some(id) = contact_id else {
        return Ok(None);
    };
    // Company-scoped via RLS; includes archived contacts so historical reports
    // can still filter by archived contacts while foreign/unknown IDs return NotFound.
    if contacts::get_by_id(&mut cx.tx, id).await?.is_none() {
        return Err(CommandError::NotFound("contact"));
    }
    Ok(Some(id))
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

pub(super) async fn load_profit_loss_accounts(cx: &mut Cx<'_>) -> Result<Vec<ProfitLossAccount>, CommandError> {
    // Load all accounts (active and inactive) so inactive accounts with
    // activity in the period are included rather than silently dropped.
    let all_accounts = accounts::list(&mut cx.tx, None, None).await?;
    Ok(all_accounts
        .into_iter()
        .map(|a| ProfitLossAccount {
            id: a.id,
            number: a.number,
            name: a.name,
            account_type: a.account_type,
            sub_type: a.sub_type,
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

#[allow(clippy::too_many_arguments)]
fn profit_loss_meta(
    now: DateTime<Utc>,
    from: NaiveDate,
    to: NaiveDate,
    basis: AccountingBasis,
    filter: ReportLineFilter,
    group_by: Option<ProfitLossGroupBy>,
    group_by_segment_type_id: Option<Uuid>,
    compare: Option<ProfitLossCompare>,
    warnings: &[String],
) -> Value {
    let mut params = Map::new();
    params.insert("from".into(), json!(from));
    params.insert("to".into(), json!(to));
    params.insert("basis".into(), json!(basis));
    if let Some(type_id) = filter.segment_type_id {
        params.insert("segment_type_id".into(), json!(type_id));
    }
    if let Some(seg_id) = filter.segment_id {
        params.insert("segment_id".into(), json!(seg_id));
    }
    if let Some(contact_id) = filter.contact_id {
        params.insert("contact_id".into(), json!(contact_id));
    }
    if let Some(g) = group_by {
        params.insert("group_by".into(), json!(g));
    }
    if let Some(type_id) = group_by_segment_type_id {
        params.insert("group_by_segment_type_id".into(), json!(type_id));
    }
    if let Some(c) = compare {
        params.insert("compare".into(), json!(c));
    }

    let mut meta = Map::new();
    meta.insert("generated_at".into(), json!(now));
    meta.insert("schema_version".into(), json!(REPORT_SCHEMA_VERSION));
    meta.insert("params".into(), Value::Object(params));
    if !warnings.is_empty() {
        meta.insert("warnings".into(), json!(warnings));
    }
    Value::Object(meta)
}

fn comparison_ungrouped_json(prior: &ProfitLoss, variance: ProfitLossVariance) -> Value {
    json!({
        "mode": ProfitLossCompare::PriorPeriod,
        "from": prior.from,
        "to": prior.to,
        "revenue": prior.revenue,
        "revenue_total": prior.revenue_total,
        "expenses": prior.expenses,
        "expense_total": prior.expense_total,
        "net_income": prior.net_income,
        "variance": variance,
    })
}

fn comparison_by_segment_json(prior: &ProfitLossBySegment, variance: ProfitLossVariance) -> Value {
    let mut obj = Map::new();
    obj.insert("mode".into(), json!(ProfitLossCompare::PriorPeriod));
    obj.insert("from".into(), json!(prior.from));
    obj.insert("to".into(), json!(prior.to));
    obj.insert("segment_summaries".into(), json!(prior.segment_summaries));
    obj.insert("revenue".into(), json!(prior.revenue));
    obj.insert("revenue_total".into(), json!(prior.revenue_total));
    obj.insert("expenses".into(), json!(prior.expenses));
    obj.insert("expense_total".into(), json!(prior.expense_total));
    obj.insert("net_income".into(), json!(prior.net_income));
    if prior.classification_incomplete {
        obj.insert("classification_incomplete".into(), json!(true));
        obj.insert("unassigned_count".into(), json!(prior.unassigned_count));
    }
    if !prior.warnings.is_empty() {
        obj.insert("warnings".into(), json!(prior.warnings));
    }
    obj.insert("variance".into(), json!(variance));
    Value::Object(obj)
}

fn comparison_by_contact_json(prior: &ProfitLossByContact, variance: ProfitLossVariance) -> Value {
    let mut obj = Map::new();
    obj.insert("mode".into(), json!(ProfitLossCompare::PriorPeriod));
    obj.insert("from".into(), json!(prior.from));
    obj.insert("to".into(), json!(prior.to));
    obj.insert("contact_summaries".into(), json!(prior.contact_summaries));
    obj.insert("revenue".into(), json!(prior.revenue));
    obj.insert("revenue_total".into(), json!(prior.revenue_total));
    obj.insert("expenses".into(), json!(prior.expenses));
    obj.insert("expense_total".into(), json!(prior.expense_total));
    obj.insert("net_income".into(), json!(prior.net_income));
    if !prior.warnings.is_empty() {
        obj.insert("warnings".into(), json!(prior.warnings));
    }
    obj.insert("variance".into(), json!(variance));
    Value::Object(obj)
}

async fn trial_balance(cx: &mut Cx<'_>, input: AsOfReportInput) -> Result<Value, CommandError> {
    let as_of = input.as_of.unwrap_or_else(|| cx.now.date_naive());
    let basis = resolve_basis(cx, input.basis).await?;
    let segment = resolve_segment_filter(cx, input.segment_type_id, input.segment_id).await?;

    let tb_accounts = load_report_accounts(cx).await?;
    let (report, ledger_fingerprint) = match basis {
        AccountingBasis::Accrual => {
            let filter = ReportLineFilter {
                segment_type_id: segment.and_then(|s| s.segment_type_id),
                segment_id: segment.and_then(|s| s.segment_id),
                contact_id: None,
            };
            let rows = reports::posted_lines_with_dimensions(&mut cx.tx, None, as_of, filter, None).await?;
            let fp_lines: Vec<ledger::FingerprintLine> = rows
                .iter()
                .map(|r| {
                    let (debit, credit) = match r.line.side {
                        ledger::Side::Debit => (r.line.amount, visibooks_domain::Cents::ZERO),
                        ledger::Side::Credit => (visibooks_domain::Cents::ZERO, r.line.amount),
                    };
                    ledger::FingerprintLine {
                        id: r.line_id,
                        date: r.line.date,
                        account_id: r.line.account_id,
                        debit,
                        credit,
                        status: r.line.status,
                    }
                })
                .collect();
            let lines: Vec<ledger::PostedLine> = rows.into_iter().map(|r| r.line).collect();
            let report = ledger::trial_balance(&lines, &tb_accounts, as_of)
                .map_err(|e| CommandError::Internal(anyhow::anyhow!("trial balance calculation failed: {e}")))?;
            (report, ledger::ledger_fingerprint(&fp_lines))
        }
        AccountingBasis::Cash => {
            let filter = ReportLineFilter {
                segment_type_id: segment.and_then(|s| s.segment_type_id),
                segment_id: segment.and_then(|s| s.segment_id),
                contact_id: None,
            };
            let cash_ledger = load_cash_basis_ledger(cx, as_of, filter, None).await?;
            let fp_lines: Vec<ledger::FingerprintLine> = cash_ledger
                .to_detail_lines()
                .into_iter()
                .filter(|l| l.entry_date <= as_of)
                .map(|l| ledger::FingerprintLine {
                    id: l.id,
                    date: l.entry_date,
                    account_id: l.account_id,
                    debit: l.debit(),
                    credit: l.credit(),
                    status: l.status,
                })
                .collect();
            let lines = cash_ledger
                .to_as_of_posted_lines(as_of)
                .map_err(|e| CommandError::Internal(anyhow::anyhow!("cash-basis trial balance lines failed: {e}")))?;
            let accounts_with_unapplied = cash_basis::accounts_with_synthetic(&tb_accounts);
            let report = ledger::trial_balance(&lines, &accounts_with_unapplied, as_of)
                .map_err(|e| CommandError::Internal(anyhow::anyhow!("trial balance calculation failed: {e}")))?;
            (report, ledger::ledger_fingerprint(&fp_lines))
        }
    };

    Ok(json!({
        "as_of": report.as_of,
        "basis": basis,
        "ledger_fingerprint": ledger_fingerprint,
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
    let basis = resolve_basis(cx, input.basis).await?;
    let segment = resolve_segment_filter(cx, input.segment_type_id, input.segment_id).await?;

    let tb_accounts = load_report_accounts(cx).await?;
    let report = match basis {
        AccountingBasis::Accrual => {
            let lines = reports::posted_lines_as_of(&mut cx.tx, as_of, segment).await?;
            ledger::balance_sheet(&lines, &tb_accounts, as_of)
                .map_err(|e| CommandError::Internal(anyhow::anyhow!("balance sheet calculation failed: {e}")))?
        }
        AccountingBasis::Cash => {
            let filter = ReportLineFilter {
                segment_type_id: segment.and_then(|s| s.segment_type_id),
                segment_id: segment.and_then(|s| s.segment_id),
                contact_id: None,
            };
            let cash_ledger = load_cash_basis_ledger(cx, as_of, filter, None).await?;
            let lines = cash_ledger
                .to_as_of_posted_lines(as_of)
                .map_err(|e| CommandError::Internal(anyhow::anyhow!("cash-basis balance sheet lines failed: {e}")))?;
            let accounts_with_unapplied = cash_basis::accounts_with_synthetic(&tb_accounts);
            ledger::balance_sheet(&lines, &accounts_with_unapplied, as_of)
                .map_err(|e| CommandError::Internal(anyhow::anyhow!("balance sheet calculation failed: {e}")))?
        }
    };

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

async fn profit_loss_command(cx: &mut Cx<'_>, input: ProfitLossInput) -> Result<Value, CommandError> {
    let (default_from, default_to) = profit_loss::default_date_range(cx.now.date_naive());
    let from = input.from.unwrap_or(default_from);
    let to = input.to.unwrap_or(default_to);
    if from > to {
        return Err(CommandError::Invalid("from date must be on or before to date".into()));
    }

    let group_seg_type_id = match (input.group_by, input.group_by_segment_type_id) {
        (Some(ProfitLossGroupBy::SegmentType), Some(id)) => Some(id),
        (Some(ProfitLossGroupBy::SegmentType), None) => {
            return Err(CommandError::Invalid(
                "group_by_segment_type_id is required when group_by is segment_type".into(),
            ));
        }
        (Some(ProfitLossGroupBy::Contact), Some(_)) => {
            return Err(CommandError::Invalid(
                "group_by_segment_type_id is only valid when group_by is segment_type".into(),
            ));
        }
        (None, Some(_)) => {
            return Err(CommandError::Invalid(
                "group_by_segment_type_id requires group_by=\"segment_type\"".into(),
            ));
        }
        (Some(ProfitLossGroupBy::Contact), None) | (None, None) => None,
    };

    let basis = resolve_basis(cx, input.basis).await?;
    let segment = resolve_segment_filter(cx, input.segment_type_id, input.segment_id).await?;
    let contact_id = resolve_contact_filter(cx, input.contact_id).await?;
    let filter = ReportLineFilter {
        segment_type_id: segment.and_then(|s| s.segment_type_id),
        segment_id: segment.and_then(|s| s.segment_id),
        contact_id,
    };

    let prior_range = match input.compare {
        Some(ProfitLossCompare::PriorPeriod) => Some(
            profit_loss::prior_period_range(from, to)
                .map_err(|e| CommandError::Invalid(format!("invalid comparison range: {e}")))?,
        ),
        None => None,
    };
    let earliest_from = prior_range.map_or(from, |(pf, _)| pf);

    let base_pl_accounts = load_profit_loss_accounts(cx).await?;
    let pl_accounts = match basis {
        AccountingBasis::Accrual => base_pl_accounts,
        AccountingBasis::Cash => cash_basis::pl_accounts_with_synthetic(&base_pl_accounts),
    };

    match input.group_by {
        None => {
            let lines = match basis {
                AccountingBasis::Accrual => {
                    let rows = reports::posted_lines_with_dimensions(&mut cx.tx, Some(earliest_from), to, filter, None)
                        .await?;
                    rows.into_iter().map(|r| r.line).collect()
                }
                AccountingBasis::Cash => {
                    let cash_ledger = load_cash_basis_ledger(cx, to, filter, None).await?;
                    cash_ledger.to_posted_lines()
                }
            };
            let report = profit_loss::profit_loss(&lines, &pl_accounts, from, to)
                .map_err(|e| CommandError::Internal(anyhow::anyhow!("profit & loss calculation failed: {e}")))?;

            let mut out = Map::new();
            out.insert("from".into(), json!(report.from));
            out.insert("to".into(), json!(report.to));
            out.insert("basis".into(), json!(basis));
            out.insert("revenue".into(), json!(report.revenue));
            out.insert("revenue_total".into(), json!(report.revenue_total));
            out.insert("expenses".into(), json!(report.expenses));
            out.insert("expense_total".into(), json!(report.expense_total));
            out.insert("net_income".into(), json!(report.net_income));

            if let Some((prior_from, prior_to)) = prior_range {
                let prior = profit_loss::profit_loss(&lines, &pl_accounts, prior_from, prior_to)
                    .map_err(|e| CommandError::Internal(anyhow::anyhow!("prior profit & loss failed: {e}")))?;
                let variance = profit_loss::compute_variance(
                    report.revenue_total,
                    report.expense_total,
                    report.net_income,
                    prior.revenue_total,
                    prior.expense_total,
                    prior.net_income,
                )
                .map_err(|e| CommandError::Internal(anyhow::anyhow!("variance calculation failed: {e}")))?;
                out.insert("comparison".into(), comparison_ungrouped_json(&prior, variance));
            }

            out.insert(
                "meta".into(),
                profit_loss_meta(cx.now, from, to, basis, filter, None, None, input.compare, &[]),
            );
            Ok(Value::Object(out))
        }
        Some(ProfitLossGroupBy::SegmentType) => {
            let type_id = group_seg_type_id.expect("validated above");
            // Company-scoped via RLS: foreign segment types return NotFound.
            let seg_type = segments::get_type_by_id(&mut cx.tx, type_id)
                .await?
                .ok_or(CommandError::NotFound("segment_type"))?;
            // Load both active and inactive segments so historical tagged lines
            // retain their segment name rather than falling back to Unassigned.
            let seg_rows = segments::list_segments(&mut cx.tx, Some(seg_type.id), None, None, false).await?;
            let seg_names: HashMap<Uuid, String> = seg_rows.into_iter().map(|s| (s.id, s.name)).collect();
            let require_full = settings::get_or_default(&mut cx.tx, cx.company_id)
                .await?
                .require_full_classification;

            let grouped: Vec<GroupedPostedLine> = match basis {
                AccountingBasis::Accrual => {
                    let rows = reports::posted_lines_with_dimensions(
                        &mut cx.tx,
                        Some(earliest_from),
                        to,
                        filter,
                        Some(seg_type.id),
                    )
                    .await?;
                    rows.into_iter()
                        .map(|r| GroupedPostedLine {
                            line: r.line,
                            group_id: r.group_segment_id,
                        })
                        .collect()
                }
                AccountingBasis::Cash => {
                    let cash_ledger = load_cash_basis_ledger(cx, to, filter, Some(seg_type.id)).await?;
                    cash_ledger.to_grouped_posted_lines(false)
                }
            };

            let report = profit_loss::profit_loss_by_segment(
                &grouped,
                &pl_accounts,
                seg_type.id,
                seg_type.name.clone(),
                &seg_names,
                require_full,
                from,
                to,
            )
            .map_err(|e| CommandError::Internal(anyhow::anyhow!("segment profit & loss calculation failed: {e}")))?;

            if !report.warnings.is_empty() {
                tracing::warn!(
                    company_id = %cx.company_id,
                    segment_type_id = %seg_type.id,
                    warnings = ?report.warnings,
                    "profit & loss segment reconciliation warning"
                );
            }

            let mut out = Map::new();
            out.insert("from".into(), json!(report.from));
            out.insert("to".into(), json!(report.to));
            out.insert("basis".into(), json!(basis));
            out.insert(
                "grouped_by".into(),
                json!({
                    "type": "segment_type",
                    "segment_type_id": report.segment_type_id,
                    "segment_type_name": report.segment_type_name,
                }),
            );
            out.insert("segment_summaries".into(), json!(report.segment_summaries));
            out.insert("revenue".into(), json!(report.revenue));
            out.insert("revenue_total".into(), json!(report.revenue_total));
            out.insert("expenses".into(), json!(report.expenses));
            out.insert("expense_total".into(), json!(report.expense_total));
            out.insert("net_income".into(), json!(report.net_income));
            if report.classification_incomplete {
                out.insert("classification_incomplete".into(), json!(true));
                out.insert("unassigned_count".into(), json!(report.unassigned_count));
            }

            if let Some((prior_from, prior_to)) = prior_range {
                let prior = profit_loss::profit_loss_by_segment(
                    &grouped,
                    &pl_accounts,
                    seg_type.id,
                    seg_type.name,
                    &seg_names,
                    require_full,
                    prior_from,
                    prior_to,
                )
                .map_err(|e| CommandError::Internal(anyhow::anyhow!("prior segment profit & loss failed: {e}")))?;
                if !prior.warnings.is_empty() {
                    tracing::warn!(
                        company_id = %cx.company_id,
                        segment_type_id = %seg_type.id,
                        warnings = ?prior.warnings,
                        "prior profit & loss segment reconciliation warning"
                    );
                }
                let variance = profit_loss::compute_variance(
                    report.revenue_total,
                    report.expense_total,
                    report.net_income,
                    prior.revenue_total,
                    prior.expense_total,
                    prior.net_income,
                )
                .map_err(|e| CommandError::Internal(anyhow::anyhow!("variance calculation failed: {e}")))?;
                out.insert("comparison".into(), comparison_by_segment_json(&prior, variance));
            }

            out.insert(
                "meta".into(),
                profit_loss_meta(
                    cx.now,
                    from,
                    to,
                    basis,
                    filter,
                    input.group_by,
                    Some(type_id),
                    input.compare,
                    &report.warnings,
                ),
            );
            Ok(Value::Object(out))
        }
        Some(ProfitLossGroupBy::Contact) => {
            let grouped: Vec<GroupedPostedLine> = match basis {
                AccountingBasis::Accrual => {
                    let rows = reports::posted_lines_with_dimensions(&mut cx.tx, Some(earliest_from), to, filter, None)
                        .await?;
                    rows.into_iter()
                        .map(|r| GroupedPostedLine {
                            line: r.line,
                            group_id: r.contact_id,
                        })
                        .collect()
                }
                AccountingBasis::Cash => {
                    let cash_ledger = load_cash_basis_ledger(cx, to, filter, None).await?;
                    cash_ledger.to_grouped_posted_lines(true)
                }
            };
            // Load company contact names (including archived contacts so
            // historical entries keep their name) for every contact referenced
            // across the current and optional prior comparison ranges.
            let contact_ids: Vec<Uuid> = grouped
                .iter()
                .filter_map(|r| r.group_id)
                .collect::<HashSet<_>>()
                .into_iter()
                .collect();
            let contact_names: HashMap<Uuid, String> = contacts::get_many_by_ids(&mut cx.tx, &contact_ids)
                .await?
                .into_iter()
                .map(|c| (c.id, c.name))
                .collect();

            let report = profit_loss::profit_loss_by_contact(&grouped, &pl_accounts, &contact_names, from, to)
                .map_err(|e| {
                    CommandError::Internal(anyhow::anyhow!("contact profit & loss calculation failed: {e}"))
                })?;

            if !report.warnings.is_empty() {
                tracing::warn!(
                    company_id = %cx.company_id,
                    warnings = ?report.warnings,
                    "profit & loss contact reconciliation warning"
                );
            }

            let mut out = Map::new();
            out.insert("from".into(), json!(report.from));
            out.insert("to".into(), json!(report.to));
            out.insert("basis".into(), json!(basis));
            out.insert("grouped_by".into(), json!({ "type": "contact" }));
            out.insert("contact_summaries".into(), json!(report.contact_summaries));
            out.insert("revenue".into(), json!(report.revenue));
            out.insert("revenue_total".into(), json!(report.revenue_total));
            out.insert("expenses".into(), json!(report.expenses));
            out.insert("expense_total".into(), json!(report.expense_total));
            out.insert("net_income".into(), json!(report.net_income));

            if let Some((prior_from, prior_to)) = prior_range {
                let prior = profit_loss::profit_loss_by_contact(
                    &grouped,
                    &pl_accounts,
                    &contact_names,
                    prior_from,
                    prior_to,
                )
                .map_err(|e| CommandError::Internal(anyhow::anyhow!("prior contact profit & loss failed: {e}")))?;
                if !prior.warnings.is_empty() {
                    tracing::warn!(
                        company_id = %cx.company_id,
                        warnings = ?prior.warnings,
                        "prior profit & loss contact reconciliation warning"
                    );
                }
                let variance = profit_loss::compute_variance(
                    report.revenue_total,
                    report.expense_total,
                    report.net_income,
                    prior.revenue_total,
                    prior.expense_total,
                    prior.net_income,
                )
                .map_err(|e| CommandError::Internal(anyhow::anyhow!("variance calculation failed: {e}")))?;
                out.insert("comparison".into(), comparison_by_contact_json(&prior, variance));
            }

            out.insert(
                "meta".into(),
                profit_loss_meta(
                    cx.now,
                    from,
                    to,
                    basis,
                    filter,
                    input.group_by,
                    None,
                    input.compare,
                    &report.warnings,
                ),
            );
            Ok(Value::Object(out))
        }
    }
}

async fn load_cash_flow_accounts(cx: &mut Cx<'_>) -> Result<Vec<CashFlowAccount>, CommandError> {
    // Load all accounts (active and inactive) so inactive cash accounts and
    // counterparts with activity are included rather than silently dropped.
    let all_accounts = accounts::list(&mut cx.tx, None, None).await?;
    Ok(all_accounts
        .into_iter()
        .map(|a| CashFlowAccount {
            id: a.id,
            number: a.number,
            name: a.name,
            account_type: a.account_type,
            sub_type: a.sub_type,
            cash_flow_category: a.cash_flow_category,
            active: a.active,
        })
        .collect())
}

fn cash_flow_meta(
    now: DateTime<Utc>,
    from: NaiveDate,
    to: NaiveDate,
    basis: AccountingBasis,
    segment: Option<SegmentFilter>,
    warnings: &[String],
) -> Value {
    let mut params = Map::new();
    params.insert("from".into(), json!(from));
    params.insert("to".into(), json!(to));
    params.insert("basis".into(), json!(basis));
    if let Some(filter) = segment {
        if let Some(type_id) = filter.segment_type_id {
            params.insert("segment_type_id".into(), json!(type_id));
        }
        if let Some(seg_id) = filter.segment_id {
            params.insert("segment_id".into(), json!(seg_id));
        }
    }

    let mut meta = Map::new();
    meta.insert("generated_at".into(), json!(now));
    meta.insert("schema_version".into(), json!(REPORT_SCHEMA_VERSION));
    meta.insert("params".into(), Value::Object(params));
    if !warnings.is_empty() {
        meta.insert("warnings".into(), json!(warnings));
    }
    Value::Object(meta)
}

async fn cash_flow_command(cx: &mut Cx<'_>, input: CashFlowInput) -> Result<Value, CommandError> {
    let (default_from, default_to) = cash_flow::default_date_range(cx.now.date_naive());
    let from = input.from.unwrap_or(default_from);
    let to = input.to.unwrap_or(default_to);
    if from > to {
        return Err(CommandError::Invalid("from date must be on or before to date".into()));
    }

    let basis = resolve_basis(cx, input.basis).await?;
    let segment = resolve_segment_filter(cx, input.segment_type_id, input.segment_id).await?;

    let cf_accounts = load_cash_flow_accounts(cx).await?;
    let cash_account_ids: Vec<Uuid> = cf_accounts
        .iter()
        .filter(|a| a.is_cash_account())
        .map(|a| a.id)
        .collect();

    let (cash_start, cash_end) =
        reports::posted_cash_balance_range(&mut cx.tx, &cash_account_ids, from, to, segment).await?;
    let lines = reports::posted_cash_flow_lines_in_range(&mut cx.tx, &cash_account_ids, from, to, segment).await?;

    let report = cash_flow::cash_flow(&lines, &cf_accounts, from, to, cash_start, cash_end)
        .map_err(|e| CommandError::Internal(anyhow::anyhow!("cash flow calculation failed: {e}")))?;

    if !report.warnings.is_empty() {
        tracing::warn!(
            company_id = %cx.company_id,
            from = %report.from,
            to = %report.to,
            warnings = ?report.warnings,
            "cash flow statement reconciliation warning"
        );
    }

    Ok(json!({
        "from": report.from,
        "to": report.to,
        "basis": basis,
        "method": report.method,
        "operating": report.operating,
        "investing": report.investing,
        "financing": report.financing,
        "other": report.other,
        "net_change": report.net_change,
        "cash_start": report.cash_start,
        "cash_end": report.cash_end,
        "in_balance": report.in_balance,
        "meta": cash_flow_meta(cx.now, report.from, report.to, basis, segment, &report.warnings),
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

    let basis = resolve_basis(cx, input.basis).await?;

    let tb_accounts = load_report_accounts(cx).await?;
    let (bs, pl) = match basis {
        AccountingBasis::Accrual => {
            let lines = reports::posted_lines_as_of(&mut cx.tx, as_of, None).await?;
            let bs = ledger::balance_sheet(&lines, &tb_accounts, as_of)
                .map_err(|e| CommandError::Internal(anyhow::anyhow!("balance sheet calculation failed: {e}")))?;
            let pl = ledger::profit_loss_totals(&lines, &tb_accounts, from, as_of)
                .map_err(|e| CommandError::Internal(anyhow::anyhow!("profit & loss calculation failed: {e}")))?;
            (bs, pl)
        }
        AccountingBasis::Cash => {
            let cash_ledger = load_cash_basis_ledger(cx, as_of, ReportLineFilter::default(), None).await?;
            let bs_lines = cash_ledger
                .to_as_of_posted_lines(as_of)
                .map_err(|e| CommandError::Internal(anyhow::anyhow!("cash-basis snapshot lines failed: {e}")))?;
            let pl_lines = cash_ledger.to_posted_lines();
            let accounts_with_unapplied = cash_basis::accounts_with_synthetic(&tb_accounts);
            let bs = ledger::balance_sheet(&bs_lines, &accounts_with_unapplied, as_of)
                .map_err(|e| CommandError::Internal(anyhow::anyhow!("balance sheet calculation failed: {e}")))?;
            let pl = ledger::profit_loss_totals(&pl_lines, &accounts_with_unapplied, from, as_of)
                .map_err(|e| CommandError::Internal(anyhow::anyhow!("profit & loss calculation failed: {e}")))?;
            (bs, pl)
        }
    };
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
    basis: Option<AccountingBasis>,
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
    basis: AccountingBasis,
) -> Result<Option<TrialBalanceAccount>, CommandError> {
    match (account_id, account_number) {
        (Some(_), Some(_)) => Err(CommandError::Invalid(
            "provide at most one of account_id or account_number".into(),
        )),
        (Some(id), None) => {
            if basis == AccountingBasis::Cash
                && let Some(synth) = cash_basis::resolve_synthetic_account(Some(id), None)
            {
                return Ok(Some(synth));
            }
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
            if basis == AccountingBasis::Cash
                && let Some(synth) = cash_basis::resolve_synthetic_account(None, Some(num))
            {
                return Ok(Some(synth));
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

    let basis = resolve_basis(cx, input.basis).await?;
    let segment = resolve_segment_filter(cx, input.segment_type_id, input.segment_id).await?;
    let account = resolve_optional_account(cx, input.account_id, input.account_number, basis).await?;

    if let Some(acct) = account {
        let report = match basis {
            AccountingBasis::Accrual => {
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
                general_ledger::account_general_ledger(&acct, opening_totals, &lines, from, to, input.exclude_closing)
                    .map_err(|e| CommandError::Internal(anyhow::anyhow!("general ledger calculation failed: {e}")))?
            }
            AccountingBasis::Cash => {
                let filter = ReportLineFilter {
                    segment_type_id: segment.and_then(|s| s.segment_type_id),
                    segment_id: segment.and_then(|s| s.segment_id),
                    contact_id: None,
                };
                let cash_ledger = load_cash_basis_ledger(cx, to, filter, None).await?;
                let opening_totals = if input.exclude_closing {
                    ledger::AccountTotals {
                        account_id: acct.id,
                        debit: visibooks_domain::Cents::ZERO,
                        credit: visibooks_domain::Cents::ZERO,
                    }
                } else {
                    cash_ledger.opening_totals_before(acct.id, from).map_err(|e| {
                        CommandError::Internal(anyhow::anyhow!("cash-basis opening balance failed: {e}"))
                    })?
                };
                let detail_lines = cash_ledger.to_detail_lines();
                let mut report = general_ledger::account_general_ledger(
                    &acct,
                    opening_totals,
                    &detail_lines,
                    from,
                    to,
                    input.exclude_closing,
                )
                .map_err(|e| CommandError::Internal(anyhow::anyhow!("general ledger calculation failed: {e}")))?;
                report.attach_cash_basis_lineage(|id| cash_ledger.lineage_for(id).cloned());
                report
            }
        };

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
    let report = match basis {
        AccountingBasis::Accrual => {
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
            general_ledger::all_accounts_general_ledger(
                &all_accounts,
                &lines,
                from,
                to,
                input.exclude_closing,
                max_lines,
            )
            .map_err(|e| match e {
                GeneralLedgerError::ReportTooLarge { .. } => CommandError::refused(e.code(), e.to_string()),
                GeneralLedgerError::Ledger(le) => {
                    CommandError::Internal(anyhow::anyhow!("general ledger failed: {le}"))
                }
            })?
        }
        AccountingBasis::Cash => {
            let filter = ReportLineFilter {
                segment_type_id: segment.and_then(|s| s.segment_type_id),
                segment_id: segment.and_then(|s| s.segment_id),
                contact_id: None,
            };
            let cash_ledger = load_cash_basis_ledger(cx, to, filter, None).await?;
            let detail_lines = cash_ledger.to_detail_lines();
            let all_accounts = cash_basis::accounts_with_synthetic(&load_report_accounts(cx).await?);
            let mut report = general_ledger::all_accounts_general_ledger(
                &all_accounts,
                &detail_lines,
                from,
                to,
                input.exclude_closing,
                max_lines,
            )
            .map_err(|e| match e {
                GeneralLedgerError::ReportTooLarge { .. } => CommandError::refused(e.code(), e.to_string()),
                GeneralLedgerError::Ledger(le) => {
                    CommandError::Internal(anyhow::anyhow!("general ledger failed: {le}"))
                }
            })?;
            report.attach_cash_basis_lineage(|id| cash_ledger.lineage_for(id).cloned());
            report
        }
    };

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
    let basis = resolve_basis(cx, input.basis).await?;
    let acct = resolve_optional_account(cx, input.account_id, input.account_number, basis)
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
    let (report, range_totals) = match basis {
        AccountingBasis::Accrual => {
            let filter = RangeLineFilter {
                from,
                to,
                account_id: Some(acct.id),
                exclude_closing: false,
                segment,
            };
            // Fetch limit + 1 rows so we know whether additional lines exist without a
            // separate count query and never truncate silently.
            let fetched =
                reports::posted_detail_lines_in_range(&mut cx.tx, &filter, cursor, Some((limit + 1) as i64)).await?;
            let report = general_ledger::account_activity(&acct, &fetched, from, to, cursor, limit)
                .map_err(|e| CommandError::Internal(anyhow::anyhow!("account activity calculation failed: {e}")))?;
            // Compute the whole-range net change across from..=to using the exact same
            // RangeLineFilter so paginated callers reading any single page still see
            // the full range change (equals general ledger closing - opening).
            let range_totals = reports::posted_account_totals_in_range(&mut cx.tx, acct.id, &filter).await?;
            (report, range_totals)
        }
        AccountingBasis::Cash => {
            let filter = ReportLineFilter {
                segment_type_id: segment.and_then(|s| s.segment_type_id),
                segment_id: segment.and_then(|s| s.segment_id),
                contact_id: None,
            };
            let cash_ledger = load_cash_basis_ledger(cx, to, filter, None).await?;
            let detail_lines = cash_ledger.to_detail_lines();
            let mut report = general_ledger::account_activity(&acct, &detail_lines, from, to, cursor, limit)
                .map_err(|e| CommandError::Internal(anyhow::anyhow!("account activity calculation failed: {e}")))?;
            report.attach_cash_basis_lineage(|id| cash_ledger.lineage_for(id).cloned());
            let range_totals = cash_ledger
                .range_totals(acct.id, from, to, false)
                .map_err(|e| CommandError::Internal(anyhow::anyhow!("cash-basis range totals failed: {e}")))?;
            (report, range_totals)
        }
    };

    let range_net_change = match acct.normal_balance {
        visibooks_domain::account::NormalBalance::Debit => range_totals.debit.checked_sub(range_totals.credit),
        visibooks_domain::account::NormalBalance::Credit => range_totals.credit.checked_sub(range_totals.debit),
    }
    .ok_or_else(|| CommandError::Internal(anyhow::anyhow!("account activity range_net_change overflow")))?;

    let mut params = Map::new();
    params.insert("account_id".into(), json!(acct.id));
    params.insert("from".into(), json!(report.from));
    params.insert("to".into(), json!(report.to));
    params.insert("basis".into(), json!(basis));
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
        "basis": basis,
        "line_count": report.line_count,
        "net_change": report.net_change,
        "range_net_change": range_net_change,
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

    let reader = crate::invariants::CrossCompanyReader::from_cx(cx);
    let report = period_cmd::evaluate_close_readiness(
        &period_cmd::close_checks_with_reader(reader),
        &mut cx.tx,
        cx.company_id,
        &period,
        cx.now,
    )
    .await?;

    serde_json::to_value(report).map_err(|e| CommandError::Internal(e.into()))
}

// ── Job cost transactions view (issue #121) ───────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct JobTransactionsInput {
    segment_type_id: Option<Uuid>,
    segment_id: Uuid,
    from: Option<NaiveDate>,
    to: Option<NaiveDate>,
    limit: Option<i64>,
    cursor: Option<String>,
}

async fn job_transactions(cx: &mut Cx<'_>, input: JobTransactionsInput) -> Result<Value, CommandError> {
    use visibooks_domain::job_transactions::{
        JOB_TRANSACTIONS_DEFAULT_LIMIT, JOB_TRANSACTIONS_MAX_LIMIT, JobTransactionSourceInputs, JobTransactionsCursor,
        resolve_source_document,
    };
    use visibooks_domain::ledger::Side;

    if let (Some(from), Some(to)) = (input.from, input.to)
        && from > to
    {
        return Err(CommandError::Invalid("from date must be on or before to date".into()));
    }

    let limit = match input.limit {
        Some(n) if n < 1 || n > JOB_TRANSACTIONS_MAX_LIMIT as i64 => {
            return Err(CommandError::Invalid(format!(
                "limit must be between 1 and {JOB_TRANSACTIONS_MAX_LIMIT}"
            )));
        }
        Some(n) => n as usize,
        None => JOB_TRANSACTIONS_DEFAULT_LIMIT,
    };

    let cursor = match input.cursor.as_deref() {
        Some(raw) => {
            Some(JobTransactionsCursor::decode(raw).map_err(|_| CommandError::Invalid("invalid cursor".into()))?)
        }
        None => None,
    };

    if let Some(type_id) = input.segment_type_id
        && segments::get_type_by_id(&mut cx.tx, type_id).await?.is_none()
    {
        return Err(CommandError::NotFound("segment_type"));
    }

    let seg = segments::get_segment_by_id(&mut cx.tx, input.segment_id)
        .await?
        .ok_or(CommandError::NotFound("segment"))?;
    if let Some(type_id) = input.segment_type_id
        && seg.segment_type_id != type_id
    {
        return Err(CommandError::refused(
            "segment_wrong_type",
            "segment does not belong to the given segment_type_id",
        ));
    }

    let seg_type = segments::get_type_by_id(&mut cx.tx, seg.segment_type_id)
        .await?
        .ok_or(CommandError::NotFound("segment_type"))?;

    let filter = reports::JobTransactionsFilter {
        segment_type_id: seg.segment_type_id,
        segment_id: seg.id,
        from: input.from,
        to: input.to,
    };

    // Fetch limit + 1 rows so we know deterministically whether another page exists.
    let mut rows = reports::job_transactions_page(&mut cx.tx, &filter, cursor, (limit + 1) as i64).await?;
    let has_more = rows.len() > limit;
    if has_more {
        rows.truncate(limit);
    }
    let next_cursor = if has_more {
        rows.last().map(|r| {
            JobTransactionsCursor {
                entry_date: r.entry_date,
                line_id: r.id,
            }
            .encode()
        })
    } else {
        None
    };

    // Totals and vendor summaries are always computed in SQL over the entire
    // queried date range, never from the truncated page.
    let totals = reports::job_transactions_totals(&mut cx.tx, &filter).await?;
    let vendors = reports::job_transactions_vendor_summaries(&mut cx.tx, &filter).await?;

    let transactions: Vec<Value> = rows
        .into_iter()
        .map(|row| {
            let (debit_cents, credit_cents) = match row.side {
                Side::Debit => (row.amount, visibooks_domain::Cents::ZERO),
                Side::Credit => (visibooks_domain::Cents::ZERO, row.amount),
            };
            let memo = general_ledger::effective_line_memo(row.line_memo.as_deref(), row.entry_memo.as_deref());
            let source = resolve_source_document(JobTransactionSourceInputs {
                journal_entry_id: row.journal_entry_id,
                bill_id: row.bill_id,
                bill_number: row.bill_number.as_deref(),
                invoice_id: row.invoice_id,
                invoice_number: row.invoice_number.as_deref(),
                imported_transaction_id: row.imported_transaction_id,
                imported_transaction_description: row.imported_transaction_description.as_deref(),
            });
            json!({
                "id": row.id,
                "entry_date": row.entry_date,
                "journal_entry_id": row.journal_entry_id,
                "account_id": row.account_id,
                "account_number": row.account_number,
                "account_name": row.account_name,
                "account_type": row.account_type,
                "debit_cents": debit_cents,
                "credit_cents": credit_cents,
                "memo": memo,
                "contact_id": row.contact_id,
                "contact_name": row.contact_name,
                "source_type": source.source_type,
                "source_label": source.source_label,
                "source_id": source.source_id,
            })
        })
        .collect();

    let mut params = Map::new();
    params.insert("segment_type_id".into(), json!(seg.segment_type_id));
    params.insert("segment_id".into(), json!(seg.id));
    if let Some(from) = input.from {
        params.insert("from".into(), json!(from));
    }
    if let Some(to) = input.to {
        params.insert("to".into(), json!(to));
    }
    params.insert("limit".into(), json!(limit));
    if let Some(raw_cursor) = input.cursor {
        params.insert("cursor".into(), json!(raw_cursor));
    }

    Ok(json!({
        "segment_type": {
            "id": seg_type.id,
            "code": seg_type.code,
            "name": seg_type.name,
        },
        "segment": {
            "id": seg.id,
            "code": seg.code,
            "name": seg.name,
            "status": seg.status,
            "active": seg.active,
        },
        "from": input.from,
        "to": input.to,
        "transactions": transactions,
        "page_count": transactions.len(),
        "total_count": totals.transaction_count,
        "totals": totals,
        "vendors": vendors,
        "has_more": has_more,
        "next_cursor": next_cursor,
        "meta": {
            "generated_at": cx.now,
            "schema_version": REPORT_SCHEMA_VERSION,
            "params": params,
        },
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EmptyReportInput {}

async fn feed_health(cx: &mut Cx<'_>, _input: EmptyReportInput) -> Result<Value, CommandError> {
    let drift_inputs = store_feed_health::load_balance_drift_inputs(&mut cx.tx).await?;
    let unavailable_inputs = store_feed_health::load_balance_check_unavailable_inputs(&mut cx.tx).await?;
    let conn_inputs = store_feed_health::load_connection_health_inputs(&mut cx.tx).await?;
    let (stale_candidates, last_by_feed, pending_rows) = store_feed_health::load_stale_feeds_inputs(&mut cx.tx).await?;

    let balance_drift = domain_feed_health::evaluate_bank_balance_drift(&drift_inputs, cx.now);
    let balance_check_unavailable = domain_feed_health::evaluate_balance_check_unavailable(&unavailable_inputs);
    let disconnected_feeds = domain_feed_health::evaluate_disconnected_feeds(&conn_inputs, cx.now);
    let stale_report =
        domain_feed_health::evaluate_stale_feeds(&stale_candidates, &last_by_feed, &pending_rows, cx.now.date_naive());

    let report = domain_feed_health::build_feed_health_report(
        balance_drift,
        balance_check_unavailable,
        disconnected_feeds,
        stale_report.stale_feeds,
        cx.now,
    );

    serde_json::to_value(report).map_err(|e| CommandError::Internal(e.into()))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ArAgingReportInput {
    as_of: Option<NaiveDate>,
    date_basis: Option<AgingDateBasis>,
    currency: Option<String>,
    contact_id: Option<Uuid>,
}

/// Computes accounts receivable aging as of `as_of` using the single pure
/// domain function [`domain_ar_aging::compute_ar_aging`].
///
/// SEAM(#73): Credit notes and credit note applications are loaded as empty
/// slices inside [`store_ar_aging::load_ar_aging_inputs`] until #73 lands.
/// SEAM(#80): Customer statements will reuse `load_ar_aging_inputs` +
/// `compute_ar_aging` with `contact_id` and `currency` filters set.
async fn ar_aging(cx: &mut Cx<'_>, input: ArAgingReportInput) -> Result<Value, CommandError> {
    let as_of = input.as_of.unwrap_or_else(|| cx.now.date_naive());
    let date_basis = input.date_basis.unwrap_or_default();
    let contact_id = resolve_contact_filter(cx, input.contact_id).await?;
    let currency = match input.currency.as_deref() {
        Some(raw) => Some(
            visibooks_domain::invoice::normalize_currency(Some(raw))
                .map_err(|e| CommandError::Invalid(e.to_string()))?,
        ),
        None => None,
    };

    let filter = ArAgingQueryFilter {
        contact_id,
        currency: currency.clone(),
    };
    let loaded = store_ar_aging::load_ar_aging_inputs(&mut cx.tx, cx.company_id, as_of, &filter).await?;
    let report = domain_ar_aging::compute_ar_aging(loaded.as_domain_input(as_of, date_basis))
        .map_err(|e| CommandError::Internal(e.into()))?;

    let mut params = Map::new();
    params.insert("as_of".into(), json!(as_of));
    params.insert("date_basis".into(), json!(date_basis));
    if let Some(cur) = currency {
        params.insert("currency".into(), json!(cur));
    }
    if let Some(cid) = contact_id {
        params.insert("contact_id".into(), json!(cid));
    }

    let mut meta = Map::new();
    meta.insert("generated_at".into(), json!(cx.now));
    meta.insert("schema_version".into(), json!(REPORT_SCHEMA_VERSION));
    meta.insert("params".into(), Value::Object(params));
    if !report.warnings.is_empty() {
        meta.insert("warnings".into(), json!(report.warnings));
    }

    Ok(json!({
        "as_of": report.as_of,
        "date_basis": report.date_basis,
        "invoice_count": report.invoice_count,
        "without_ledger_entry": report.without_ledger_entry,
        "issue_date_collapsed": report.issue_date_collapsed,
        "issue_date_top_share": report.issue_date_top_share,
        "currencies": report.currencies,
        "control_tie_out": report.control_tie_out,
        "warnings": report.warnings,
        "meta": Value::Object(meta),
    }))
}

// ── AP aging report (issue #93) ───────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ApAgingInput {
    as_of: Option<NaiveDate>,
    currency: Option<String>,
}

async fn ap_aging_command(cx: &mut Cx<'_>, input: ApAgingInput) -> Result<Value, CommandError> {
    let as_of = input.as_of.unwrap_or_else(|| cx.now.date_naive());
    let currency =
        bill::normalize_currency(input.currency.as_deref()).map_err(|e| CommandError::Invalid(e.to_string()))?;

    let rows = bills::open_bills_as_of(&mut cx.tx, as_of, &currency).await?;
    let domain_inputs: Vec<ApAgingBillInput> = rows
        .into_iter()
        .map(|r| ApAgingBillInput {
            id: r.id,
            bill_number: r.bill_number,
            contact_id: r.contact_id,
            contact_name: r.contact_name,
            issue_date: r.issue_date,
            due_date: r.due_date,
            posted_on: r.posted_on,
            currency: r.currency,
            balance_due_cents: r.balance_due_cents,
        })
        .collect();

    let report = ap_aging::ap_aging(&domain_inputs, as_of, &currency).map_err(|e| match e {
        ApAgingError::InvalidCurrency => CommandError::Invalid(e.to_string()),
        ApAgingError::AmountOverflow => CommandError::Internal(anyhow::anyhow!("AP aging calculation failed: {e}")),
    })?;

    Ok(json!({
        "as_of": report.as_of,
        "currency": report.currency,
        "buckets": report.buckets,
        "totals": report.totals,
        "grand_total": report.grand_total,
        "bill_count": report.bill_count,
        "meta": {
            "generated_at": cx.now,
            "schema_version": REPORT_SCHEMA_VERSION,
            "params": {
                "as_of": report.as_of,
                "currency": report.currency,
            },
        },
    }))
}

// ── 1099-NEC vendor payment report (issue #94) ────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Vendor1099Input {
    year: Option<i32>,
}

async fn vendor_1099_command(cx: &mut Cx<'_>, input: Vendor1099Input) -> Result<Value, CommandError> {
    let raw_year = input.year.unwrap_or_else(|| cx.now.date_naive().year());
    let year = vendor_1099::validate_year(raw_year).map_err(|e| CommandError::Invalid(e.to_string()))?;

    let loaded = store_vendor_1099::load_vendor_1099_inputs(&mut cx.tx, year).await?;
    let report =
        vendor_1099::vendor_1099_report(&loaded.contacts, &loaded.applications, year).map_err(|e| match e {
            Vendor1099Error::InvalidYear(_) => CommandError::Invalid(e.to_string()),
            Vendor1099Error::AmountOverflow => {
                CommandError::Internal(anyhow::anyhow!("1099 report calculation failed: {e}"))
            }
        })?;

    Ok(json!({
        "year": report.year,
        "rule": report.rule,
        "vendors": report.vendors,
        "grand_total": report.grand_total,
        "total_bill_count": report.total_bill_count,
        "excluded_bills": report.excluded_bills,
        "excluded_total_cents": report.excluded_total_cents,
        "meta": {
            "generated_at": cx.now,
            "schema_version": REPORT_SCHEMA_VERSION,
            "params": {
                "year": report.year,
            },
        },
    }))
}

// ── Contact statement report (issue #80) ──────────────────────────────────────

const MAX_STATEMENT_CONTACTS: usize = 200;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ContactStatementReportInput {
    contact_id: Option<Uuid>,
    contact_ids: Option<Vec<Uuid>>,
    from: Option<NaiveDate>,
    to: Option<NaiveDate>,
    currency: Option<String>,
    #[serde(default)]
    include_ap: bool,
}

async fn contact_statement_report(cx: &mut Cx<'_>, input: ContactStatementReportInput) -> Result<Value, CommandError> {
    let (single_mode, requested_ids): (bool, Vec<Uuid>) = match (input.contact_id, input.contact_ids) {
        (Some(_), Some(_)) => {
            return Err(CommandError::Invalid(
                "provide either contact_id or contact_ids, not both".into(),
            ));
        }
        (Some(id), None) => (true, vec![id]),
        (None, Some(ids)) => {
            if ids.is_empty() {
                return Err(CommandError::Invalid("contact_id or contact_ids is required".into()));
            }
            if ids.len() > MAX_STATEMENT_CONTACTS {
                return Err(CommandError::Invalid(format!(
                    "contact_ids cannot exceed {MAX_STATEMENT_CONTACTS} contacts"
                )));
            }
            let mut seen = HashSet::with_capacity(ids.len());
            let deduped: Vec<Uuid> = ids.into_iter().filter(|id| seen.insert(*id)).collect();
            (false, deduped)
        }
        (None, None) => {
            return Err(CommandError::Invalid("contact_id or contact_ids is required".into()));
        }
    };

    let to = input.to.unwrap_or_else(|| cx.now.date_naive());
    if let Some(from) = input.from
        && from > to
    {
        return Err(CommandError::Invalid(format!(
            "from date ({from}) must be on or before to date ({to})"
        )));
    }
    let currency = visibooks_domain::invoice::normalize_currency(input.currency.as_deref())
        .map_err(|e| CommandError::Invalid(e.to_string()))?;

    let mut statements = Vec::with_capacity(requested_ids.len());
    let mut total_balance_due_cents = visibooks_domain::Cents::ZERO;
    let mut total_overdue_cents = visibooks_domain::Cents::ZERO;

    for cid in &requested_ids {
        let contact = contacts::get_by_id(&mut cx.tx, *cid)
            .await?
            .ok_or(CommandError::NotFound("contact"))?;
        let stmt = contact_statement_cmd::compute_statement_for_contact(
            cx,
            &contact,
            input.from,
            to,
            &currency,
            input.include_ap,
        )
        .await?;
        total_balance_due_cents = total_balance_due_cents
            .checked_add(stmt.balance_due_cents)
            .ok_or_else(|| CommandError::Internal(anyhow::anyhow!("statement combined balance overflow")))?;
        total_overdue_cents = total_overdue_cents
            .checked_add(stmt.overdue_cents)
            .ok_or_else(|| CommandError::Internal(anyhow::anyhow!("statement combined overdue overflow")))?;
        statements.push(stmt);
    }

    let mut params = Map::new();
    if single_mode {
        params.insert("contact_id".into(), json!(requested_ids[0]));
    } else {
        params.insert("contact_ids".into(), json!(requested_ids));
    }
    if let Some(from) = input.from {
        params.insert("from".into(), json!(from));
    }
    params.insert("to".into(), json!(to));
    params.insert("currency".into(), json!(currency));
    params.insert("include_ap".into(), json!(input.include_ap));

    let mut resp = Map::new();
    resp.insert("count".into(), json!(statements.len()));
    resp.insert("currency".into(), json!(currency));
    resp.insert("to".into(), json!(to));
    resp.insert("total_balance_due_cents".into(), json!(total_balance_due_cents));
    resp.insert("total_overdue_cents".into(), json!(total_overdue_cents));

    if single_mode && let Some(first) = statements.first() {
        resp.insert("contact".into(), json!(first.contact));
        resp.insert("from".into(), json!(first.from));
        resp.insert("balance_due_cents".into(), json!(first.balance_due_cents));
        resp.insert("overdue_cents".into(), json!(first.overdue_cents));
        if let Some(ar) = &first.ar {
            resp.insert("ar".into(), json!(ar));
        }
        if let Some(ap) = &first.ap {
            resp.insert("ap".into(), json!(ap));
        }
    }

    resp.insert("statements".into(), json!(statements));
    resp.insert(
        "meta".into(),
        json!({
            "generated_at": cx.now,
            "schema_version": REPORT_SCHEMA_VERSION,
            "params": Value::Object(params),
        }),
    );

    Ok(Value::Object(resp))
}

// ── Consolidated statements (issue #109) ──────────────────────────────────────

const CONSOLIDATION_MAX_COMPANIES: usize = 100;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ConsolidationInput {
    company_ids: Vec<Uuid>,
    from: Option<NaiveDate>,
    to: Option<NaiveDate>,
    basis: Option<AccountingBasis>,
}

/// Loads one company's accounts and report lines inside its own RLS-scoped
/// transaction (never bypassing RLS).
async fn load_consolidation_entity_in_tx(
    tx: &mut visibooks_store::Tx,
    company: &visibooks_store::access::Company,
    to: NaiveDate,
    basis: AccountingBasis,
) -> Result<visibooks_domain::consolidation::ConsolidationEntityInput, CommandError> {
    use visibooks_domain::consolidation::{ConsolidationAccount, ConsolidationEntityInput};

    let raw_accounts = accounts::list(tx, None, None).await?;
    let mut consolidation_accounts: Vec<ConsolidationAccount> = raw_accounts
        .iter()
        .map(|a| ConsolidationAccount {
            id: a.id,
            number: a.number.clone(),
            name: a.name.clone(),
            account_type: a.account_type,
            normal_balance: a.normal_balance,
            active: a.active,
            counterparty_company_id: a.counterparty_company_id,
            faces_owner: a.faces_owner,
        })
        .collect();

    let (balance_sheet_lines, income_lines) = match basis {
        AccountingBasis::Accrual => {
            let lines = reports::posted_lines_as_of(tx, to, None).await?;
            (lines.clone(), lines)
        }
        AccountingBasis::Cash => {
            let metas: Vec<CashBasisAccountMeta> = raw_accounts
                .iter()
                .map(|a| CashBasisAccountMeta {
                    id: a.id,
                    sub_type: a.sub_type,
                })
                .collect();
            let cb_input = reports::load_cash_basis_inputs(tx, metas, to, ReportLineFilter::default(), None).await?;
            let cb_ledger = cash_basis::transform_to_cash_basis(&cb_input)
                .map_err(|e| CommandError::Internal(anyhow::anyhow!("cash-basis transformation failed: {e}")))?;

            // Include synthetic unapplied accounts so cash-basis balance sheets tie.
            for synth in [
                cash_basis::unapplied_customer_payments_account(),
                cash_basis::unapplied_vendor_prepayments_account(),
            ] {
                if !consolidation_accounts.iter().any(|a| a.id == synth.id) {
                    consolidation_accounts.push(ConsolidationAccount {
                        id: synth.id,
                        number: synth.number,
                        name: synth.name,
                        account_type: synth.account_type,
                        normal_balance: synth.normal_balance,
                        active: synth.active,
                        counterparty_company_id: None,
                        faces_owner: false,
                    });
                }
            }

            let bs_lines = cb_ledger
                .to_as_of_posted_lines(to)
                .map_err(|e| CommandError::Internal(anyhow::anyhow!("cash-basis balance sheet lines failed: {e}")))?;
            let is_lines = cb_ledger.to_posted_lines();
            (bs_lines, is_lines)
        }
    };

    Ok(ConsolidationEntityInput {
        id: company.id,
        name: company.name.clone(),
        base_currency: company.base_currency.clone(),
        accounts: consolidation_accounts,
        balance_sheet_lines,
        income_lines,
    })
}

/// Computes read-only consolidated (or combined) financial statements across
/// an explicit list of companies the caller has `Permission::Read` on.
///
/// Scoping: explicit `company_ids` list (works identically on self-hosted and
/// hosted suite installs). Every listed company is checked for caller read
/// access before reading any ledger data; if any company is missing or
/// unreadable, the whole request is refused (never silently dropped). Each
/// company's ledger is read inside its own `Store::begin(company_id)` RLS
/// transaction.
async fn consolidation_report(cx: &mut Cx<'_>, input: ConsolidationInput) -> Result<Value, CommandError> {
    use visibooks_domain::consolidation::{self, CONSOLIDATION_SCHEMA_VERSION, ConsolidationError};
    use visibooks_domain::permissions::{self, Permission};
    use visibooks_store::access;

    if input.company_ids.len() < 2 {
        return Err(CommandError::Invalid(
            "at least two companies are required to consolidate".into(),
        ));
    }
    if input.company_ids.len() > CONSOLIDATION_MAX_COMPANIES {
        return Err(CommandError::Invalid(format!(
            "at most {CONSOLIDATION_MAX_COMPANIES} companies may be consolidated at once"
        )));
    }

    let mut seen = HashSet::with_capacity(input.company_ids.len());
    for &cid in &input.company_ids {
        if !seen.insert(cid) {
            return Err(CommandError::Invalid(format!(
                "company_ids contains duplicate company {cid}"
            )));
        }
    }

    let to = input.to.unwrap_or_else(|| cx.now.date_naive());
    let from = input.from.unwrap_or_else(|| consolidation::default_from_for_to(to));
    if from > to {
        return Err(CommandError::Invalid(format!(
            "from date ({from}) must be on or before to date ({to})"
        )));
    }
    let basis = input.basis.unwrap_or(AccountingBasis::Accrual);

    // Check caller read access on EVERY company listed; refuse the whole request
    // if any company cannot be read (never silently drop a company).
    for &cid in &input.company_ids {
        match cx.actor {
            crate::Actor::Person { person_id } => {
                let role = super::access_control::resolve_person_role_with_store(
                    cx.store,
                    cx.organisations.as_ref(),
                    cx.hosted,
                    cid,
                    *person_id,
                    cx.now,
                )
                .await?;
                if !role.is_some_and(|r| permissions::role_allows(r, Permission::Read)) {
                    return Err(CommandError::Forbidden(
                        "caller does not have read access to every requested company".into(),
                    ));
                }
            }
            crate::Actor::Agent {
                company_id: key_company,
                scopes,
                ..
            } => {
                if *key_company != cid || !permissions::scopes_allow(scopes, Permission::Read) {
                    return Err(CommandError::Forbidden(
                        "agent keys are scoped to a single company and cannot read other companies".into(),
                    ));
                }
            }
            crate::Actor::System => {}
        }
    }

    // Load company metadata and enforce single currency before scanning ledgers.
    let mut companies = Vec::with_capacity(input.company_ids.len());
    let mut currencies = std::collections::BTreeSet::new();
    for &cid in &input.company_ids {
        let Some(company) = access::get_company(&mut cx.tx, cid).await? else {
            return match cx.actor {
                crate::Actor::System => Err(CommandError::NotFound("company")),
                _ => Err(CommandError::Forbidden(
                    "caller does not have read access to every requested company".into(),
                )),
            };
        };
        currencies.insert(company.base_currency.trim().to_ascii_uppercase());
        companies.push(company);
    }
    if currencies.len() > 1 {
        let list: Vec<String> = currencies.into_iter().collect();
        return Err(CommandError::refused(
            "mixed_currencies",
            format!(
                "all consolidated companies must share one currency; found {}",
                list.join(", ")
            ),
        ));
    }

    // Read each company inside its own RLS-scoped transaction, never bypassing RLS.
    let mut entity_inputs = Vec::with_capacity(companies.len());
    for company in &companies {
        if company.id == cx.company_id {
            entity_inputs.push(load_consolidation_entity_in_tx(&mut cx.tx, company, to, basis).await?);
        } else {
            let mut co_tx = cx.store.begin_repeatable_read_only(company.id).await?;
            let loaded = load_consolidation_entity_in_tx(&mut co_tx, company, to, basis).await;
            co_tx.rollback().await.ok();
            entity_inputs.push(loaded?);
        }
    }

    let report = consolidation::consolidate(&entity_inputs, from, to, basis).map_err(|err| match err {
        ConsolidationError::MixedCurrencies(_) => CommandError::refused("mixed_currencies", err.to_string()),
        ConsolidationError::TooFewCompanies { .. }
        | ConsolidationError::DuplicateCompany(_)
        | ConsolidationError::InvalidDateRange { .. } => CommandError::Invalid(err.to_string()),
        ConsolidationError::Ledger(e) => {
            CommandError::Internal(anyhow::anyhow!("consolidation calculation failed: {e}"))
        }
    })?;

    let mut out = serde_json::to_value(report).map_err(|e| CommandError::Internal(e.into()))?;
    if let Value::Object(map) = &mut out {
        map.insert(
            "meta".into(),
            json!({
                "generated_at": cx.now,
                "schema_version": CONSOLIDATION_SCHEMA_VERSION,
                "params": {
                    "company_ids": input.company_ids,
                    "from": from,
                    "to": to,
                    "basis": basis,
                },
            }),
        );
    }
    Ok(out)
}
