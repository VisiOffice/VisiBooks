use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;
use visibooks_domain::business_context::{
    self as domain, AnswerSource, BusinessContextError, ContextResource, GET_CONTEXT_DEFAULT_LIMIT,
    GET_CONTEXT_MAX_LIMIT, LIST_DEFAULT_LIMIT, LIST_MAX_LIMIT, MemoryScope,
};
use visibooks_store::access;
use visibooks_store::business_contexts::{
    self, BusinessContextRow, GetContextFilter, NewAnsweredContext, NewPendingContext,
};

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

    cx.emit(
        "agent.owner_question_answered",
        Some(updated.id),
        json!({
            "business_context_id": updated.id,
            "context_key": updated.context_key,
            "memory_scope": updated.memory_scope,
            "answer_source": updated.answer_source,
            "superseded_count": superseded_count,
            "api_key_id": updated.agent_key_id,
        }),
    )
    .await?;

    Ok(json!({
        "context": serialize_context(&updated),
        "superseded_count": superseded_count,
    }))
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
