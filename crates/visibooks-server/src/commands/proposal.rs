use std::collections::HashSet;

use chrono::NaiveDate;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::account::AccountType;
use visibooks_domain::business_context::{self as domain_bc, AnswerSource, BusinessContextStatus, MemoryScope};
use visibooks_domain::categorization;
use visibooks_domain::closing_entry::{self, ClosingError, ClosingSplit, FULL_PERCENT_THOUSANDTHS, SplitPercent};
use visibooks_domain::ledger::{self, EntrySource, EntryType, TrialBalance, TrialBalanceAccount};
use visibooks_domain::mutation_policy;
use visibooks_domain::playbook as domain_playbook;
use visibooks_domain::proposal::{self, ProposalError, ProposalKind, ProposalStatus};
use visibooks_domain::rule::{
    self as domain_rule, AmountMatch, ApprovedRowForRule, PROPOSAL_PREVIEW_SAMPLE_LIMIT, RuleAction, RuleDefinition,
    SOURCE_AGENT_APPROVAL, SOURCE_APPROVAL_ALWAYS,
};
use visibooks_domain::segment::LineSegmentAssignment;
use visibooks_store::business_contexts::{self, NewAnsweredContext};
use visibooks_store::events::ActorKind;
use visibooks_store::mutation_decisions::{self, NewMutationDecision};
use visibooks_store::proposals::{self, AgentProposalRow, NewProposal};
use visibooks_store::{access, accounts, bank_transactions, connections, contacts, journal, periods, reports, rules};

use super::bank_transaction as bank_txn_cmd;
use super::invoice as invoice_cmd;
use super::journal as journal_cmd;
use super::rule as rule_cmd;
use super::transfer as transfer_cmd;
use super::{CommandError, Cx, parse};
use crate::Actor;

pub async fn run(cx: &mut Cx<'_>, name: &str, input: Value) -> Result<Value, CommandError> {
    match name {
        "proposal.create" => create(cx, parse(input)?).await,
        "proposal.list" => list(cx, parse(input)?).await,
        "proposal.get" => get(cx, parse(input)?).await,
        "proposal.approve" => approve(cx, parse(input)?).await,
        "proposal.reject" => reject(cx, parse(input)?).await,
        _ => Err(CommandError::Unknown(name.to_owned())),
    }
}

fn proposal_err(e: ProposalError) -> CommandError {
    CommandError::refused(e.code(), e.to_string())
}

fn closing_err(e: ClosingError) -> CommandError {
    CommandError::refused(e.code(), e.to_string())
}

fn require_person_id(actor: &Actor, command: &'static str) -> Result<Uuid, CommandError> {
    match actor {
        Actor::Person { person_id } => Ok(*person_id),
        Actor::Agent { .. } | Actor::System => Err(CommandError::PersonOnly(command)),
    }
}

fn serialize_proposal(p: &AgentProposalRow) -> Value {
    json!({
        "id": p.id,
        "company_id": p.company_id,
        "kind": p.kind,
        "title": p.title,
        "rationale": p.rationale,
        "payload": p.payload,
        "preview": p.preview,
        "status": p.status,
        "result": p.result,
        "proposed_by": p.proposed_by,
        "proposed_by_name": p.proposed_by_name,
        "reviewed_by": p.reviewed_by,
        "reviewed_by_name": p.reviewed_by_name,
        "reviewed_at": p.reviewed_at,
        "executed_at": p.executed_at,
        "created_at": p.created_at,
        "updated_at": p.updated_at,
    })
}

/// Output produced by a kind-specific preparation/preview handler on
/// `proposal.create`.
struct PreparedProposal {
    /// Stored `agent_proposals.kind` (`journal_entry` for both manual journal
    /// entries and generated closing entries; `reversal` for reversals).
    stored_kind: ProposalKind,
    /// Concrete payload stored on `agent_proposals.payload` and hashed with SHA-256.
    stored_payload: Value,
    /// Server-rendered preview stored on `agent_proposals.preview`.
    preview: Value,
    /// Extra top-level fields returned in the `proposal.create` response
    /// (e.g. `net_income` and `line_count` for `closing_entry`).
    extra_response_fields: Map<String, Value>,
    /// Extra fields merged into the `proposal.created` event payload.
    extra_event_fields: Map<String, Value>,
}

/// Output produced by a kind-specific executor on success.
struct ExecutionOutput {
    /// Kind-specific fields merged into `agent_proposals.result` and the
    /// `proposal.approved` event payload (e.g. `journal_entry_id`,
    /// `reversed_entry_id`, `reversal_entry_id`).
    result_fields: Map<String, Value>,
}

/// Output produced by a kind-specific preparation/preview handler on
/// `proposal.create`.
enum PreparedOutcome {
    Ready(PreparedProposal),
    /// Dry-run-only result returned with HTTP 200 without queuing a proposal
    /// (for example, a categorization dry run where one or more items failed
    /// validation).
    PreviewOnly {
        response: Value,
        event_payload: Value,
    },
}

/// Validates input and computes the stored payload + preview for one proposal
/// kind. Any database validation writes happen inside a rolled-back preview
/// savepoint so nothing is persisted until the proposal row itself is inserted.
async fn prepare_for_kind(
    cx: &mut Cx<'_>,
    kind: ProposalKind,
    payload: Value,
) -> Result<PreparedOutcome, CommandError> {
    match kind {
        ProposalKind::JournalEntry => prepare_journal_entry(cx, payload).await.map(PreparedOutcome::Ready),
        ProposalKind::Reversal => prepare_reversal(cx, payload).await.map(PreparedOutcome::Ready),
        ProposalKind::ClosingEntry => prepare_closing_entry(cx, payload).await.map(PreparedOutcome::Ready),
        ProposalKind::Categorization => prepare_categorization(cx, payload).await,
        ProposalKind::Automation => prepare_automation(cx, payload).await.map(PreparedOutcome::Ready),
        ProposalKind::TransferLink => prepare_transfer_link(cx, payload).await.map(PreparedOutcome::Ready),
        ProposalKind::InvoicePost => prepare_invoice_post(cx, payload).await.map(PreparedOutcome::Ready),
        ProposalKind::PlaybookRuling => Box::pin(prepare_playbook_ruling(cx, payload))
            .await
            .map(PreparedOutcome::Ready),
    }
}

/// Executes the stored payload for one proposal kind under the caller's lock
/// and savepoint as the approving person.
async fn execute_for_kind(
    cx: &mut Cx<'_>,
    proposal_id: Uuid,
    proposed_by: Option<Uuid>,
    kind: ProposalKind,
    payload: Value,
    preview: Value,
) -> Result<ExecutionOutput, CommandError> {
    match kind {
        ProposalKind::JournalEntry | ProposalKind::ClosingEntry => execute_journal_entry(cx, payload).await,
        ProposalKind::Reversal => execute_reversal(cx, payload).await,
        ProposalKind::Categorization => execute_categorization(cx, proposal_id, payload).await,
        ProposalKind::Automation => execute_automation(cx, proposal_id, payload, &preview).await,
        ProposalKind::TransferLink => execute_transfer_link(cx, proposal_id, payload).await,
        ProposalKind::InvoicePost => execute_invoice_post(cx, payload).await,
        ProposalKind::PlaybookRuling => Box::pin(execute_playbook_ruling(cx, proposal_id, proposed_by, payload)).await,
    }
}

// ── journal_entry ─────────────────────────────────────────────────────────────

async fn prepare_journal_entry(cx: &mut Cx<'_>, payload: Value) -> Result<PreparedProposal, CommandError> {
    let preview_payload = payload.clone();
    let preview = cx
        .in_preview_savepoint("proposal_preview", move |cx| {
            Box::pin(cx.run_subcommand("journal.create", preview_payload))
        })
        .await?;

    Ok(PreparedProposal {
        stored_kind: ProposalKind::JournalEntry,
        stored_payload: payload,
        preview,
        extra_response_fields: Map::new(),
        extra_event_fields: Map::new(),
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredClosingEntryPayload {
    close_date: Option<NaiveDate>,
    entry_date: NaiveDate,
    period_id: Option<Uuid>,
    memo: Option<String>,
    entry_type: String,
    contact_id: Option<Uuid>,
    net_income: Option<Cents>,
    pl_nets_sha256: Option<String>,
    lines: Vec<journal_cmd::LineInput>,
}

/// Computes the trial balance as of `as_of` via the single shared report
/// pipeline (`accounts::list` + `reports::posted_totals_as_of` +
/// `ledger::trial_balance`).
async fn compute_trial_balance_as_of(cx: &mut Cx<'_>, as_of: NaiveDate) -> Result<TrialBalance, CommandError> {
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
    let posted_lines = reports::posted_totals_as_of(&mut cx.tx, as_of, None).await?;
    ledger::trial_balance(&posted_lines, &tb_accounts, as_of)
        .map_err(|e| CommandError::Internal(anyhow::anyhow!("trial balance calculation failed: {e}")))
}

/// Refuses with `closing_entry_exists` when a live (draft or posted) closing
/// entry already exists for the same fiscal year as `close_date`, regardless
/// of whether it is dated on `close_date`, the day after, or any other date
/// within that fiscal year's closing window.
///
/// When `lock` is `true` (approval path), acquires a transaction-scoped
/// advisory lock on `(company_id, fy_start)` first so concurrent approvals of
/// competing closing entries for the same fiscal year serialize cleanly.
async fn refuse_if_closing_exists_for_fiscal_year(
    cx: &mut Cx<'_>,
    close_date: NaiveDate,
    entry_date: NaiveDate,
    lock: bool,
) -> Result<(), CommandError> {
    let fiscal_year_start_month = access::get_company(&mut cx.tx, cx.company_id)
        .await?
        .map(|c| c.fiscal_year_start_month as u32)
        .unwrap_or(1);
    let (fy_start, next_fy_start) = closing_entry::fiscal_year_closing_window(close_date, fiscal_year_start_month);
    if lock {
        journal::acquire_closing_lock(&mut cx.tx, cx.company_id, fy_start).await?;
    }
    let through = next_fy_start.max(entry_date);
    if let Some((id, date)) = journal::find_live_closing_entry_between(&mut cx.tx, fy_start, through).await? {
        return Err(CommandError::refused(
            "closing_entry_exists",
            format!("closing entry {id} dated {date} already closes this year; reverse it first"),
        ));
    }
    Ok(())
}

/// Resolves an already-existing period covering `entry_date` without creating
/// one. Returns `period_not_found` when no period covers `entry_date`.
async fn find_existing_period_id(cx: &mut Cx<'_>, entry_date: NaiveDate) -> Result<Uuid, CommandError> {
    let covering = periods::find_covering_date(&mut cx.tx, entry_date)
        .await?
        .ok_or_else(|| CommandError::refused("period_not_found", format!("no open period covers {entry_date}")))?;
    Ok(covering.id)
}

async fn execute_journal_entry(cx: &mut Cx<'_>, payload: Value) -> Result<ExecutionOutput, CommandError> {
    let is_closing = payload.get("entry_type").and_then(Value::as_str) == Some("closing");

    let created = if is_closing {
        let parsed: StoredClosingEntryPayload = parse(payload)?;
        if parsed.entry_type != "closing" {
            return Err(CommandError::Invalid("expected closing entry_type".into()));
        }
        // One rule: refuse when any live (draft or posted) closing entry already
        // exists for the same fiscal year, whatever its exact date.
        let fiscal_year_ref_date = parsed
            .close_date
            .unwrap_or_else(|| parsed.entry_date.pred_opt().unwrap_or(parsed.entry_date));
        refuse_if_closing_exists_for_fiscal_year(cx, fiscal_year_ref_date, parsed.entry_date, true).await?;

        // Recompute per-account P&L nets through `close_date` and refuse if
        // anything posted on or before `close_date` changed them since the
        // proposal was created.
        if let (Some(close_date), Some(expected_sha)) = (parsed.close_date, parsed.pl_nets_sha256.as_deref()) {
            let tb = compute_trial_balance_as_of(cx, close_date).await?;
            let current = closing_entry::compute_closing_snapshot(&tb).map_err(closing_err)?;
            let stale =
                current.pl_nets_sha256 != expected_sha || parsed.net_income.is_some_and(|ni| ni != current.net_income);
            if stale {
                return Err(CommandError::refused(
                    "closing_entry_stale",
                    format!(
                        "P&L balances through {close_date} changed since this closing entry was proposed; re-propose the closing entry"
                    ),
                ));
            }
        }
        // `proposal.approve` is `person_only: true` and requires `Permission::Post`;
        // creating the draft via `create_entry_in_tx(..., auto_create_period = false)`
        // keeps `journal.create` closed to `entry_type: closing` while never
        // auto-creating a period on approval.
        journal_cmd::create_entry_in_tx(
            cx,
            journal_cmd::CreateEntryParams {
                entry_date: parsed.entry_date,
                period_id: parsed.period_id,
                memo: parsed.memo,
                entry_type: EntryType::Closing,
                contact_id: parsed.contact_id,
                lines: parsed.lines,
            },
            false,
        )
        .await?
    } else {
        let mut exec_payload = payload;
        let obj = exec_payload
            .as_object_mut()
            .ok_or_else(|| CommandError::Invalid("payload must be a JSON object".into()))?;
        let has_period_id = obj.get("period_id").is_some_and(|v| !v.is_null());
        if !has_period_id {
            let date_val = obj
                .get("entry_date")
                .cloned()
                .ok_or_else(|| CommandError::Invalid("missing field `entry_date`".into()))?;
            let entry_date: NaiveDate = parse(date_val)?;
            let period_id = find_existing_period_id(cx, entry_date).await?;
            obj.insert("period_id".into(), json!(period_id));
        }
        cx.run_subcommand("journal.create", exec_payload).await?
    };

    let entry_id_str = created
        .pointer("/journal_entry/id")
        .and_then(Value::as_str)
        .ok_or_else(|| CommandError::Internal(anyhow::anyhow!("journal entry creation returned no id")))?;
    let entry_id: Uuid = entry_id_str
        .parse()
        .map_err(|e| CommandError::Internal(anyhow::anyhow!("invalid journal entry id: {e}")))?;

    let _posted = cx.run_subcommand("journal.post", json!({ "id": entry_id })).await?;

    let mut result_fields = Map::new();
    result_fields.insert("journal_entry_id".into(), json!(entry_id));
    Ok(ExecutionOutput { result_fields })
}

// ── reversal ──────────────────────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReversalPayload {
    journal_entry_id: Uuid,
}

async fn prepare_reversal(cx: &mut Cx<'_>, payload: Value) -> Result<PreparedProposal, CommandError> {
    let input: ReversalPayload = parse(payload)?;
    let entry_id = input.journal_entry_id;

    let preview = cx
        .in_preview_savepoint("proposal_preview", move |cx| {
            Box::pin(journal_cmd::reverse_in_tx(cx, entry_id))
        })
        .await?;

    Ok(PreparedProposal {
        stored_kind: ProposalKind::Reversal,
        stored_payload: json!({ "journal_entry_id": entry_id }),
        preview,
        extra_response_fields: Map::new(),
        extra_event_fields: Map::new(),
    })
}

async fn execute_reversal(cx: &mut Cx<'_>, payload: Value) -> Result<ExecutionOutput, CommandError> {
    let input: ReversalPayload = parse(payload)?;
    let reversed = cx
        .run_subcommand("journal.reverse", json!({ "id": input.journal_entry_id }))
        .await?;

    let reversed_id_str = reversed
        .pointer("/journal_entry/id")
        .and_then(Value::as_str)
        .ok_or_else(|| CommandError::Internal(anyhow::anyhow!("journal.reverse returned no original entry id")))?;
    let reversed_entry_id: Uuid = reversed_id_str
        .parse()
        .map_err(|e| CommandError::Internal(anyhow::anyhow!("invalid reversed entry id: {e}")))?;

    let reversal_id_str = reversed
        .pointer("/reversal/id")
        .and_then(Value::as_str)
        .ok_or_else(|| CommandError::Internal(anyhow::anyhow!("journal.reverse returned no reversal id")))?;
    let reversal_entry_id: Uuid = reversal_id_str
        .parse()
        .map_err(|e| CommandError::Internal(anyhow::anyhow!("invalid reversal entry id: {e}")))?;

    let mut result_fields = Map::new();
    result_fields.insert("reversed_entry_id".into(), json!(reversed_entry_id));
    result_fields.insert("reversal_entry_id".into(), json!(reversal_entry_id));
    Ok(ExecutionOutput { result_fields })
}

// ── closing_entry ─────────────────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ClosingSplitInput {
    account_id: Option<Uuid>,
    account_number: Option<String>,
    percent: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ClosingEntryPayloadInput {
    close_date: NaiveDate,
    entry_date: Option<NaiveDate>,
    memo: Option<String>,
    splits: Vec<ClosingSplitInput>,
}

async fn prepare_closing_entry(cx: &mut Cx<'_>, payload: Value) -> Result<PreparedProposal, CommandError> {
    let input: ClosingEntryPayloadInput = parse(payload)?;
    let entry_date = match input.entry_date {
        Some(d) => d,
        None => input
            .close_date
            .succ_opt()
            .ok_or_else(|| CommandError::Invalid("close_date is out of range".into()))?,
    };

    // Refuse when a live (draft or posted) closing entry already exists for
    // this fiscal year, regardless of whether entry_date is on or after close_date.
    refuse_if_closing_exists_for_fiscal_year(cx, input.close_date, entry_date, false).await?;

    // Parse all split percents first (exact decimal thousandths, never floats).

    let mut parsed_splits = Vec::with_capacity(input.splits.len());
    let mut total_thousandths: u64 = 0;
    for split in &input.splits {
        let pct = split
            .percent
            .parse::<SplitPercent>()
            .map_err(|e| CommandError::Invalid(e.to_string()))?;
        total_thousandths += u64::from(pct.thousandths());
        parsed_splits.push((split, pct));
    }

    if total_thousandths != u64::from(FULL_PERCENT_THOUSANDTHS) {
        return Err(closing_err(ClosingError::SplitsMustTotal100 { total_thousandths }));
    }

    // Resolve each split account (by account_id or account_number) and enforce equity.
    let mut resolved_splits = Vec::with_capacity(parsed_splits.len());
    for (split, pct) in parsed_splits {
        let acct = match (split.account_id, split.account_number.as_deref()) {
            (Some(_), Some(_)) | (None, None) => {
                return Err(CommandError::Invalid(
                    "each split must provide exactly one of account_id or account_number".into(),
                ));
            }
            (Some(id), None) => accounts::get_by_id(&mut cx.tx, id)
                .await?
                .ok_or_else(|| CommandError::refused("account_not_found", format!("split account {id} not found")))?,
            (None, Some(raw_num)) => {
                let num = raw_num.trim();
                if num.is_empty() {
                    return Err(CommandError::Invalid("split account_number cannot be blank".into()));
                }
                accounts::get_by_number(&mut cx.tx, num).await?.ok_or_else(|| {
                    CommandError::refused("account_not_found", format!("split account {num} not found"))
                })?
            }
        };

        if pct.is_zero() {
            return Err(closing_err(ClosingError::ZeroSplitPercent {
                account_number: acct.number,
            }));
        }
        if acct.account_type != AccountType::Equity {
            return Err(closing_err(ClosingError::SplitNotEquity {
                account_number: acct.number,
                account_name: acct.name,
            }));
        }

        resolved_splits.push(ClosingSplit {
            account_id: acct.id,
            account_number: acct.number,
            account_name: acct.name,
            account_type: acct.account_type,
            percent: pct,
        });
    }

    // Compute per-account P&L nets through `close_date` via the shared trial-balance
    // pipeline (never a separate report query).
    let tb = compute_trial_balance_as_of(cx, input.close_date).await?;

    let plan = closing_entry::build_closing_entry(&tb, entry_date, &resolved_splits, input.memo.as_deref())
        .map_err(closing_err)?;

    let line_count = plan.lines.len();
    let net_income = plan.net_income;

    let stored_lines: Vec<Value> = plan
        .lines
        .iter()
        .enumerate()
        .map(|(idx, l)| {
            json!({
                "account_id": l.account_id,
                "side": l.side,
                "amount": l.amount,
                "position": (idx as i32) + 1,
            })
        })
        .collect();
    let stored_payload = json!({
        "close_date": plan.close_date,
        "entry_date": plan.entry_date,
        "memo": plan.memo,
        "entry_type": "closing",
        "net_income": plan.net_income,
        "pl_nets_sha256": plan.pl_nets_sha256,
        "lines": stored_lines,
    });

    let preview_lines: Vec<journal_cmd::LineInput> = plan
        .lines
        .iter()
        .enumerate()
        .map(|(idx, l)| journal_cmd::LineInput {
            account_id: l.account_id,
            side: l.side,
            amount: l.amount,
            memo: l.memo.clone(),
            contact_id: None,
            position: Some((idx as i32) + 1),
            segments: Vec::new(),
        })
        .collect();
    let preview_memo = Some(plan.memo.clone());
    let preview_entry_date = plan.entry_date;

    let mut preview = cx
        .in_preview_savepoint("proposal_preview", move |cx| {
            Box::pin(journal_cmd::create_entry_in_tx(
                cx,
                journal_cmd::CreateEntryParams {
                    entry_date: preview_entry_date,
                    period_id: None,
                    memo: preview_memo,
                    entry_type: EntryType::Closing,
                    contact_id: None,
                    lines: preview_lines,
                },
                true,
            ))
        })
        .await?;

    if let Some(obj) = preview.as_object_mut() {
        obj.insert("net_income".into(), json!(net_income));
        obj.insert("line_count".into(), json!(line_count));
        obj.insert("close_date".into(), json!(plan.close_date));
    }

    let mut extra_response_fields = Map::new();
    extra_response_fields.insert("net_income".into(), json!(net_income));
    extra_response_fields.insert("line_count".into(), json!(line_count));

    let mut extra_event_fields = Map::new();
    extra_event_fields.insert("source_kind".into(), json!("closing_entry"));
    extra_event_fields.insert("close_date".into(), json!(plan.close_date));
    extra_event_fields.insert("net_income".into(), json!(net_income));
    extra_event_fields.insert("line_count".into(), json!(line_count));

    Ok(PreparedProposal {
        stored_kind: ProposalKind::JournalEntry,
        stored_payload,
        preview,
        extra_response_fields,
        extra_event_fields,
    })
}

// ── command handlers ──────────────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateInput {
    kind: ProposalKind,
    title: Option<String>,
    rationale: String,
    payload: Value,
}

async fn create(cx: &mut Cx<'_>, input: CreateInput) -> Result<Value, CommandError> {
    let rationale = proposal::validate_rationale(&input.rationale).map_err(proposal_err)?;
    let title = proposal::normalize_title(input.title.as_deref());
    if !input.payload.is_object() {
        return Err(CommandError::Invalid("payload must be a JSON object".into()));
    }

    let prepared = match prepare_for_kind(cx, input.kind, input.payload).await? {
        PreparedOutcome::Ready(prepared) => prepared,
        PreparedOutcome::PreviewOnly {
            response,
            event_payload,
        } => {
            debug_assert!(cx.preview, "PreviewOnly must only be returned in preview mode");
            cx.emit("proposal.previewed", None, event_payload).await?;
            return Ok(response);
        }
    };
    let payload_sha256 = proposal::payload_sha256(&prepared.stored_payload);
    let proposed_by = match cx.actor {
        Actor::Agent { key_id, .. } => Some(*key_id),
        Actor::Person { .. } | Actor::System => None,
    };

    let created = proposals::create(
        &mut cx.tx,
        NewProposal {
            company_id: cx.company_id,
            kind: prepared.stored_kind.as_str(),
            title: title.as_deref(),
            rationale: &rationale,
            payload: &prepared.stored_payload,
            preview: &prepared.preview,
            proposed_by,
            at: cx.now,
        },
    )
    .await?;

    let mut event_map = Map::new();
    event_map.insert("proposal_id".into(), json!(created.id));
    event_map.insert("kind".into(), json!(created.kind));
    event_map.insert("title".into(), json!(created.title));
    event_map.insert("status".into(), json!(created.status));
    event_map.insert("proposed_by".into(), json!(created.proposed_by));
    event_map.insert("payload_sha256".into(), json!(payload_sha256));
    for (k, v) in prepared.extra_event_fields {
        event_map.insert(k, v);
    }

    cx.emit("proposal.created", Some(created.id), Value::Object(event_map))
        .await?;

    let mut resp = Map::new();
    resp.insert("proposal".into(), serialize_proposal(&created));
    for (k, v) in prepared.extra_response_fields {
        resp.insert(k, v);
    }
    resp.insert(
        "message".into(),
        json!("Proposal queued for human review — it will post only when approved."),
    );
    Ok(Value::Object(resp))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListInput {
    status: Option<ProposalStatus>,
    limit: Option<i64>,
}

async fn list(cx: &mut Cx<'_>, input: ListInput) -> Result<Value, CommandError> {
    let cap = match cx.actor {
        Actor::Agent { .. } => proposal::AGENT_LIST_LIMIT,
        Actor::Person { .. } | Actor::System => proposal::MAX_LIST_LIMIT,
    };
    let limit = match input.limit {
        Some(n) if n < 1 => return Err(CommandError::Invalid("limit must be >= 1".into())),
        Some(n) => n.min(cap),
        None => cap,
    };
    let rows = proposals::list(&mut cx.tx, input.status, limit).await?;
    let serialized: Vec<Value> = rows.iter().map(serialize_proposal).collect();
    Ok(json!({ "proposals": serialized }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GetInput {
    id: Uuid,
}

async fn get(cx: &mut Cx<'_>, input: GetInput) -> Result<Value, CommandError> {
    let row = proposals::get(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("proposal"))?;
    Ok(json!({ "proposal": serialize_proposal(&row) }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ApproveInput {
    id: Uuid,
    #[serde(default)]
    always_do_this: bool,
    #[serde(default)]
    rule: Option<rule_cmd::AlwaysRuleOverride>,
}

async fn approve(cx: &mut Cx<'_>, input: ApproveInput) -> Result<Value, CommandError> {
    let reviewer_id = require_person_id(cx.actor, "proposal.approve")?;

    let row = proposals::get_for_update(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("proposal"))?;
    proposal::ensure_pending(row.status).map_err(proposal_err)?;

    let kind = ProposalKind::parse(&row.kind)
        .ok_or_else(|| proposal_err(ProposalError::UnsupportedKind { kind: row.kind.clone() }))?;

    let wants_rule = input.always_do_this || input.rule.is_some();
    let prepared_always_rule = if wants_rule {
        if kind != ProposalKind::Categorization {
            return Err(CommandError::refused(
                "always_do_this_unsupported",
                "always_do_this is only supported when approving a categorization proposal",
            ));
        }
        Some(
            Box::pin(prepare_always_rule_for_categorization(
                cx,
                &row.payload,
                input.rule.as_ref(),
            ))
            .await?,
        )
    } else {
        None
    };

    let payload_sha256 = proposal::payload_sha256(&row.payload);
    let decision = match kind {
        ProposalKind::Categorization => {
            let item_count = row.payload.get("items").and_then(Value::as_array).map_or(0, Vec::len);
            mutation_policy::evaluate_agent_categorization(true, item_count, Some(row.id))
        }
        _ => mutation_policy::evaluate_agent_approval(kind.as_str(), true, Some(row.id)),
    };

    let mut evidence = serde_json::to_value(&decision.evidence).map_err(|e| CommandError::Internal(e.into()))?;
    if let Some(obj) = evidence.as_object_mut() {
        obj.insert("payload_sha256".into(), json!(payload_sha256));
        if let Some(agent_key_id) = row.proposed_by {
            obj.insert("proposed_by".into(), json!(agent_key_id));
        }
    }

    let recorded_decision = mutation_decisions::record(
        &mut cx.tx,
        NewMutationDecision {
            company_id: cx.company_id,
            policy_name: decision.policy_name,
            policy_version: decision.policy_version,
            action: &decision.action,
            outcome: decision.outcome,
            reason: decision.reason,
            source: "proposal.approve",
            evidence: &evidence,
            initiator_kind: ActorKind::Person,
            initiator_id: Some(reviewer_id),
            subject_id: Some(row.id),
            run_id: cx.run_id,
            at: cx.now,
        },
    )
    .await?;

    let prev_decision_id = cx.mutation_decision_id.replace(recorded_decision.id);

    let stored_payload = row.payload.clone();
    let stored_preview = row.preview.clone();
    let proposal_id = row.id;
    let proposed_by = row.proposed_by;
    let exec_res = cx
        .in_savepoint("proposal_execute", move |cx| {
            Box::pin(execute_for_kind(
                cx,
                proposal_id,
                proposed_by,
                kind,
                stored_payload,
                stored_preview,
            ))
        })
        .await;

    let response = match exec_res {
        Ok(mut output) => {
            let always_rule_outcome = if let Some(prep) = prepared_always_rule {
                let reviewer_name = access::get_person(&mut cx.tx, reviewer_id).await?.map(|p| {
                    let n = p.name.trim();
                    if n.is_empty() { p.email } else { n.to_owned() }
                });
                let rule_evidence = json!({
                    "origin": "proposal_approval",
                    "proposal_id": row.id,
                    "proposal_kind": row.kind,
                    "approved_by": reviewer_id,
                    "approved_by_name": reviewer_name,
                    "mutation_decision_id": recorded_decision.id,
                    "transaction_ids": output.result_fields.get("transaction_ids").cloned().unwrap_or_else(|| json!([])),
                });
                let outcome = Box::pin(rule_cmd::commit_always_rule_in_tx(
                    cx,
                    prep,
                    SOURCE_APPROVAL_ALWAYS,
                    reviewer_id,
                    &rule_evidence,
                ))
                .await?;
                output.result_fields.insert("rule_id".into(), json!(outcome.rule.id));
                output
                    .result_fields
                    .insert("rule_version_id".into(), json!(outcome.version.id));
                output
                    .result_fields
                    .insert("rule_version".into(), json!(outcome.version.version_number));
                output
                    .result_fields
                    .insert("rule_action_taken".into(), json!(outcome.action_taken));
                Some(outcome)
            } else {
                None
            };

            let mut result_map = output.result_fields.clone();
            result_map.insert("payload_sha256".into(), json!(payload_sha256));
            result_map.insert("mutation_decision_id".into(), json!(recorded_decision.id));
            result_map.insert("mutation_policy".into(), json!(decision));
            let result_val = Value::Object(result_map);

            let updated = proposals::mark_approved(&mut cx.tx, row.id, reviewer_id, &result_val, cx.now)
                .await?
                .ok_or_else(|| proposal_err(ProposalError::NotPending { status: row.status }))?;

            let mut event_map = Map::new();
            event_map.insert("proposal_id".into(), json!(updated.id));
            event_map.insert("kind".into(), json!(updated.kind));
            event_map.insert("status".into(), json!(updated.status));
            event_map.insert("proposed_by".into(), json!(updated.proposed_by));
            event_map.insert("reviewed_by".into(), json!(reviewer_id));
            event_map.insert("payload_sha256".into(), json!(payload_sha256));
            event_map.insert("mutation_decision_id".into(), json!(recorded_decision.id));
            event_map.insert("mutation_policy".into(), json!(decision));
            for (k, v) in output.result_fields {
                event_map.insert(k, v);
            }

            cx.emit("proposal.approved", Some(updated.id), Value::Object(event_map))
                .await?;

            let mut resp = Map::new();
            resp.insert("proposal".into(), serialize_proposal(&updated));
            if let Some(ar) = always_rule_outcome {
                let match_preview =
                    rule_cmd::preview_always_rule_historical_matches(cx, &ar.rule.to_definition()).await?;
                resp.insert("rule".into(), json!(ar.rule));
                resp.insert("rule_version".into(), json!(ar.version));
                resp.insert("rule_action_taken".into(), json!(ar.action_taken));
                resp.insert("rule_match_preview".into(), match_preview);
            }
            Ok(Value::Object(resp))
        }
        Err(CommandError::Internal(err)) => Err(CommandError::Internal(err)),
        Err(exec_err) => {
            let error_code = exec_err.code();
            let error_message = exec_err.to_string();
            let result_val = json!({
                "error": {
                    "code": error_code,
                    "message": error_message,
                },
                "errors": [error_message],
                "payload_sha256": payload_sha256,
                "mutation_decision_id": recorded_decision.id,
                "mutation_policy": decision,
            });

            let updated = proposals::mark_failed(&mut cx.tx, row.id, reviewer_id, &result_val, cx.now)
                .await?
                .ok_or_else(|| proposal_err(ProposalError::NotPending { status: row.status }))?;

            cx.emit(
                "proposal.failed",
                Some(updated.id),
                json!({
                    "proposal_id": updated.id,
                    "kind": updated.kind,
                    "status": updated.status,
                    "proposed_by": updated.proposed_by,
                    "reviewed_by": reviewer_id,
                    "payload_sha256": payload_sha256,
                    "mutation_decision_id": recorded_decision.id,
                    "mutation_policy": decision,
                    "error_code": error_code,
                    "error_message": error_message,
                }),
            )
            .await?;

            Ok(json!({ "proposal": serialize_proposal(&updated) }))
        }
    };

    cx.mutation_decision_id = prev_decision_id;
    response
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RejectInput {
    id: Uuid,
    reason: Option<String>,
}

async fn reject(cx: &mut Cx<'_>, input: RejectInput) -> Result<Value, CommandError> {
    let reviewer_id = require_person_id(cx.actor, "proposal.reject")?;
    let reason = proposal::normalize_reject_reason(input.reason.as_deref()).map_err(proposal_err)?;

    let row = proposals::get_for_update(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("proposal"))?;
    proposal::ensure_pending(row.status).map_err(proposal_err)?;

    let result_val = match &reason {
        Some(r) => json!({ "reason": r }),
        None => json!({}),
    };

    let updated = proposals::mark_rejected(&mut cx.tx, row.id, reviewer_id, &result_val, cx.now)
        .await?
        .ok_or_else(|| proposal_err(ProposalError::NotPending { status: row.status }))?;

    cx.emit(
        "proposal.rejected",
        Some(updated.id),
        json!({
            "proposal_id": updated.id,
            "kind": updated.kind,
            "status": updated.status,
            "proposed_by": updated.proposed_by,
            "reviewed_by": reviewer_id,
            "reason": reason,
        }),
    )
    .await?;

    Ok(json!({ "proposal": serialize_proposal(&updated) }))
}

// ── categorization ────────────────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CategorizationItemInput {
    transaction_id: Uuid,
    account_id: Option<Uuid>,
    account_number: Option<String>,
    memo: Option<String>,
    contact_id: Option<Uuid>,
    #[serde(default)]
    segments: Vec<LineSegmentAssignment>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CategorizationPayloadInput {
    items: Vec<CategorizationItemInput>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredCategorizationItem {
    transaction_id: Uuid,
    account_id: Uuid,
    memo: Option<String>,
    contact_id: Option<Uuid>,
    #[serde(default)]
    segments: Vec<LineSegmentAssignment>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredCategorizationPayload {
    items: Vec<StoredCategorizationItem>,
}

async fn prepare_always_rule_for_categorization(
    cx: &mut Cx<'_>,
    payload: &Value,
    override_opt: Option<&rule_cmd::AlwaysRuleOverride>,
) -> Result<rule_cmd::PreparedAlwaysRule, CommandError> {
    let parsed: StoredCategorizationPayload = parse(payload.clone())?;
    let mut loaded_rows = Vec::with_capacity(parsed.items.len());
    for item in &parsed.items {
        if let Some(txn) = bank_transactions::get(&mut cx.tx, item.transaction_id).await? {
            loaded_rows.push((txn, item));
        }
    }
    let approved_rows: Vec<ApprovedRowForRule<'_>> = loaded_rows
        .iter()
        .map(|(txn, item)| ApprovedRowForRule {
            description: txn.description.as_deref(),
            amount_cents: txn.amount_cents,
            feed_account_id: txn.feed_account_id,
            account_id: Some(item.account_id),
            contact_id: item.contact_id,
            segments: &item.segments,
        })
        .collect();

    let derived = domain_rule::derive_rule_from_approved_rows(&approved_rows)
        .map_err(|e| CommandError::refused(e.code(), e.to_string()))?;

    rule_cmd::prepare_always_rule_in_tx(cx, &derived, override_opt).await
}

async fn prepare_categorization(cx: &mut Cx<'_>, payload: Value) -> Result<PreparedOutcome, CommandError> {
    let input: CategorizationPayloadInput = parse(payload)?;
    if input.items.is_empty() || input.items.len() > categorization::MAX_PROPOSAL_BATCH {
        return Err(CommandError::refused(
            "bad_batch",
            format!("items must contain 1..={} entries", categorization::MAX_PROPOSAL_BATCH),
        ));
    }

    let mut seen_txns = HashSet::with_capacity(input.items.len());
    let mut stored_items = Vec::with_capacity(input.items.len());
    let mut results = Vec::with_capacity(input.items.len());
    let mut failures: Vec<(Uuid, &'static str, String)> = Vec::new();

    for (idx, item) in input.items.into_iter().enumerate() {
        let txn_id = item.transaction_id;

        // Validate structural account selector (exactly one of account_id or account_number).
        let selector_error = match (&item.account_id, item.account_number.as_deref()) {
            (Some(_), Some(_)) | (None, None) => Some(format!(
                "item {}: provide either account_id or account_number, not both",
                idx + 1
            )),
            (None, Some(raw_num)) if raw_num.trim().is_empty() => {
                Some(format!("item {}: account_number cannot be blank", idx + 1))
            }
            _ => None,
        };
        if let Some(msg) = selector_error {
            if !cx.preview {
                return Err(CommandError::Invalid(msg));
            }
            results.push(json!({
                "transaction_id": txn_id,
                "ok": false,
                "code": "invalid_input",
                "error": msg,
            }));
            failures.push((txn_id, "invalid_input", msg));
            continue;
        }

        if !seen_txns.insert(txn_id) {
            let msg = "duplicate transaction_id in batch".to_owned();
            results.push(json!({
                "transaction_id": txn_id,
                "ok": false,
                "code": "duplicate_transaction_id",
                "error": msg,
            }));
            failures.push((txn_id, "duplicate_transaction_id", msg));
            continue;
        }

        let Some(txn) = bank_transactions::get(&mut cx.tx, txn_id).await? else {
            let msg = "bank_transaction not found".to_owned();
            results.push(json!({
                "transaction_id": txn_id,
                "ok": false,
                "code": "not_found",
                "error": msg,
            }));
            failures.push((txn_id, "not_found", msg));
            continue;
        };

        let resolved_acct = match (item.account_id, item.account_number.as_deref()) {
            (Some(id), None) => accounts::get_by_id(&mut cx.tx, id).await?,
            (None, Some(raw_num)) => accounts::get_by_number(&mut cx.tx, raw_num.trim()).await?,
            _ => unreachable!("checked above"),
        };
        let Some(acct) = resolved_acct else {
            let msg = "category account not found".to_owned();
            results.push(json!({
                "transaction_id": txn_id,
                "ok": false,
                "code": "account_not_found",
                "error": msg,
            }));
            failures.push((txn_id, "account_not_found", msg));
            continue;
        };

        let preview_txn = txn.clone();
        let preview_acct_id = acct.id;
        let preview_memo = item.memo.clone();
        let preview_contact_id = item.contact_id;
        let preview_segments = item.segments.clone();

        let preview_res = cx
            .in_preview_savepoint("proposal_cat_preview", move |cx| {
                Box::pin(async move {
                    let outcome = bank_txn_cmd::categorize_row(
                        cx,
                        &preview_txn,
                        bank_txn_cmd::Categorization {
                            target: bank_txn_cmd::CategorizationTarget::Single {
                                account_id: preview_acct_id,
                            },
                            period_id: None,
                            memo: preview_memo,
                            contact_id: preview_contact_id,
                            segments: preview_segments,
                            source: EntrySource::Import,
                            learn_merchant_memory: false,
                        },
                        bank_txn_cmd::CategorizationLineage {
                            evidence: json!({ "source": "agent_proposal_preview" }),
                            ..Default::default()
                        },
                    )
                    .await?;
                    let lines = journal::list_lines(&mut cx.tx, outcome.journal_entry.id).await?;
                    Ok((outcome.journal_entry, lines))
                })
            })
            .await;

        match preview_res {
            Ok((je, lines)) => {
                let would_post_lines: Vec<Value> = lines
                    .into_iter()
                    .map(|l| {
                        json!({
                            "position": l.position,
                            "account_id": l.account_id,
                            "account_number": l.account_number,
                            "account_name": l.account_name,
                            "side": l.side,
                            "amount": l.amount,
                        })
                    })
                    .collect();

                results.push(json!({
                    "transaction_id": txn.id,
                    "ok": true,
                    "description": txn.description,
                    "amount_cents": txn.amount_cents,
                    "account_id": acct.id,
                    "account_number": acct.number,
                    "account_name": acct.name,
                    "memo": je.memo,
                    "contact_id": item.contact_id,
                    "would_post": {
                        "entry_date": je.entry_date,
                        "memo": je.memo,
                        "lines": would_post_lines,
                    },
                }));

                let mut stored_item = Map::new();
                stored_item.insert("transaction_id".into(), json!(txn.id));
                stored_item.insert("account_id".into(), json!(acct.id));
                if let Some(m) = item.memo.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    stored_item.insert("memo".into(), json!(m));
                }
                if let Some(cid) = item.contact_id {
                    stored_item.insert("contact_id".into(), json!(cid));
                }
                if !item.segments.is_empty() {
                    stored_item.insert(
                        "segments".into(),
                        json!(domain_rule::canonical_segments(&item.segments)),
                    );
                }
                stored_items.push(Value::Object(stored_item));
            }
            Err(CommandError::Internal(err)) => return Err(CommandError::Internal(err)),
            Err(err) => {
                let code = err.code();
                let msg = err.to_string();
                results.push(json!({
                    "transaction_id": txn_id,
                    "ok": false,
                    "code": code,
                    "error": msg,
                }));
                failures.push((txn_id, code, msg));
            }
        }
    }

    if !failures.is_empty() {
        let total = results.len();
        let failed_count = failures.len();
        let ok_count = total - failed_count;

        if cx.preview {
            return Ok(PreparedOutcome::PreviewOnly {
                response: json!({
                    "ok": false,
                    "transaction_count": total,
                    "ok_count": ok_count,
                    "failed_count": failed_count,
                    "results": results,
                    "message": format!(
                        "Dry run complete: {failed_count} of {total} item(s) failed validation; fix failing items before committing."
                    ),
                }),
                event_payload: json!({
                    "kind": "categorization",
                    "transaction_count": total,
                    "ok_count": ok_count,
                    "failed_count": failed_count,
                }),
            });
        }

        let detail = failures
            .iter()
            .map(|(id, code, msg)| format!("{id}: {code} ({msg})"))
            .collect::<Vec<_>>()
            .join("; ");
        return Err(CommandError::refused(
            "invalid_categorization_proposal",
            format!("{failed_count} of {total} item(s) failed validation: {detail}"),
        ));
    }

    let count = stored_items.len();
    let noun = if count == 1 { "transaction" } else { "transactions" };
    let txn_ids: Vec<Value> = stored_items
        .iter()
        .filter_map(|v| v.get("transaction_id").cloned())
        .collect();

    let preview = json!({
        "name": format!("Categorize {count} {noun}"),
        "transaction_count": count,
        "transactions": results,
    });
    let stored_payload = json!({ "items": stored_items });

    let mut extra_response_fields = Map::new();
    extra_response_fields.insert("ok".into(), json!(true));
    extra_response_fields.insert("transaction_count".into(), json!(count));
    extra_response_fields.insert("ok_count".into(), json!(count));
    extra_response_fields.insert("failed_count".into(), json!(0));
    extra_response_fields.insert("results".into(), json!(results));

    let mut extra_event_fields = Map::new();
    extra_event_fields.insert("transaction_count".into(), json!(count));
    extra_event_fields.insert("transaction_ids".into(), Value::Array(txn_ids));

    Ok(PreparedOutcome::Ready(PreparedProposal {
        stored_kind: ProposalKind::Categorization,
        stored_payload,
        preview,
        extra_response_fields,
        extra_event_fields,
    }))
}

async fn execute_categorization(
    cx: &mut Cx<'_>,
    proposal_id: Uuid,
    payload: Value,
) -> Result<ExecutionOutput, CommandError> {
    let mut parsed: StoredCategorizationPayload = parse(payload)?;
    if parsed.items.is_empty() || parsed.items.len() > categorization::MAX_PROPOSAL_BATCH {
        return Err(CommandError::refused(
            "bad_batch",
            format!("items must contain 1..={} entries", categorization::MAX_PROPOSAL_BATCH),
        ));
    }

    // Lock transactions in deterministic UUID order to prevent deadlocks under
    // concurrent approvals.
    parsed.items.sort_by_key(|item| item.transaction_id);

    let mut transaction_ids = Vec::with_capacity(parsed.items.len());
    let mut journal_entry_ids = Vec::with_capacity(parsed.items.len());

    for item in parsed.items {
        let row = bank_transactions::get_for_update(&mut cx.tx, item.transaction_id)
            .await?
            .ok_or(CommandError::NotFound("bank_transaction"))?;

        let outcome = bank_txn_cmd::categorize_row(
            cx,
            &row,
            bank_txn_cmd::Categorization {
                target: bank_txn_cmd::CategorizationTarget::Single {
                    account_id: item.account_id,
                },
                period_id: None,
                memo: item.memo,
                contact_id: item.contact_id,
                segments: item.segments,
                source: EntrySource::Import,
                learn_merchant_memory: true,
            },
            bank_txn_cmd::CategorizationLineage {
                evidence: json!({
                    "source": "agent_proposal",
                    "proposal_id": proposal_id,
                }),
                ..Default::default()
            },
        )
        .await?;

        transaction_ids.push(outcome.transaction.id);
        journal_entry_ids.push(outcome.journal_entry.id);
    }

    let mut result_fields = Map::new();
    result_fields.insert("transaction_ids".into(), json!(transaction_ids));
    result_fields.insert("journal_entry_ids".into(), json!(journal_entry_ids));
    Ok(ExecutionOutput { result_fields })
}

// ── automation ────────────────────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AutomationProposalPayloadInput {
    name: String,
    description_pattern: String,
    rule_action: Option<RuleAction>,
    category_account_id: Option<Uuid>,
    category_account_number: Option<String>,
    feed_account_id: Option<Uuid>,
    contact_id: Option<Uuid>,
    amount_match: Option<AmountMatch>,
    amount_value_cents: Option<i64>,
    amount_max_cents: Option<i64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredAutomationPayload {
    name: String,
    description_pattern: String,
    rule_action: RuleAction,
    category_account_id: Option<Uuid>,
    feed_account_id: Option<Uuid>,
    contact_id: Option<Uuid>,
    amount_match: AmountMatch,
    amount_value_cents: Option<i64>,
    amount_max_cents: Option<i64>,
}

fn rule_domain_err(e: domain_rule::RuleError) -> CommandError {
    CommandError::refused(e.code(), e.to_string())
}

async fn prepare_automation(cx: &mut Cx<'_>, payload: Value) -> Result<PreparedProposal, CommandError> {
    let input: AutomationProposalPayloadInput = parse(payload)?;
    let name = domain_rule::validate_proposal_name(&input.name).map_err(rule_domain_err)?;
    let description_pattern =
        domain_rule::validate_proposal_pattern(&input.description_pattern).map_err(rule_domain_err)?;
    let rule_action = input.rule_action.unwrap_or(RuleAction::Categorize);
    let amount_match = input.amount_match.unwrap_or(AmountMatch::Any);
    let amount_value_cents = input.amount_value_cents.map(visibooks_domain::Cents);
    let amount_max_cents = input.amount_max_cents.map(visibooks_domain::Cents);

    domain_rule::validate_amount_match(amount_match, amount_value_cents, amount_max_cents).map_err(rule_domain_err)?;

    let category_account = match rule_action {
        RuleAction::Categorize => match (input.category_account_id, input.category_account_number.as_deref()) {
            (Some(_), Some(_)) => {
                return Err(CommandError::Invalid(
                    "provide either category_account_id or category_account_number, not both".into(),
                ));
            }
            (None, None) => {
                return Err(rule_domain_err(domain_rule::RuleError::CategoryAccountRequired));
            }
            (Some(id), None) => {
                let acct = accounts::get_by_id(&mut cx.tx, id).await?.ok_or_else(|| {
                    CommandError::refused("account_not_found", format!("category account {id} not found"))
                })?;
                if !acct.active {
                    return Err(CommandError::refused(
                        "account_inactive",
                        format!("category account {} ({}) is inactive", acct.number, acct.name),
                    ));
                }
                Some(acct)
            }
            (None, Some(raw_num)) => {
                let num = raw_num.trim();
                if num.is_empty() {
                    return Err(CommandError::Invalid("category_account_number cannot be blank".into()));
                }
                let acct = accounts::get_by_number(&mut cx.tx, num).await?.ok_or_else(|| {
                    CommandError::refused("account_not_found", format!("category account {num} not found"))
                })?;
                if !acct.active {
                    return Err(CommandError::refused(
                        "account_inactive",
                        format!("category account {} ({}) is inactive", acct.number, acct.name),
                    ));
                }
                Some(acct)
            }
        },
        RuleAction::Ignore => {
            if input.category_account_id.is_some() || input.category_account_number.is_some() {
                return Err(rule_domain_err(domain_rule::RuleError::CategoryAccountNotAllowed));
            }
            None
        }
    };

    let feed_account =
        match input.feed_account_id {
            Some(fid) => Some(connections::get_feed_account(&mut cx.tx, fid).await?.ok_or_else(|| {
                CommandError::refused("feed_account_not_found", format!("feed account {fid} not found"))
            })?),
            None => None,
        };

    if let Some(cid) = input.contact_id
        && contacts::get_by_id(&mut cx.tx, cid).await?.is_none()
    {
        return Err(CommandError::refused(
            "contact_not_found",
            format!("contact {cid} not found"),
        ));
    }

    let def = RuleDefinition {
        name: name.clone(),
        description_pattern: description_pattern.clone(),
        rule_action,
        amount_match,
        amount_value_cents,
        amount_max_cents,
        category_account_id: category_account.as_ref().map(|a| a.id),
        feed_account_id: feed_account.as_ref().map(|f| f.id),
        contact_id: input.contact_id,
        segments: Vec::new(),
        active: true,
        auto_apply: true,
    };

    if let Some(existing_id) = rules::find_equivalent(&mut cx.tx, &def).await? {
        let mut extra = Map::new();
        extra.insert("existing_rule_id".into(), json!(existing_id));
        return Err(CommandError::ConflictWith {
            code: "automation_exists",
            detail: format!("equivalent automation {existing_id} already exists"),
            extra,
        });
    }

    let (matching_count, samples) = rules::preview_matches(&mut cx.tx, &def, PROPOSAL_PREVIEW_SAMPLE_LIMIT).await?;

    let stored_payload = json!({
        "name": def.name,
        "description_pattern": def.description_pattern,
        "rule_action": def.rule_action,
        "category_account_id": def.category_account_id,
        "feed_account_id": def.feed_account_id,
        "contact_id": def.contact_id,
        "amount_match": def.amount_match,
        "amount_value_cents": def.amount_value_cents.map(|c| c.0),
        "amount_max_cents": def.amount_max_cents.map(|c| c.0),
    });

    let action_label = domain_rule::preview_action_label(
        def.rule_action,
        category_account.as_ref().map(|a| (a.number.as_str(), a.name.as_str())),
    );
    let sample_transactions: Vec<Value> = samples
        .into_iter()
        .map(|t| {
            json!({
                "id": t.id,
                "posted_on": t.posted_on,
                "description": t.description,
                "amount_cents": t.amount_cents,
            })
        })
        .collect();

    let preview = json!({
        "name": def.name,
        "description_pattern": def.description_pattern,
        "rule_action": def.rule_action,
        "feed_account": feed_account.as_ref().map(|f| f.name.as_str()),
        "amount_match": def.amount_match,
        "amount_value_cents": def.amount_value_cents.map(|c| c.0),
        "amount_max_cents": def.amount_max_cents.map(|c| c.0),
        "action": action_label,
        "matching_count": matching_count,
        "sample_transactions": sample_transactions,
    });

    let mut extra_response_fields = Map::new();
    extra_response_fields.insert("matching_count".into(), json!(matching_count));

    let mut extra_event_fields = Map::new();
    extra_event_fields.insert("matching_count".into(), json!(matching_count));
    extra_event_fields.insert("rule_action".into(), json!(def.rule_action));

    Ok(PreparedProposal {
        stored_kind: ProposalKind::Automation,
        stored_payload,
        preview,
        extra_response_fields,
        extra_event_fields,
    })
}

async fn execute_automation(
    cx: &mut Cx<'_>,
    proposal_id: Uuid,
    payload: Value,
    preview: &Value,
) -> Result<ExecutionOutput, CommandError> {
    let reviewer_id = require_person_id(cx.actor, "proposal.approve")?;
    let parsed: StoredAutomationPayload = parse(payload)?;

    let def = RuleDefinition {
        name: domain_rule::validate_name(&parsed.name).map_err(rule_domain_err)?,
        description_pattern: domain_rule::validate_pattern(&parsed.description_pattern).map_err(rule_domain_err)?,
        rule_action: parsed.rule_action,
        amount_match: parsed.amount_match,
        amount_value_cents: parsed.amount_value_cents.map(visibooks_domain::Cents),
        amount_max_cents: parsed.amount_max_cents.map(visibooks_domain::Cents),
        category_account_id: parsed.category_account_id,
        feed_account_id: parsed.feed_account_id,
        contact_id: parsed.contact_id,
        segments: Vec::new(),
        active: true,
        auto_apply: true,
    };

    if let Some(existing_id) = rules::find_equivalent(&mut cx.tx, &def).await? {
        let mut extra = Map::new();
        extra.insert("existing_rule_id".into(), json!(existing_id));
        return Err(CommandError::ConflictWith {
            code: "automation_exists",
            detail: format!("equivalent automation {existing_id} already exists"),
            extra,
        });
    }

    let evidence = json!({
        "proposal_id": proposal_id,
        "mutation_decision_id": cx.mutation_decision_id,
    });

    let (rule, version) =
        rule_cmd::create_rule_in_tx(cx, &def, SOURCE_AGENT_APPROVAL, Some(reviewer_id), &evidence).await?;

    let mut result_fields = Map::new();
    result_fields.insert("rule_id".into(), json!(rule.id));
    result_fields.insert("automation_id".into(), json!(rule.id));
    result_fields.insert("automation_name".into(), json!(rule.name));
    result_fields.insert("rule_version_id".into(), json!(version.id));
    result_fields.insert("rule_version".into(), json!(version.version_number));
    result_fields.insert("definition_sha256".into(), json!(version.definition_sha256));
    if let Some(matching_count) = preview.get("matching_count").and_then(Value::as_i64) {
        result_fields.insert("matching_count_at_proposal".into(), json!(matching_count));
    }

    Ok(ExecutionOutput { result_fields })
}

// ── transfer_link ─────────────────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TransferLinkPayload {
    left_transaction_id: Uuid,
    right_transaction_id: Uuid,
}

async fn prepare_transfer_link(cx: &mut Cx<'_>, payload: Value) -> Result<PreparedProposal, CommandError> {
    let input: TransferLinkPayload = parse(payload)?;
    let (left_id, right_id) =
        visibooks_domain::transfer::canonical_pair(input.left_transaction_id, input.right_transaction_id)
            .map_err(|e| CommandError::refused(e.code(), e.to_string()))?;

    let (m, je, lines) = cx
        .in_preview_savepoint("proposal_transfer_preview", move |cx| {
            Box::pin(async move {
                let outcome = transfer_cmd::create_and_confirm_in_tx(cx, left_id, right_id, None).await?;
                let lines = journal::list_lines(&mut cx.tx, outcome.journal_entry.id).await?;
                Ok((outcome.transaction_match, outcome.journal_entry, lines))
            })
        })
        .await?;

    let would_post_lines: Vec<Value> = lines
        .into_iter()
        .map(|l| {
            json!({
                "position": l.position,
                "account_id": l.account_id,
                "account_number": l.account_number,
                "account_name": l.account_name,
                "side": l.side,
                "amount": l.amount,
            })
        })
        .collect();

    let preview = json!({
        "left_transaction": m.left_transaction,
        "right_transaction": m.right_transaction,
        "amount_cents": m.amount_cents,
        "date_distance_days": m.date_distance_days,
        "would_post": {
            "entry_date": je.entry_date,
            "memo": je.memo,
            "lines": would_post_lines,
        },
    });

    let stored_payload = json!({
        "left_transaction_id": left_id,
        "right_transaction_id": right_id,
    });

    let mut extra_response_fields = Map::new();
    extra_response_fields.insert("left_transaction_id".into(), json!(left_id));
    extra_response_fields.insert("right_transaction_id".into(), json!(right_id));
    extra_response_fields.insert("amount_cents".into(), json!(m.amount_cents));
    extra_response_fields.insert("would_post".into(), preview["would_post"].clone());

    let mut extra_event_fields = Map::new();
    extra_event_fields.insert("left_transaction_id".into(), json!(left_id));
    extra_event_fields.insert("right_transaction_id".into(), json!(right_id));
    extra_event_fields.insert("amount_cents".into(), json!(m.amount_cents));

    Ok(PreparedProposal {
        stored_kind: ProposalKind::TransferLink,
        stored_payload,
        preview,
        extra_response_fields,
        extra_event_fields,
    })
}

// ── invoice_post (#71) ────────────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InvoicePostPayload {
    invoice_id: Uuid,
}

async fn prepare_invoice_post(cx: &mut Cx<'_>, payload: Value) -> Result<PreparedProposal, CommandError> {
    let parsed: InvoicePostPayload = parse(payload)?;
    let invoice_id = parsed.invoice_id;
    let is_preview = cx.preview;

    let outcome = cx
        .in_preview_savepoint("proposal_preview", move |cx| {
            Box::pin(invoice_cmd::post_invoice_in_tx(cx, invoice_id))
        })
        .await?;

    let stored_payload = json!({ "invoice_id": invoice_id });
    let preview = json!({
        "posts_to_ledger": true,
        "would_debit_ar_minor": outcome.invoice.total_cents,
        "invoice": outcome.detail,
        "journal_entry": outcome.journal_entry,
    });

    let mut extra_response_fields = Map::new();
    extra_response_fields.insert("dry_run".into(), json!(is_preview));
    extra_response_fields.insert("posts_to_ledger".into(), json!(true));
    extra_response_fields.insert("would_debit_ar_minor".into(), json!(outcome.invoice.total_cents));
    extra_response_fields.insert("invoice".into(), outcome.detail);
    extra_response_fields.insert("journal_entry".into(), outcome.journal_entry);

    let mut extra_event_fields = Map::new();
    extra_event_fields.insert("invoice_id".into(), json!(invoice_id));
    extra_event_fields.insert("would_debit_ar_minor".into(), json!(outcome.invoice.total_cents));

    Ok(PreparedProposal {
        stored_kind: ProposalKind::InvoicePost,
        stored_payload,
        preview,
        extra_response_fields,
        extra_event_fields,
    })
}

async fn execute_transfer_link(
    cx: &mut Cx<'_>,
    proposal_id: Uuid,
    payload: Value,
) -> Result<ExecutionOutput, CommandError> {
    let input: TransferLinkPayload = parse(payload)?;
    let outcome = transfer_cmd::create_and_confirm_in_tx(
        cx,
        input.left_transaction_id,
        input.right_transaction_id,
        Some(proposal_id),
    )
    .await?;

    let mut result_fields = Map::new();
    result_fields.insert("transaction_match_id".into(), json!(outcome.transaction_match.id));
    result_fields.insert("journal_entry_id".into(), json!(outcome.journal_entry.id));
    result_fields.insert("left_transaction_id".into(), json!(outcome.left_transaction.id));
    result_fields.insert("right_transaction_id".into(), json!(outcome.right_transaction.id));

    Ok(ExecutionOutput { result_fields })
}

async fn execute_invoice_post(cx: &mut Cx<'_>, payload: Value) -> Result<ExecutionOutput, CommandError> {
    let _reviewer_id = require_person_id(cx.actor, "proposal.approve")?;
    let parsed: InvoicePostPayload = parse(payload)?;
    let outcome = invoice_cmd::post_invoice_in_tx(cx, parsed.invoice_id).await?;

    let mut result_fields = Map::new();
    result_fields.insert("invoice_id".into(), json!(outcome.invoice.id));
    result_fields.insert("invoice_number".into(), json!(outcome.invoice.invoice_number));
    result_fields.insert("journal_entry_id".into(), json!(outcome.journal_entry_id));
    result_fields.insert("total_cents".into(), json!(outcome.invoice.total_cents));

    Ok(ExecutionOutput { result_fields })
}

// ── playbook_ruling (#277) ────────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PlaybookRulingPayloadInput {
    business_context_id: Uuid,
    ruling: String,
    #[serde(default)]
    context_key: Option<String>,
    #[serde(default)]
    title: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredPlaybookRulingPayload {
    business_context_id: Uuid,
    context_key: String,
    #[serde(default)]
    title: Option<String>,
    ruling: String,
}

async fn prepare_playbook_ruling(cx: &mut Cx<'_>, payload: Value) -> Result<PreparedProposal, CommandError> {
    let input: PlaybookRulingPayloadInput = parse(payload)?;
    let bc = business_contexts::get(&mut cx.tx, input.business_context_id)
        .await?
        .ok_or(CommandError::NotFound("business_context"))?;

    if bc.status != BusinessContextStatus::Answered || bc.answer_source != Some(AnswerSource::OwnerReview) {
        return Err(CommandError::refused(
            "business_context_not_answered",
            "a playbook ruling can only be proposed after a person has answered the question",
        ));
    }

    let ruling = domain_playbook::validate_playbook_ruling(&input.ruling)
        .map_err(|e| CommandError::refused(e.code(), e.to_string()))?;

    let context_key = match input.context_key.as_deref() {
        Some(raw) => {
            domain_bc::validate_context_key(raw).map_err(|e| CommandError::refused(e.code(), e.to_string()))?
        }
        None => bc.context_key.clone(),
    };
    let title = match input.title.as_deref() {
        Some(raw) => {
            domain_bc::validate_title(Some(raw)).map_err(|e| CommandError::refused(e.code(), e.to_string()))?
        }
        None => bc.title.clone(),
    };

    let (topic_slug, topic_title) = domain_playbook::topic_for_context_key(&context_key);
    let existing = business_contexts::find_answered_entity_by_key(&mut cx.tx, &context_key).await?;

    let stored_payload = json!({
        "business_context_id": bc.id,
        "context_key": context_key,
        "title": title,
        "ruling": ruling,
    });

    let preview = json!({
        "business_context_id": bc.id,
        "context_key": context_key,
        "topic": topic_slug,
        "topic_title": topic_title,
        "title": title,
        "ruling": ruling,
        "source_question": bc.question,
        "source_answer": bc.answer,
        "will_supersede_id": existing.as_ref().map(|r| r.id),
        "will_supersede_answer": existing.as_ref().and_then(|r| r.answer.clone()),
    });

    let mut extra_event_fields = Map::new();
    extra_event_fields.insert("business_context_id".into(), json!(bc.id));
    extra_event_fields.insert("context_key".into(), json!(context_key));

    Ok(PreparedProposal {
        stored_kind: ProposalKind::PlaybookRuling,
        stored_payload,
        preview,
        extra_response_fields: Map::new(),
        extra_event_fields,
    })
}

async fn execute_playbook_ruling(
    cx: &mut Cx<'_>,
    proposal_id: Uuid,
    proposed_by: Option<Uuid>,
    payload: Value,
) -> Result<ExecutionOutput, CommandError> {
    let reviewer_id = require_person_id(cx.actor, "proposal.approve")?;
    let parsed: StoredPlaybookRulingPayload = parse(payload)?;

    let source_bc = business_contexts::get(&mut cx.tx, parsed.business_context_id)
        .await?
        .ok_or(CommandError::NotFound("business_context"))?;

    let reviewer_name = access::get_person(&mut cx.tx, reviewer_id)
        .await?
        .map(|p| {
            let n = p.name.trim();
            if n.is_empty() { p.email } else { n.to_owned() }
        })
        .unwrap_or_else(|| "owner".to_owned());

    let source_note: String = format!(
        "Accepted proposed playbook ruling (proposal {proposal_id}, question {}) by {reviewer_name}",
        source_bc.id
    )
    .chars()
    .take(domain_bc::SOURCE_NOTE_MAX)
    .collect();

    let resources_json = json!([
        {
            "type": "business_context",
            "id": source_bc.id.to_string(),
            "label": source_bc.context_key,
        },
        {
            "type": "proposal",
            "id": proposal_id.to_string(),
            "label": "playbook_ruling",
        },
    ]);
    let options_json = json!([]);

    let (created, superseded_count) = business_contexts::create_answered(
        &mut cx.tx,
        NewAnsweredContext {
            company_id: cx.company_id,
            agent_key_id: proposed_by,
            asked_by_person_id: source_bc.asked_by_person_id,
            context_key: &parsed.context_key,
            title: parsed.title.as_deref(),
            question: &source_bc.question,
            why_it_matters: source_bc.why_it_matters.as_deref(),
            options: &options_json,
            resources: &resources_json,
            answer: &parsed.ruling,
            memory_scope: MemoryScope::Entity,
            answer_source: AnswerSource::OwnerReview,
            source_note: Some(&source_note),
            answered_by: Some(reviewer_id),
            at: cx.now,
        },
    )
    .await?;

    cx.emit(
        "business_context.ruling_accepted",
        Some(created.id),
        json!({
            "business_context_id": created.id,
            "source_business_context_id": source_bc.id,
            "proposal_id": proposal_id,
            "context_key": created.context_key,
            "ruling": parsed.ruling,
            "superseded_count": superseded_count,
            "accepted_by": reviewer_id,
        }),
    )
    .await?;

    let mut result_fields = Map::new();
    result_fields.insert("business_context_id".into(), json!(created.id));
    result_fields.insert("source_business_context_id".into(), json!(source_bc.id));
    result_fields.insert("context_key".into(), json!(created.context_key));
    result_fields.insert("ruling".into(), json!(parsed.ruling));
    result_fields.insert("superseded_count".into(), json!(superseded_count));

    Ok(ExecutionOutput { result_fields })
}
