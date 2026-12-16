use serde::Deserialize;
use serde_json::{Map, Value, json};
use uuid::Uuid;
use visibooks_domain::mutation_policy;
use visibooks_domain::proposal::{self, ProposalError, ProposalKind, ProposalStatus};
use visibooks_store::events::ActorKind;
use visibooks_store::mutation_decisions::{self, NewMutationDecision};
use visibooks_store::proposals::{self, AgentProposalRow, NewProposal};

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

/// Output produced by a kind-specific executor on success.
struct ExecutionOutput {
    /// Kind-specific fields merged into `agent_proposals.result` and the
    /// `proposal.approved` event payload (e.g. `journal_entry_id`).
    result_fields: Map<String, Value>,
}

/// Computes and validates the stored preview for one proposal kind by running
/// the target command in preview mode (inside a rolled-back savepoint).
///
/// New kinds (e.g. issue #37 reversals and closing entries) add one arm here.
async fn preview_for_kind(cx: &mut Cx<'_>, kind: ProposalKind, payload: Value) -> Result<Value, CommandError> {
    match kind {
        ProposalKind::JournalEntry => preview_journal_entry(cx, payload).await,
    }
}

/// Executes the stored payload for one proposal kind under the caller's lock
/// and savepoint as the approving person.
///
/// New kinds (e.g. issue #37 reversals and closing entries) add one arm here.
async fn execute_for_kind(
    cx: &mut Cx<'_>,
    kind: ProposalKind,
    payload: Value,
) -> Result<ExecutionOutput, CommandError> {
    match kind {
        ProposalKind::JournalEntry => execute_journal_entry(cx, payload).await,
    }
}

async fn preview_journal_entry(cx: &mut Cx<'_>, payload: Value) -> Result<Value, CommandError> {
    cx.run_subcommand("journal.create", payload).await
}

async fn execute_journal_entry(cx: &mut Cx<'_>, payload: Value) -> Result<ExecutionOutput, CommandError> {
    let created = cx.run_subcommand("journal.create", payload).await?;
    let entry_id_str = created
        .pointer("/journal_entry/id")
        .and_then(Value::as_str)
        .ok_or_else(|| CommandError::Internal(anyhow::anyhow!("journal.create returned no id")))?;
    let entry_id: Uuid = entry_id_str
        .parse()
        .map_err(|e| CommandError::Internal(anyhow::anyhow!("invalid journal entry id: {e}")))?;

    let _posted = cx.run_subcommand("journal.post", json!({ "id": entry_id })).await?;

    let mut result_fields = Map::new();
    result_fields.insert("journal_entry_id".into(), json!(entry_id));
    Ok(ExecutionOutput { result_fields })
}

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

    let kind = input.kind;
    let payload = input.payload;
    let preview_payload = payload.clone();
    let preview = cx
        .in_preview_savepoint("proposal_preview", move |cx| {
            Box::pin(preview_for_kind(cx, kind, preview_payload))
        })
        .await?;

    let payload_sha256 = proposal::payload_sha256(&payload);
    let proposed_by = match cx.actor {
        Actor::Agent { key_id, .. } => Some(*key_id),
        Actor::Person { .. } | Actor::System => None,
    };

    let created = proposals::create(
        &mut cx.tx,
        NewProposal {
            company_id: cx.company_id,
            kind: kind.as_str(),
            title: title.as_deref(),
            rationale: &rationale,
            payload: &payload,
            preview: &preview,
            proposed_by,
            at: cx.now,
        },
    )
    .await?;

    cx.emit(
        "proposal.created",
        Some(created.id),
        json!({
            "proposal_id": created.id,
            "kind": created.kind,
            "title": created.title,
            "status": created.status,
            "proposed_by": created.proposed_by,
            "payload_sha256": payload_sha256,
        }),
    )
    .await?;

    Ok(json!({
        "proposal": serialize_proposal(&created),
        "message": "Proposal queued for human review — it will post only when approved.",
    }))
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
}

async fn approve(cx: &mut Cx<'_>, input: ApproveInput) -> Result<Value, CommandError> {
    let reviewer_id = require_person_id(cx.actor, "proposal.approve")?;

    let row = proposals::get_for_update(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("proposal"))?;
    proposal::ensure_pending(row.status).map_err(proposal_err)?;

    let kind = ProposalKind::parse(&row.kind)
        .ok_or_else(|| proposal_err(ProposalError::UnsupportedKind { kind: row.kind.clone() }))?;

    let payload_sha256 = proposal::payload_sha256(&row.payload);
    let decision = mutation_policy::evaluate_agent_approval(kind.as_str(), true, Some(row.id));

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
            at: cx.now,
        },
    )
    .await?;

    let prev_decision_id = cx.mutation_decision_id.replace(recorded_decision.id);

    let stored_payload = row.payload.clone();
    let exec_res = cx
        .in_savepoint("proposal_execute", move |cx| {
            Box::pin(execute_for_kind(cx, kind, stored_payload))
        })
        .await;

    let response = match exec_res {
        Ok(output) => {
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

            Ok(json!({ "proposal": serialize_proposal(&updated) }))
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
