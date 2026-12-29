use std::collections::{BTreeMap, HashMap};

use serde::Deserialize;
use serde_json::{Map, Value, json};
use uuid::Uuid;
use visibooks_domain::business_context::{
    self as domain, AnswerSource, BusinessContextError, BusinessContextStatus, ContextResource,
    GET_CONTEXT_DEFAULT_LIMIT, GET_CONTEXT_MAX_LIMIT, LIST_DEFAULT_LIMIT, LIST_MAX_LIMIT, MemoryScope,
};
use visibooks_domain::playbook::{
    self as domain_playbook, AUTOMATION_POLICY_SETTING_KEYS, DEFAULT_HISTORY_LIMIT, MAX_HISTORY_LIMIT,
    PendingProposedRuling, PlaybookAutomationPolicyInput, PlaybookHistoryEventInput, PlaybookRuleInput,
    PlaybookRulingInput, PlaybookSegmentLabel, PlaybookSourceRef,
};
use visibooks_domain::proposal::ProposalKind;
use visibooks_domain::rule::{self as domain_rule, ApprovedRowForRule, SOURCE_OWNER_ANSWER_ALWAYS};
use visibooks_domain::segment::LineSegmentAssignment;
use visibooks_store::business_contexts::{
    self, BusinessContextRow, GetContextFilter, NewAnsweredContext, NewPendingContext,
};
use visibooks_store::{access, bank_transactions, events, proposals, rules, settings};

use super::rule as rule_cmd;
use super::{CommandError, Cx, parse};
use crate::Actor;

pub async fn run(cx: &mut Cx<'_>, name: &str, input: Value) -> Result<Value, CommandError> {
    match name {
        "business_context.ask" => ask(cx, parse(input)?).await,
        "business_context.record_decision" => record_decision(cx, parse(input)?).await,
        "business_context.answer" => answer(cx, parse(input)?).await,
        "business_context.dismiss" => dismiss(cx, parse(input)?).await,
        "business_context.create" => create(cx, parse(input)?).await,
        "business_context.list" => list(cx, parse(input)?).await,
        "business_context.get_context" => get_context(cx, parse(input)?).await,
        "business_context.playbook" => playbook(cx, parse(input)?).await,
        _ => Err(CommandError::Unknown(name.to_owned())),
    }
}

fn domain_err(e: BusinessContextError) -> CommandError {
    CommandError::refused(e.code(), e.to_string())
}

fn require_person_id(actor: &Actor, command: &'static str) -> Result<Uuid, CommandError> {
    match actor {
        Actor::Person { person_id } => Ok(*person_id),
        Actor::Agent { .. } | Actor::System => Err(CommandError::PersonOnly(command)),
    }
}

fn actor_ids(actor: &Actor) -> (Option<Uuid>, Option<Uuid>) {
    match actor {
        Actor::Agent { key_id, .. } => (Some(*key_id), None),
        Actor::Person { person_id } => (None, Some(*person_id)),
        Actor::System => (None, None),
    }
}

fn serialize_context(row: &BusinessContextRow) -> Value {
    json!({
        "id": row.id,
        "context_id": row.id,
        "company_id": row.company_id,
        "context_key": row.context_key,
        "title": row.title,
        "question": row.question,
        "why_it_matters": row.why_it_matters,
        "options": row.options,
        "resources": row.resources,
        "answer": row.answer,
        "status": row.status,
        "memory_scope": row.memory_scope,
        "answer_source": row.answer_source,
        "source_note": row.source_note,
        "agent_key_id": row.agent_key_id,
        "api_key_name": row.agent_key_name,
        "asked_by_person_id": row.asked_by_person_id,
        "asked_by_person_name": row.asked_by_person_name,
        "answered_by_id": row.answered_by,
        "answered_by": row.answered_by_name,
        "answered_at": row.answered_at,
        "dismissed_by_id": row.dismissed_by,
        "dismissed_by": row.dismissed_by_name,
        "dismissed_at": row.dismissed_at,
        "created_at": row.created_at,
        "updated_at": row.updated_at,
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AskInput {
    context_key: String,
    #[serde(default)]
    title: Option<String>,
    question: String,
    #[serde(default)]
    why_it_matters: Option<String>,
    #[serde(default)]
    options: Vec<String>,
    #[serde(default)]
    resources: Vec<ContextResource>,
}

async fn ask(cx: &mut Cx<'_>, input: AskInput) -> Result<Value, CommandError> {
    let why_it_matters = domain::validate_why_it_matters(input.why_it_matters.as_deref(), true)
        .map_err(domain_err)?
        .expect("required why_it_matters is non-empty");
    let context_key = domain::validate_context_key(&input.context_key).map_err(domain_err)?;
    let title = domain::validate_title(input.title.as_deref()).map_err(domain_err)?;
    let question = domain::validate_question(&input.question).map_err(domain_err)?;
    let options = domain::validate_options(&input.options).map_err(domain_err)?;
    let resources = domain::validate_resources(&input.resources).map_err(domain_err)?;

    let (agent_key_id, asked_by_person_id) = actor_ids(cx.actor);

    if let Some(existing) = business_contexts::find_pending_by_key(&mut cx.tx, &context_key).await? {
        cx.emit(
            "agent.owner_question_deduplicated",
            Some(existing.id),
            json!({
                "business_context_id": existing.id,
                "context_key": existing.context_key,
                "api_key_id": agent_key_id,
            }),
        )
        .await?;
        return Ok(json!({
            "context_id": existing.id,
            "status": existing.status,
            "created": false,
            "deduplicated": true,
            "context": serialize_context(&existing),
            "message": "This question is already waiting for the owner.",
        }));
    }

    if let Some(remembered) = business_contexts::find_answered_entity_by_key(&mut cx.tx, &context_key).await? {
        cx.emit(
            "agent.owner_question_reused",
            Some(remembered.id),
            json!({
                "business_context_id": remembered.id,
                "context_key": remembered.context_key,
                "api_key_id": agent_key_id,
            }),
        )
        .await?;
        return Ok(json!({
            "context_id": remembered.id,
            "status": remembered.status,
            "created": false,
            "reused": true,
            "context": serialize_context(&remembered),
            "message": "The owner already answered this question. Reuse the remembered context instead of asking again.",
        }));
    }

    let options_json = serde_json::to_value(&options).map_err(|e| CommandError::Internal(e.into()))?;
    let resources_json = serde_json::to_value(&resources).map_err(|e| CommandError::Internal(e.into()))?;

    let inserted = business_contexts::insert_pending_if_absent(
        &mut cx.tx,
        NewPendingContext {
            company_id: cx.company_id,
            agent_key_id,
            asked_by_person_id,
            context_key: &context_key,
            title: title.as_deref(),
            question: &question,
            why_it_matters: &why_it_matters,
            options: &options_json,
            resources: &resources_json,
            at: cx.now,
        },
    )
    .await?;

    let Some(created) = inserted else {
        let existing = business_contexts::find_pending_by_key(&mut cx.tx, &context_key)
            .await?
            .ok_or_else(|| {
                CommandError::Internal(anyhow::anyhow!(
                    "pending business_context disappeared after unique conflict for key '{context_key}'"
                ))
            })?;
        cx.emit(
            "agent.owner_question_deduplicated",
            Some(existing.id),
            json!({
                "business_context_id": existing.id,
                "context_key": existing.context_key,
                "api_key_id": agent_key_id,
            }),
        )
        .await?;
        return Ok(json!({
            "context_id": existing.id,
            "status": existing.status,
            "created": false,
            "deduplicated": true,
            "context": serialize_context(&existing),
            "message": "This question is already waiting for the owner.",
        }));
    };

    cx.emit(
        "agent.owner_question_asked",
        Some(created.id),
        json!({
            "business_context_id": created.id,
            "context_key": created.context_key,
            "title": created.title,
            "question": created.question,
            "why_it_matters": created.why_it_matters,
            "api_key_id": created.agent_key_id,
        }),
    )
    .await?;

    Ok(json!({
        "context_id": created.id,
        "status": created.status,
        "created": true,
        "context": serialize_context(&created),
        "message": "Question queued for the owner in VisiBooks Review. Check get_business_context with this context_key for the answer.",
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RecordDecisionInput {
    context_key: String,
    #[serde(default)]
    title: Option<String>,
    question: String,
    #[serde(default)]
    answer: Option<String>,
    #[serde(default)]
    memory_scope: Option<String>,
    #[serde(default)]
    why_it_matters: Option<String>,
    #[serde(default)]
    source_note: Option<String>,
    #[serde(default)]
    resources: Vec<ContextResource>,
}

async fn record_decision(cx: &mut Cx<'_>, input: RecordDecisionInput) -> Result<Value, CommandError> {
    let memory_scope =
        domain::parse_memory_scope(input.memory_scope.as_deref(), MemoryScope::Entity).map_err(domain_err)?;
    let source_note = domain::validate_source_note(input.source_note.as_deref(), true)
        .map_err(domain_err)?
        .expect("required source_note is non-empty");
    let answer = domain::validate_answer(input.answer.as_deref().unwrap_or("")).map_err(domain_err)?;
    let context_key = domain::validate_context_key(&input.context_key).map_err(domain_err)?;
    let title = domain::validate_title(input.title.as_deref()).map_err(domain_err)?;
    let question = domain::validate_question(&input.question).map_err(domain_err)?;
    let why_it_matters = domain::validate_why_it_matters(input.why_it_matters.as_deref(), false).map_err(domain_err)?;
    let resources = domain::validate_resources(&input.resources).map_err(domain_err)?;

    let (agent_key_id, asked_by_person_id) = actor_ids(cx.actor);
    let options_json = json!([]);
    let resources_json = serde_json::to_value(&resources).map_err(|e| CommandError::Internal(e.into()))?;

    let (created, superseded_count) = business_contexts::create_answered(
        &mut cx.tx,
        NewAnsweredContext {
            company_id: cx.company_id,
            agent_key_id,
            asked_by_person_id,
            context_key: &context_key,
            title: title.as_deref(),
            question: &question,
            why_it_matters: why_it_matters.as_deref(),
            options: &options_json,
            resources: &resources_json,
            answer: &answer,
            memory_scope,
            answer_source: AnswerSource::AgentReported,
            source_note: Some(&source_note),
            answered_by: None,
            at: cx.now,
        },
    )
    .await?;

    cx.emit(
        "agent.owner_decision_recorded",
        Some(created.id),
        json!({
            "business_context_id": created.id,
            "context_key": created.context_key,
            "memory_scope": created.memory_scope,
            "answer_source": created.answer_source,
            "superseded_count": superseded_count,
            "api_key_id": created.agent_key_id,
        }),
    )
    .await?;

    Ok(json!({
        "context": serialize_context(&created),
        "superseded_count": superseded_count,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AnswerInput {
    id: Uuid,
    #[serde(default)]
    answer: Option<String>,
    #[serde(default)]
    memory_scope: Option<String>,
    #[serde(default)]
    always_do_this: bool,
    #[serde(default)]
    rule: Option<rule_cmd::AlwaysRuleOverride>,
}

struct ProposalItemMeta {
    account_id: Option<Uuid>,
    contact_id: Option<Uuid>,
    segments: Vec<LineSegmentAssignment>,
}

/// Inspects a business_context row's `resources` array for referenced bank
/// transactions and/or a categorization proposal so `business_context.answer`
/// with `always_do_this: true` derives patterns, accounts, segments, and amount
/// ranges via the exact same path as `proposal.approve`.
async fn prepare_always_rule_for_answer(
    cx: &mut Cx<'_>,
    resources: &Value,
    override_opt: Option<&rule_cmd::AlwaysRuleOverride>,
) -> Result<(rule_cmd::PreparedAlwaysRule, Option<Uuid>, Vec<Uuid>), CommandError> {
    let mut txn_ids: Vec<Uuid> = Vec::new();
    let mut proposal_id: Option<Uuid> = None;
    let mut item_meta: HashMap<Uuid, ProposalItemMeta> = HashMap::new();

    if let Some(arr) = resources.as_array() {
        for item in arr {
            let rtype = item.get("type").and_then(Value::as_str).unwrap_or("");
            let id_uuid = item
                .get("id")
                .and_then(Value::as_str)
                .and_then(|s| Uuid::parse_str(s).ok());
            let Some(uid) = id_uuid else {
                continue;
            };
            match rtype {
                "transaction" | "bank_transaction" | "imported_transaction" => {
                    if !txn_ids.contains(&uid) {
                        txn_ids.push(uid);
                    }
                }
                "proposal" => {
                    if proposal_id.is_none()
                        && let Some(prop) = proposals::get(&mut cx.tx, uid).await?
                        && prop.kind == ProposalKind::Categorization.as_str()
                    {
                        proposal_id = Some(prop.id);
                        if let Some(items) = prop.payload.get("items").and_then(Value::as_array) {
                            for pi in items {
                                if let Some(tid) = pi
                                    .get("transaction_id")
                                    .and_then(Value::as_str)
                                    .and_then(|s| Uuid::parse_str(s).ok())
                                {
                                    if !txn_ids.contains(&tid) {
                                        txn_ids.push(tid);
                                    }
                                    let acct = pi
                                        .get("account_id")
                                        .and_then(Value::as_str)
                                        .and_then(|s| Uuid::parse_str(s).ok());
                                    let contact = pi
                                        .get("contact_id")
                                        .and_then(Value::as_str)
                                        .and_then(|s| Uuid::parse_str(s).ok());
                                    let segs: Vec<LineSegmentAssignment> = pi
                                        .get("segments")
                                        .cloned()
                                        .and_then(|v| serde_json::from_value(v).ok())
                                        .unwrap_or_default();
                                    item_meta.insert(
                                        tid,
                                        ProposalItemMeta {
                                            account_id: acct,
                                            contact_id: contact,
                                            segments: segs,
                                        },
                                    );
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }

    let mut loaded_txns = Vec::with_capacity(txn_ids.len());
    for tid in &txn_ids {
        if let Some(txn) = bank_transactions::get(&mut cx.tx, *tid).await? {
            loaded_txns.push(txn);
        }
    }
    let resolved_txn_ids: Vec<Uuid> = loaded_txns.iter().map(|t| t.id).collect();

    let empty_segs: Vec<LineSegmentAssignment> = Vec::new();
    let approved_rows: Vec<ApprovedRowForRule<'_>> = loaded_txns
        .iter()
        .map(|txn| {
            let (acct, contact, segs) = item_meta
                .get(&txn.id)
                .map(|m| (m.account_id, m.contact_id, m.segments.as_slice()))
                .unwrap_or((None, txn.contact_id, empty_segs.as_slice()));
            ApprovedRowForRule {
                description: txn.description.as_deref(),
                amount_cents: txn.amount_cents,
                feed_account_id: txn.feed_account_id,
                account_id: acct,
                contact_id: contact,
                segments: segs,
            }
        })
        .collect();

    let derived = domain_rule::derive_rule_from_approved_rows(&approved_rows)
        .map_err(|e| CommandError::refused(e.code(), e.to_string()))?;

    let prepared = rule_cmd::prepare_always_rule_in_tx(cx, &derived, override_opt).await?;
    Ok((prepared, proposal_id, resolved_txn_ids))
}

async fn answer(cx: &mut Cx<'_>, input: AnswerInput) -> Result<Value, CommandError> {
    let person_id = require_person_id(cx.actor, "business_context.answer")?;
    let answer = domain::validate_answer(input.answer.as_deref().unwrap_or("")).map_err(domain_err)?;
    let memory_scope =
        domain::parse_memory_scope(input.memory_scope.as_deref(), MemoryScope::Once).map_err(domain_err)?;

    let row = business_contexts::get_for_update(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("business_context"))?;
    domain::ensure_pending(row.status).map_err(domain_err)?;

    // Validate and conflict-check any requested rule BEFORE answering so a
    // rule conflict rolls back cleanly and keeps the question pending.
    let wants_rule = input.always_do_this || input.rule.is_some();
    let prepared_rule = if wants_rule {
        Some(prepare_always_rule_for_answer(cx, &row.resources, input.rule.as_ref()).await?)
    } else {
        None
    };

    let (updated, superseded_count) = business_contexts::answer_pending(
        &mut cx.tx,
        row.id,
        &row.context_key,
        &answer,
        memory_scope,
        AnswerSource::OwnerReview,
        person_id,
        cx.now,
    )
    .await?
    .ok_or_else(|| CommandError::refused("business_context_not_pending", "business context is no longer pending"))?;

    let always_rule_outcome = if let Some((prep, linked_proposal_id, txn_ids)) = prepared_rule {
        let answerer_name = access::get_person(&mut cx.tx, person_id).await?.map(|p| {
            let n = p.name.trim();
            if n.is_empty() { p.email } else { n.to_owned() }
        });
        let rule_evidence = json!({
            "origin": "business_context_answer",
            "business_context_id": updated.id,
            "context_key": updated.context_key,
            "answered_by": person_id,
            "answered_by_name": answerer_name,
            "proposal_id": linked_proposal_id,
            "transaction_ids": txn_ids,
        });
        Some(rule_cmd::commit_always_rule_in_tx(cx, prep, SOURCE_OWNER_ANSWER_ALWAYS, person_id, &rule_evidence).await?)
    } else {
        None
    };

    let mut event_payload = json!({
        "business_context_id": updated.id,
        "context_key": updated.context_key,
        "memory_scope": updated.memory_scope,
        "answer_source": updated.answer_source,
        "superseded_count": superseded_count,
        "api_key_id": updated.agent_key_id,
    });
    if let Some(ref ar) = always_rule_outcome
        && let Some(obj) = event_payload.as_object_mut()
    {
        obj.insert("rule_id".into(), json!(ar.rule.id));
        obj.insert("rule_version_id".into(), json!(ar.version.id));
        obj.insert("rule_version".into(), json!(ar.version.version_number));
        obj.insert("rule_action_taken".into(), json!(ar.action_taken));
    }

    cx.emit("agent.owner_question_answered", Some(updated.id), event_payload)
        .await?;

    let mut resp = Map::new();
    resp.insert("context".into(), serialize_context(&updated));
    resp.insert("superseded_count".into(), json!(superseded_count));
    if let Some(ar) = always_rule_outcome {
        let match_preview = rule_cmd::preview_always_rule_historical_matches(cx, &ar.rule.to_definition()).await?;
        resp.insert("rule".into(), json!(ar.rule));
        resp.insert("rule_version".into(), json!(ar.version));
        resp.insert("rule_action_taken".into(), json!(ar.action_taken));
        resp.insert("rule_match_preview".into(), match_preview);
    }
    Ok(Value::Object(resp))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DismissInput {
    id: Uuid,
}

async fn dismiss(cx: &mut Cx<'_>, input: DismissInput) -> Result<Value, CommandError> {
    let person_id = require_person_id(cx.actor, "business_context.dismiss")?;

    let row = business_contexts::get_for_update(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("business_context"))?;
    domain::ensure_pending(row.status).map_err(domain_err)?;

    let updated = business_contexts::dismiss_pending(&mut cx.tx, row.id, person_id, cx.now)
        .await?
        .ok_or_else(|| {
            CommandError::refused("business_context_not_pending", "business context is no longer pending")
        })?;

    cx.emit(
        "agent.owner_question_dismissed",
        Some(updated.id),
        json!({
            "business_context_id": updated.id,
            "context_key": updated.context_key,
            "api_key_id": updated.agent_key_id,
        }),
    )
    .await?;

    Ok(json!({ "context": serialize_context(&updated) }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateInput {
    context_key: String,
    #[serde(default)]
    title: Option<String>,
    question: String,
    #[serde(default)]
    answer: Option<String>,
    #[serde(default)]
    memory_scope: Option<String>,
    #[serde(default)]
    why_it_matters: Option<String>,
    #[serde(default)]
    source_note: Option<String>,
    #[serde(default)]
    client: Option<String>,
    #[serde(default)]
    resources: Vec<ContextResource>,
}

async fn create(cx: &mut Cx<'_>, input: CreateInput) -> Result<Value, CommandError> {
    let person_id = require_person_id(cx.actor, "business_context.create")?;
    let answer = domain::validate_answer(input.answer.as_deref().unwrap_or("")).map_err(domain_err)?;
    let memory_scope =
        domain::parse_memory_scope(input.memory_scope.as_deref(), MemoryScope::Entity).map_err(domain_err)?;
    let context_key = domain::validate_context_key(&input.context_key).map_err(domain_err)?;
    let title = domain::validate_title(input.title.as_deref()).map_err(domain_err)?;
    let question = domain::validate_question(&input.question).map_err(domain_err)?;
    let why_it_matters = domain::validate_why_it_matters(input.why_it_matters.as_deref(), false).map_err(domain_err)?;
    let client = domain::validate_client(input.client.as_deref()).map_err(domain_err)?;
    let explicit_note = domain::validate_source_note(input.source_note.as_deref(), false).map_err(domain_err)?;
    let resources = domain::validate_resources(&input.resources).map_err(domain_err)?;

    let source_note = match explicit_note {
        Some(note) => note,
        None => {
            let person = access::get_person(&mut cx.tx, person_id).await?;
            let person_label = person
                .as_ref()
                .map(|p| {
                    let name = p.name.trim();
                    if name.is_empty() { p.email.trim() } else { name }
                })
                .unwrap_or("owner");
            domain::default_person_source_note(person_label, &client)
        }
    };

    let options_json = json!([]);
    let resources_json = serde_json::to_value(&resources).map_err(|e| CommandError::Internal(e.into()))?;

    let (created, superseded_count) = business_contexts::create_answered(
        &mut cx.tx,
        NewAnsweredContext {
            company_id: cx.company_id,
            agent_key_id: None,
            asked_by_person_id: Some(person_id),
            context_key: &context_key,
            title: title.as_deref(),
            question: &question,
            why_it_matters: why_it_matters.as_deref(),
            options: &options_json,
            resources: &resources_json,
            answer: &answer,
            memory_scope,
            answer_source: AnswerSource::OwnerReview,
            source_note: Some(&source_note),
            answered_by: Some(person_id),
            at: cx.now,
        },
    )
    .await?;

    cx.emit(
        "agent.owner_question_answered",
        Some(created.id),
        json!({
            "business_context_id": created.id,
            "context_key": created.context_key,
            "memory_scope": created.memory_scope,
            "answer_source": created.answer_source,
            "client": client,
            "superseded_count": superseded_count,
        }),
    )
    .await?;

    Ok(json!({
        "context": serialize_context(&created),
        "superseded_count": superseded_count,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListInput {
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    limit: Option<i64>,
}

async fn list(cx: &mut Cx<'_>, input: ListInput) -> Result<Value, CommandError> {
    let status = domain::parse_optional_status(input.status.as_deref()).map_err(domain_err)?;
    let limit = match input.limit {
        Some(n) if n < 1 => return Err(CommandError::Invalid("limit must be >= 1".into())),
        Some(n) => n.min(LIST_MAX_LIMIT),
        None => LIST_DEFAULT_LIMIT,
    };
    let rows = business_contexts::list(&mut cx.tx, status, limit).await?;
    let contexts: Vec<Value> = rows.iter().map(serialize_context).collect();
    Ok(json!({ "contexts": contexts }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GetContextInput {
    #[serde(default)]
    context_key: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    q: Option<String>,
    #[serde(default)]
    limit: Option<i64>,
}

async fn get_context(cx: &mut Cx<'_>, input: GetContextInput) -> Result<Value, CommandError> {
    let context_key = input
        .context_key
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());

    let status = if context_key.is_some() {
        None
    } else {
        domain::parse_optional_status(input.status.as_deref()).map_err(domain_err)?
    };

    let q_like = input
        .q
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(domain::escape_like_pattern);

    let limit = match input.limit {
        Some(n) if n < 1 => return Err(CommandError::Invalid("limit must be >= 1".into())),
        Some(n) => n.min(GET_CONTEXT_MAX_LIMIT),
        None => GET_CONTEXT_DEFAULT_LIMIT,
    };

    let rows = business_contexts::get_context(
        &mut cx.tx,
        GetContextFilter {
            context_key: context_key.as_deref(),
            status,
            q_like: q_like.as_deref(),
            limit,
        },
    )
    .await?;

    let contexts: Vec<Value> = rows.iter().map(serialize_context).collect();
    Ok(json!({ "contexts": contexts }))
}

// ── business_context.playbook (#277) ──────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PlaybookInput {
    #[serde(default)]
    topic: Option<String>,
    #[serde(default = "default_true")]
    include_history: bool,
    #[serde(default)]
    history_limit: Option<usize>,
}

fn default_true() -> bool {
    true
}

fn uuid_from_json_field(val: &Value, field: &str) -> Option<Uuid> {
    val.get(field)
        .and_then(Value::as_str)
        .and_then(|s| Uuid::parse_str(s).ok())
}

fn uuid_from_resource(resources: &Value, expected_type: &str) -> Option<Uuid> {
    resources.as_array()?.iter().find_map(|item| {
        if item.get("type").and_then(Value::as_str) == Some(expected_type) {
            item.get("id")
                .and_then(Value::as_str)
                .and_then(|s| Uuid::parse_str(s).ok())
        } else {
            None
        }
    })
}

async fn playbook(cx: &mut Cx<'_>, input: PlaybookInput) -> Result<Value, CommandError> {
    let history_limit = match input.history_limit {
        Some(0) => return Err(CommandError::Invalid("history_limit must be >= 1".into())),
        Some(n) => n.min(MAX_HISTORY_LIMIT),
        None => DEFAULT_HISTORY_LIMIT,
    };

    // 1. Active categorization rules + full rule-version history.
    let active_rules = rules::list_active_oldest_first(&mut cx.tx).await?;
    let rule_inputs: Vec<PlaybookRuleInput> = active_rules
        .iter()
        .map(|r| PlaybookRuleInput {
            id: r.id,
            name: r.name.clone(),
            description_pattern: r.description_pattern.clone(),
            rule_action: r.rule_action,
            amount_match: r.amount_match,
            amount_value_cents: r.amount_value_cents,
            amount_max_cents: r.amount_max_cents,
            category_account_number: r.category_account_number.clone(),
            category_account_name: r.category_account_name.clone(),
            feed_account_name: r.feed_account_name.clone(),
            contact_name: r.contact_name.clone(),
            segments: r
                .segments
                .iter()
                .map(|s| PlaybookSegmentLabel {
                    segment_type_id: s.segment_type_id,
                    segment_type_name: s.segment_type_name.clone(),
                    segment_id: s.segment_id,
                    segment_name: s.segment_name.clone(),
                })
                .collect(),
            auto_apply: r.auto_apply,
            version_number: r.rule_version.unwrap_or(1),
            version_id: r.current_rule_version_id,
            definition_sha256: r.definition_sha256.clone(),
            rule_source: r.source.clone(),
            origin_proposal_id: uuid_from_json_field(&r.provenance, "proposal_id"),
            origin_business_context_id: uuid_from_json_field(&r.provenance, "business_context_id"),
            created_by: r.created_by,
            created_by_name: r.created_by_name.clone(),
            updated_at: r.updated_at,
        })
        .collect();

    let mut history_events: Vec<PlaybookHistoryEventInput> = Vec::new();

    let all_rule_versions = rules::list_all_versions_oldest_first(&mut cx.tx).await?;
    for v in all_rule_versions {
        let is_active_snap = v.snapshot.get("active").and_then(Value::as_bool).unwrap_or(true);
        let snap_name = v.snapshot.get("name").and_then(Value::as_str).unwrap_or(&v.rule_name);
        let verb = if v.version_number == 1 {
            "created"
        } else if !is_active_snap {
            "deactivated"
        } else {
            "updated"
        };
        history_events.push(PlaybookHistoryEventInput {
            at: v.created_at,
            sort_key: format!("rule:{}:{}", v.rule_id, v.id),
            summary: format!("Categorization rule \"{snap_name}\" v{} {verb}.", v.version_number),
            actor_id: v.created_by,
            actor_name: v.created_by_name.clone(),
            source: PlaybookSourceRef {
                kind: "categorization_rule".to_owned(),
                id: v.rule_id.to_string(),
                version: v.version_number.max(0) as u64,
                version_id: Some(v.id),
                definition_sha256: Some(v.definition_sha256),
                context_key: None,
                setting: None,
                event_id: None,
                rule_source: Some(v.source),
                answer_source: None,
                origin_proposal_id: uuid_from_json_field(&v.evidence, "proposal_id"),
                origin_business_context_id: uuid_from_json_field(&v.evidence, "business_context_id"),
                decided_by: v.created_by,
                decided_by_name: v.created_by_name,
                updated_at: Some(v.created_at),
            },
        });
    }

    // 2. Owner rulings (entity-scope answered + superseded) with per-key versions.
    let all_entity_rulings = business_contexts::list_entity_rulings_history(&mut cx.tx).await?;
    let mut version_by_key: BTreeMap<String, u64> = BTreeMap::new();
    let mut active_rulings: Vec<PlaybookRulingInput> = Vec::new();

    for row in all_entity_rulings {
        let ver = {
            let entry = version_by_key.entry(row.context_key.clone()).or_insert(0);
            *entry += 1;
            *entry
        };
        let answer_text = row.answer.clone().unwrap_or_default();
        let decided_at = row.answered_at.unwrap_or(row.created_at);
        let origin_proposal_id = uuid_from_resource(&row.resources, "proposal");
        let origin_business_context_id = uuid_from_resource(&row.resources, "business_context");

        let verb = if ver == 1 { "recorded" } else { "updated" };
        let summary_title = row.title.as_deref().unwrap_or(&row.context_key);
        history_events.push(PlaybookHistoryEventInput {
            at: decided_at,
            sort_key: format!("bc:{}:{}", row.context_key, row.id),
            summary: format!("Owner ruling \"{summary_title}\" ({}) v{ver} {verb}.", row.context_key),
            actor_id: row.answered_by,
            actor_name: row.answered_by_name.clone(),
            source: PlaybookSourceRef {
                kind: "business_context".to_owned(),
                id: row.id.to_string(),
                version: ver,
                version_id: None,
                definition_sha256: None,
                context_key: Some(row.context_key.clone()),
                setting: None,
                event_id: None,
                rule_source: None,
                answer_source: row.answer_source,
                origin_proposal_id,
                origin_business_context_id,
                decided_by: row.answered_by,
                decided_by_name: row.answered_by_name.clone(),
                updated_at: Some(decided_at),
            },
        });

        if row.status == BusinessContextStatus::Answered {
            active_rulings.push(PlaybookRulingInput {
                id: row.id,
                context_key: row.context_key,
                title: row.title,
                question: row.question,
                answer: answer_text,
                version: ver,
                answer_source: row.answer_source,
                source_note: row.source_note,
                decided_by: row.answered_by,
                decided_by_name: row.answered_by_name,
                origin_proposal_id,
                origin_business_context_id,
                updated_at: decided_at,
            });
        }
    }

    // 3. Automation policies from company_settings + policy change events.
    let company_settings = settings::get_or_default(&mut cx.tx, cx.company_id).await?;
    let policy_events = events::list_by_kinds_oldest_first(
        &mut cx.tx,
        &["settings.updated", "agent.all_paused", "agent.all_resumed"],
    )
    .await?;

    let mut settings_version: u64 = 0;
    let mut latest_policy_event_id: Option<i64> = None;
    let mut latest_policy_updated_at = None;

    for ev in policy_events {
        let (matched_setting, summary) = match ev.kind.as_str() {
            "agent.all_paused" => (
                Some("agents_paused".to_owned()),
                "Automation policy updated: all agents paused.".to_owned(),
            ),
            "agent.all_resumed" => (
                Some("agents_paused".to_owned()),
                "Automation policy updated: agents resumed.".to_owned(),
            ),
            "settings.updated" => {
                let changed_keys: Vec<String> = ev
                    .payload
                    .get("changes")
                    .and_then(Value::as_object)
                    .map(|changes| {
                        changes
                            .keys()
                            .filter(|k| AUTOMATION_POLICY_SETTING_KEYS.contains(&k.as_str()))
                            .cloned()
                            .collect()
                    })
                    .unwrap_or_default();
                if changed_keys.is_empty() {
                    continue;
                }
                let mut sorted_keys = changed_keys;
                sorted_keys.sort();
                let joined = sorted_keys.join(", ");
                (
                    Some(joined.clone()),
                    format!("Automation policy settings updated: {joined}."),
                )
            }
            _ => continue,
        };

        settings_version += 1;
        latest_policy_event_id = Some(ev.id);
        latest_policy_updated_at = Some(ev.at);

        let actor_name = ev
            .actor_name
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| ev.actor_email.as_deref().filter(|s| !s.trim().is_empty()))
            .map(str::to_owned);

        history_events.push(PlaybookHistoryEventInput {
            at: ev.at,
            sort_key: format!("policy:{:020}", ev.id),
            summary,
            actor_id: ev.actor_id,
            actor_name: actor_name.clone(),
            source: PlaybookSourceRef {
                kind: "company_settings".to_owned(),
                id: cx.company_id.to_string(),
                version: settings_version,
                version_id: None,
                definition_sha256: None,
                context_key: None,
                setting: matched_setting,
                event_id: Some(ev.id),
                rule_source: None,
                answer_source: None,
                origin_proposal_id: None,
                origin_business_context_id: None,
                decided_by: ev.actor_id,
                decided_by_name: actor_name,
                updated_at: Some(ev.at),
            },
        });
    }

    let automation_policy = PlaybookAutomationPolicyInput {
        company_id: cx.company_id,
        settings_version,
        latest_policy_event_id,
        latest_policy_updated_at,
        autopilot_enabled: company_settings.autopilot_enabled,
        agents_paused: company_settings.agents_paused,
        agents_paused_by_name: company_settings.agents_paused_by_name,
        ai_enabled: company_settings.ai_enabled,
        ai_categorization_enabled: company_settings.ai_categorization_enabled,
        recurring_auto_post_enabled: company_settings.recurring_auto_post_enabled,
        transfer_match_window_days: company_settings.transfer_match_window_days,
        auto_send_on_post: company_settings.auto_send_on_post,
        segmentation_enabled: company_settings.segmentation_enabled,
        require_full_classification: company_settings.require_full_classification,
    };

    // 4. Pending proposed playbook rulings (awaiting person acceptance).
    let pending_rows = proposals::list_pending_by_kind(&mut cx.tx, ProposalKind::PlaybookRuling.as_str(), 100).await?;
    let pending_proposed_rulings: Vec<PendingProposedRuling> = pending_rows
        .into_iter()
        .filter_map(|p| {
            let context_key = p.payload.get("context_key")?.as_str()?.to_owned();
            let ruling = p.payload.get("ruling")?.as_str()?.to_owned();
            let title = p.payload.get("title").and_then(Value::as_str).map(str::to_owned);
            let source_business_context_id = uuid_from_json_field(&p.payload, "business_context_id");
            let (topic, _) = domain_playbook::topic_for_context_key(&context_key);
            Some(PendingProposedRuling {
                proposal_id: p.id,
                context_key,
                topic,
                title,
                ruling,
                source_business_context_id,
                proposed_by: p.proposed_by,
                proposed_by_name: p.proposed_by_name,
                created_at: p.created_at,
            })
        })
        .collect();

    let doc = domain_playbook::assemble_playbook(
        &rule_inputs,
        &active_rulings,
        &automation_policy,
        history_events,
        pending_proposed_rulings,
        domain_playbook::PlaybookOptions {
            topic_filter: input.topic.as_deref(),
            include_history: input.include_history,
            history_limit,
        },
    );

    serde_json::to_value(doc).map_err(|e| CommandError::Internal(e.into()))
}
