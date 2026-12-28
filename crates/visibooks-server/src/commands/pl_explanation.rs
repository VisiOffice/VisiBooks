//! Command handlers for P&L explanation (`report.profit_loss_explanation`) and
//! grounded P&L narratives (`report.profit_loss_narrative`), issue #110.

use std::collections::{HashMap, HashSet};

use chrono::NaiveDate;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::cash_basis::{self, CashBasisLedger};
use visibooks_domain::ledger::{EntryStatus, EntryType, PostedLine, Side};
use visibooks_domain::lineage::LineageResolution;
use visibooks_domain::pl_explanation::{
    self, CashBasisEventRef, ContributorRef, EXPLANATION_SCHEMA_VERSION, ExplanationContext, ExplanationSubject,
    MaterialContributor, NARRATIVE_INPUT_POLICY_ID, NARRATIVE_SELECTION_POLICY_ID, NARRATIVE_SELECTION_SCHEMA_VERSION,
    NARRATIVE_SYSTEM_PROMPT, PeriodExplanation, PlExplanationError, ProfitLossExplanation, RenderedNarrative,
};
use visibooks_domain::profit_loss::{self, ProfitLossAccount};
use visibooks_domain::settings::AccountingBasis;
use visibooks_store::accounts::{self, Account};
use visibooks_store::events::ActorKind;
use visibooks_store::pl_explanation::{self as store_pl, NewReportNarrative};
use visibooks_store::reports::{self, ReportLineFilter};
use visibooks_store::settings;

use super::ledger as ledger_cmd;
use super::report as report_cmd;
use super::{CommandError, Cx, parse};
use crate::Actor;
use crate::narrative_selector::NarrativeSelectorRequest;

const REPORT_NAME: &str = "profit_loss";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProfitLossExplanationInput {
    account_id: Uuid,
    from: Option<NaiveDate>,
    to: Option<NaiveDate>,
    basis: Option<AccountingBasis>,
    segment_type_id: Option<Uuid>,
    segment_id: Option<Uuid>,
    contact_id: Option<Uuid>,
    comparison_from: Option<NaiveDate>,
    comparison_to: Option<NaiveDate>,
    material_limit: Option<usize>,
}

fn map_pl_error(err: PlExplanationError) -> CommandError {
    match err {
        PlExplanationError::InvalidDateRange
        | PlExplanationError::IncompleteComparisonRange
        | PlExplanationError::InvalidComparisonRange
        | PlExplanationError::InvalidMaterialLimit => CommandError::Invalid(err.to_string()),
        PlExplanationError::InvalidAccountType
        | PlExplanationError::ReconciliationCurrent
        | PlExplanationError::ReconciliationComparison
        | PlExplanationError::ReconciliationVariance => CommandError::refused(err.code(), err.to_string()),
        PlExplanationError::AmountOverflow => CommandError::Internal(err.into()),
    }
}

pub(super) async fn profit_loss_explanation_command(cx: &mut Cx<'_>, input: Value) -> Result<Value, CommandError> {
    let parsed: ProfitLossExplanationInput = parse(input)?;
    let explanation = build_explanation(cx, parsed).await?;
    serde_json::to_value(explanation).map_err(|e| CommandError::Internal(e.into()))
}

pub(super) async fn profit_loss_narrative_command(cx: &mut Cx<'_>, input: Value) -> Result<Value, CommandError> {
    let parsed: ProfitLossExplanationInput = parse(input)?;
    let explanation = build_explanation(cx, parsed).await?;
    generate_narrative(cx, &explanation).await
}

async fn build_explanation(
    cx: &mut Cx<'_>,
    input: ProfitLossExplanationInput,
) -> Result<ProfitLossExplanation, CommandError> {
    let (default_from, default_to) = profit_loss::default_date_range(cx.now.date_naive());
    let from = input.from.unwrap_or(default_from);
    let to = input.to.unwrap_or(default_to);
    let comparison_range = pl_explanation::validate_date_ranges(from, to, input.comparison_from, input.comparison_to)
        .map_err(map_pl_error)?;
    let material_limit = pl_explanation::validate_material_limit(input.material_limit).map_err(map_pl_error)?;

    // Account lookup is company-scoped via RLS; foreign/unknown accounts return NotFound.
    let account = accounts::get_by_id(&mut cx.tx, input.account_id)
        .await?
        .ok_or(CommandError::NotFound("account"))?;
    pl_explanation::validate_account_type(account.account_type).map_err(map_pl_error)?;

    let basis = report_cmd::resolve_basis(cx, input.basis).await?;
    let segment = report_cmd::resolve_segment_filter(cx, input.segment_type_id, input.segment_id).await?;
    let contact_id = report_cmd::resolve_contact_filter(cx, input.contact_id).await?;
    let filter = ReportLineFilter {
        segment_type_id: segment.and_then(|s| s.segment_type_id),
        segment_id: segment.and_then(|s| s.segment_id),
        contact_id,
    };

    let earliest_from = comparison_range.map_or(from, |(cf, _)| from.min(cf));
    let latest_to = comparison_range.map_or(to, |(_, ct)| to.max(ct));

    let base_pl_accounts = report_cmd::load_profit_loss_accounts(cx).await?;
    let mut lineage_cache: HashMap<Uuid, LineageResolution> = HashMap::new();

    let (current, comparison) = match basis {
        AccountingBasis::Accrual => {
            // Load the exact same P&L line source as `report.profit_loss` for
            // independent report amount verification.
            let rows =
                reports::posted_lines_with_dimensions(&mut cx.tx, Some(earliest_from), latest_to, filter, None).await?;
            let pl_lines: Vec<PostedLine> = rows.into_iter().map(|r| r.line).collect();

            let cur = explain_accrual_period(
                cx,
                &account,
                from,
                to,
                filter,
                &pl_lines,
                &base_pl_accounts,
                material_limit,
                &mut lineage_cache,
            )
            .await?;

            let cmp = match comparison_range {
                Some((cf, ct)) => Some(
                    explain_accrual_period(
                        cx,
                        &account,
                        cf,
                        ct,
                        filter,
                        &pl_lines,
                        &base_pl_accounts,
                        material_limit,
                        &mut lineage_cache,
                    )
                    .await?,
                ),
                None => None,
            };
            (cur, cmp)
        }
        AccountingBasis::Cash => {
            let cash_ledger = report_cmd::load_cash_basis_ledger(cx, latest_to, filter, None).await?;
            let pl_accounts = cash_basis::pl_accounts_with_synthetic(&base_pl_accounts);
            let pl_lines = cash_ledger.to_posted_lines();

            let cur = explain_cash_period(
                cx,
                &account,
                from,
                to,
                &cash_ledger,
                &pl_lines,
                &pl_accounts,
                material_limit,
                &mut lineage_cache,
            )
            .await?;

            let cmp = match comparison_range {
                Some((cf, ct)) => Some(
                    explain_cash_period(
                        cx,
                        &account,
                        cf,
                        ct,
                        &cash_ledger,
                        &pl_lines,
                        &pl_accounts,
                        material_limit,
                        &mut lineage_cache,
                    )
                    .await?,
                ),
                None => None,
            };
            (cur, cmp)
        }
    };

    // Load persisted driver metadata for all contributing journal entries
    // across current and comparison periods.
    let mut entry_id_set: HashSet<Uuid> = HashSet::new();
    for c in &current.contributing_lines {
        entry_id_set.insert(c.journal_entry_id);
    }
    if let Some(ref cmp) = comparison {
        for c in &cmp.contributing_lines {
            entry_id_set.insert(c.journal_entry_id);
        }
    }
    let entry_ids: Vec<Uuid> = entry_id_set.into_iter().collect();
    let driver_meta = store_pl::load_entry_driver_metadata(&mut cx.tx, &entry_ids).await?;

    // Pure PL_DRIVER_GROUP_V1 grouping + strict reconciliation guard.
    let driver_grouping =
        pl_explanation::group_drivers(&current, comparison.as_ref(), &driver_meta).map_err(map_pl_error)?;

    let context = ExplanationContext {
        from,
        to,
        basis,
        segment_type_id: filter.segment_type_id,
        segment_id: filter.segment_id,
        contact_id: filter.contact_id,
        comparison_from: comparison_range.map(|(cf, _)| cf),
        comparison_to: comparison_range.map(|(_, ct)| ct),
    };
    let subject = ExplanationSubject {
        subject_type: "account".to_owned(),
        account_id: account.id,
        account_number: account.number,
        account_name: account.name,
        account_type: account.account_type,
        normal_balance: account.normal_balance,
    };
    let variance_minor = match comparison.as_ref() {
        Some(cmp) => Some(
            current
                .amount_minor
                .checked_sub(cmp.amount_minor)
                .ok_or_else(|| CommandError::Internal(anyhow::anyhow!("variance overflow")))?,
        ),
        None => None,
    };

    let narrative_input = pl_explanation::build_narrative_input(
        EXPLANATION_SCHEMA_VERSION,
        REPORT_NAME,
        &context,
        &subject,
        &current,
        comparison.as_ref(),
        &driver_grouping,
    )
    .map_err(|e| CommandError::refused("invalid_narrative_input", e.to_string()))?;

    Ok(ProfitLossExplanation {
        schema_version: EXPLANATION_SCHEMA_VERSION,
        report: REPORT_NAME.to_owned(),
        context,
        subject,
        current,
        comparison,
        variance_minor,
        driver_grouping,
        narrative_input,
    })
}

fn report_account_amount(
    account_id: Uuid,
    pl_lines: &[PostedLine],
    pl_accounts: &[ProfitLossAccount],
    from: NaiveDate,
    to: NaiveDate,
) -> Result<Cents, CommandError> {
    let report = profit_loss::profit_loss(pl_lines, pl_accounts, from, to)
        .map_err(|e| CommandError::Internal(anyhow::anyhow!("profit & loss calculation failed: {e}")))?;
    let balance = report
        .revenue
        .iter()
        .chain(report.expenses.iter())
        .find(|row| row.account_id == account_id)
        .map_or(Cents::ZERO, |row| row.balance);
    Ok(balance)
}

#[allow(clippy::too_many_arguments)]
async fn explain_accrual_period(
    cx: &mut Cx<'_>,
    account: &Account,
    from: NaiveDate,
    to: NaiveDate,
    filter: ReportLineFilter,
    pl_lines: &[PostedLine],
    pl_accounts: &[ProfitLossAccount],
    material_limit: usize,
    lineage_cache: &mut HashMap<Uuid, LineageResolution>,
) -> Result<PeriodExplanation, CommandError> {
    let detail_lines = reports::posted_account_detail_lines_in_range(&mut cx.tx, account.id, from, to, filter).await?;
    let mut contributors: Vec<ContributorRef> = Vec::with_capacity(detail_lines.len());
    for line in detail_lines {
        let (debit_minor, credit_minor) = match line.side {
            Side::Debit => (line.amount.0, 0),
            Side::Credit => (0, line.amount.0),
        };
        let amount = pl_explanation::pl_contribution_amount(account.account_type, line.side, line.amount)
            .map_err(map_pl_error)?;
        let memo = line
            .line_memo
            .filter(|m| !m.trim().is_empty())
            .or_else(|| line.entry_memo.filter(|m| !m.trim().is_empty()));
        contributors.push(ContributorRef {
            contribution_id: format!("journal_line:{}", line.id),
            journal_line_id: line.id,
            journal_entry_id: line.journal_entry_id,
            entry_date: line.entry_date,
            memo,
            debit_amount_minor: debit_minor,
            credit_amount_minor: credit_minor,
            amount_minor: amount.0,
            cash_basis_event: None,
        });
    }

    let report_amount = report_account_amount(account.id, pl_lines, pl_accounts, from, to)?;
    finalize_period(cx, from, to, report_amount, contributors, material_limit, lineage_cache).await
}

#[allow(clippy::too_many_arguments)]
async fn explain_cash_period(
    cx: &mut Cx<'_>,
    account: &Account,
    from: NaiveDate,
    to: NaiveDate,
    cash_ledger: &CashBasisLedger,
    pl_lines: &[PostedLine],
    pl_accounts: &[ProfitLossAccount],
    material_limit: usize,
    lineage_cache: &mut HashMap<Uuid, LineageResolution>,
) -> Result<PeriodExplanation, CommandError> {
    let mut contributors: Vec<ContributorRef> = Vec::new();
    for line in &cash_ledger.lines {
        if line.account_id != account.id
            || line.entry_date < from
            || line.entry_date > to
            || line.status == EntryStatus::Draft
            || line.entry_type == EntryType::Closing
        {
            continue;
        }
        let (debit_minor, credit_minor) = match line.side {
            Side::Debit => (line.amount.0, 0),
            Side::Credit => (0, line.amount.0),
        };
        let amount = pl_explanation::pl_contribution_amount(account.account_type, line.side, line.amount)
            .map_err(map_pl_error)?;
        let memo = line
            .line_memo
            .as_deref()
            .filter(|m| !m.trim().is_empty())
            .or_else(|| line.entry_memo.as_deref().filter(|m| !m.trim().is_empty()))
            .map(ToOwned::to_owned);

        let (contribution_id, source_line_id, source_entry_id, cash_basis_event) = match line.lineage.as_ref() {
            Some(lin) => {
                let rev_suffix = if lin.is_reversal { ":reversal" } else { "" };
                let cid = format!(
                    "cash:{}:{}:{}{rev_suffix}",
                    lin.application_type.as_str(),
                    lin.application_id,
                    lin.source_journal_line_id
                );
                let ev = CashBasisEventRef {
                    event_type: lin.application_type,
                    id: lin.application_id,
                    source_journal_line_id: lin.source_journal_line_id,
                    source_journal_entry_id: lin.source_journal_entry_id,
                    payment_id: lin.payment_id,
                    credit_note_id: lin.credit_note_id,
                    vendor_payment_id: lin.vendor_payment_id,
                    debit_note_id: lin.debit_note_id,
                    applied_amount_minor: lin.applied_amount.0,
                    source_total_minor: lin.source_total.0,
                    is_reversal: lin.is_reversal,
                };
                (cid, lin.source_journal_line_id, lin.source_journal_entry_id, Some(ev))
            }
            None => (
                format!("cash:journal_line:{}", line.id),
                line.id,
                line.journal_entry_id,
                None,
            ),
        };

        contributors.push(ContributorRef {
            contribution_id,
            journal_line_id: source_line_id,
            journal_entry_id: source_entry_id,
            entry_date: line.entry_date,
            memo,
            debit_amount_minor: debit_minor,
            credit_amount_minor: credit_minor,
            amount_minor: amount.0,
            cash_basis_event,
        });
    }

    let report_amount = report_account_amount(account.id, pl_lines, pl_accounts, from, to)?;
    finalize_period(cx, from, to, report_amount, contributors, material_limit, lineage_cache).await
}

async fn finalize_period(
    cx: &mut Cx<'_>,
    from: NaiveDate,
    to: NaiveDate,
    report_amount: Cents,
    mut contributors: Vec<ContributorRef>,
    material_limit: usize,
    lineage_cache: &mut HashMap<Uuid, LineageResolution>,
) -> Result<PeriodExplanation, CommandError> {
    pl_explanation::sort_contributors(&mut contributors);

    let material_len = contributors.len().min(material_limit);
    let mut resolved_material: Vec<MaterialContributor> = Vec::with_capacity(material_len);
    for c in &contributors[..material_len] {
        let lineage = if let Some(cached) = lineage_cache.get(&c.journal_line_id) {
            cached.clone()
        } else {
            let resolved = ledger_cmd::resolve_journal_line_lineage(cx, c.journal_line_id).await?;
            lineage_cache.insert(c.journal_line_id, resolved.clone());
            resolved
        };
        let lifecycle_status = pl_explanation::contributor_lifecycle_status(&lineage);
        resolved_material.push(MaterialContributor {
            contributor: c.clone(),
            lifecycle_status,
            lineage,
        });
    }

    pl_explanation::assemble_period_explanation(
        from,
        to,
        report_amount,
        contributors,
        resolved_material,
        material_limit,
    )
    .map_err(map_pl_error)
}

async fn generate_narrative(cx: &mut Cx<'_>, explanation: &ProfitLossExplanation) -> Result<Value, CommandError> {
    let input = &explanation.narrative_input;
    let input_hash = pl_explanation::narrative_input_hash(input)
        .map_err(|e| CommandError::Internal(anyhow::anyhow!("narrative input hash failed: {e}")))?;

    let fallback_rendered = || -> Result<RenderedNarrative, CommandError> {
        let sel = pl_explanation::fallback_narrative_selection(input);
        pl_explanation::render_narrative(input, &sel)
            .map_err(|e| CommandError::Internal(anyhow::anyhow!("fallback narrative rendering failed: {e}")))
    };

    // 1. Check company AI settings before cache lookup so turning off AI
    //    immediately returns deterministic output even if a cache entry exists.
    let company_settings = settings::get_or_default(&mut cx.tx, cx.company_id).await?;
    if !company_settings.ai_enabled || !company_settings.ai_narratives_enabled {
        let rendered = fallback_rendered()?;
        return Ok(deterministic_response(&rendered, &input_hash, "ai_disabled"));
    }

    // No provider configured: nothing is called, so nothing is logged in
    // `report_narratives` (it records provider attempts only).
    if !cx.narrative_selector.is_configured() {
        let rendered = fallback_rendered()?;
        return Ok(deterministic_response(&rendered, &input_hash, "provider_unconfigured"));
    }

    // 2. Cache lookup by (report, input_hash) within company scope.
    if let Some(cached) = store_pl::find_cached_narrative(&mut cx.tx, REPORT_NAME, &input_hash).await? {
        return Ok(generated_response_from_row(&cached, true));
    }

    // 3. Preview mode must not perform external HTTP/model provider calls.
    if cx.preview {
        let rendered = fallback_rendered()?;
        return Ok(deterministic_response(&rendered, &input_hash, "preview"));
    }

    let (actor_kind, actor_id) = match *cx.actor {
        Actor::Person { person_id } => (ActorKind::Person, Some(person_id)),
        Actor::Agent { key_id, .. } => (ActorKind::Agent, Some(key_id)),
        Actor::System => (ActorKind::System, None),
    };

    // 4. Invoke model selector with ONLY the allowlisted PL_NARRATIVE_INPUT_V1
    //    projection and PL_NARRATIVE_SELECTION_V1 JSON Schema.
    let request = NarrativeSelectorRequest {
        system_prompt: NARRATIVE_SYSTEM_PROMPT.to_owned(),
        input: input.clone(),
        schema: pl_explanation::narrative_selection_schema(),
    };
    let provider_result = cx.narrative_selector.select(request).await;

    let raw_content = match provider_result.content {
        Ok(v) => v,
        Err(provider_err) => {
            let fallback = fallback_rendered()?;
            let fallback_json = serde_json::to_value(&fallback).map_err(|e| CommandError::Internal(e.into()))?;
            store_pl::insert_narrative(
                &mut cx.tx,
                NewReportNarrative {
                    company_id: cx.company_id,
                    actor_kind,
                    actor_id,
                    report: REPORT_NAME,
                    input_hash: &input_hash,
                    input_policy_id: NARRATIVE_INPUT_POLICY_ID,
                    selection_policy_id: NARRATIVE_SELECTION_POLICY_ID,
                    selection_schema_version: NARRATIVE_SELECTION_SCHEMA_VERSION as i32,
                    status: "failed",
                    provider: provider_result.provider.as_deref(),
                    model: provider_result.model.as_deref(),
                    input_tokens: provider_result.input_tokens,
                    output_tokens: provider_result.output_tokens,
                    latency_ms: provider_result.latency_ms,
                    validation_outcome: "provider_failed",
                    fallback_reason: Some(provider_err.as_str()),
                    narrative: &fallback_json,
                    at: cx.now,
                },
            )
            .await?;
            return Ok(deterministic_response(&fallback, &input_hash, "provider_failed"));
        }
    };

    // 5. Strictly validate the model selection and render prose on the server.
    match pl_explanation::validate_narrative_selection(input, &raw_content)
        .and_then(|sel| pl_explanation::render_narrative(input, &sel))
    {
        Ok(rendered) => {
            let rendered_json = serde_json::to_value(&rendered).map_err(|e| CommandError::Internal(e.into()))?;
            let record = store_pl::insert_narrative(
                &mut cx.tx,
                NewReportNarrative {
                    company_id: cx.company_id,
                    actor_kind,
                    actor_id,
                    report: REPORT_NAME,
                    input_hash: &input_hash,
                    input_policy_id: NARRATIVE_INPUT_POLICY_ID,
                    selection_policy_id: NARRATIVE_SELECTION_POLICY_ID,
                    selection_schema_version: NARRATIVE_SELECTION_SCHEMA_VERSION as i32,
                    status: "generated",
                    provider: provider_result.provider.as_deref(),
                    model: provider_result.model.as_deref(),
                    input_tokens: provider_result.input_tokens,
                    output_tokens: provider_result.output_tokens,
                    latency_ms: provider_result.latency_ms,
                    validation_outcome: "accepted",
                    fallback_reason: None,
                    narrative: &rendered_json,
                    at: cx.now,
                },
            )
            .await?;
            Ok(generated_response_from_row(&record, false))
        }
        Err(validation_err) => {
            let fallback = fallback_rendered()?;
            let fallback_json = serde_json::to_value(&fallback).map_err(|e| CommandError::Internal(e.into()))?;
            let err_msg = validation_err.to_string();
            store_pl::insert_narrative(
                &mut cx.tx,
                NewReportNarrative {
                    company_id: cx.company_id,
                    actor_kind,
                    actor_id,
                    report: REPORT_NAME,
                    input_hash: &input_hash,
                    input_policy_id: NARRATIVE_INPUT_POLICY_ID,
                    selection_policy_id: NARRATIVE_SELECTION_POLICY_ID,
                    selection_schema_version: NARRATIVE_SELECTION_SCHEMA_VERSION as i32,
                    status: "rejected",
                    provider: provider_result.provider.as_deref(),
                    model: provider_result.model.as_deref(),
                    input_tokens: provider_result.input_tokens,
                    output_tokens: provider_result.output_tokens,
                    latency_ms: provider_result.latency_ms,
                    validation_outcome: "rejected",
                    fallback_reason: Some(err_msg.as_str()),
                    narrative: &fallback_json,
                    at: cx.now,
                },
            )
            .await?;
            Ok(deterministic_response(&fallback, &input_hash, "invalid_model_output"))
        }
    }
}

fn deterministic_response(rendered: &RenderedNarrative, input_hash: &str, reason: &str) -> Value {
    json!({
        "schema_version": rendered.schema_version,
        "summary": rendered.summary,
        "claims": rendered.claims,
        "source": "deterministic",
        "cached": false,
        "policy_id": NARRATIVE_INPUT_POLICY_ID,
        "selection_policy_id": NARRATIVE_SELECTION_POLICY_ID,
        "input_hash": input_hash,
        "fallback_reason": reason,
    })
}

fn generated_response_from_row(record: &store_pl::ReportNarrativeRow, cached: bool) -> Value {
    let mut obj = match &record.narrative {
        Value::Object(map) => map.clone(),
        _ => Map::new(),
    };
    obj.insert("source".into(), json!("generated"));
    obj.insert("cached".into(), json!(cached));
    obj.insert("policy_id".into(), json!(record.input_policy_id));
    obj.insert("selection_policy_id".into(), json!(record.selection_policy_id));
    obj.insert("input_hash".into(), json!(record.input_hash));
    obj.insert("provider".into(), json!(record.provider));
    obj.insert("model".into(), json!(record.model));
    Value::Object(obj)
}
