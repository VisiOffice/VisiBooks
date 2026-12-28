use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;
use visibooks_domain::agent_session::{self, AgentSessionError, SessionStatus};
use visibooks_store::agent_runs;
use visibooks_store::agent_sessions::{self, AgentSessionFilter, AgentSessionRow, NewAgentSession, UpdateAgentSession};
use visibooks_store::events::ActorKind;

use super::{CommandError, Cx, parse};
use crate::Actor;

pub async fn run(cx: &mut Cx<'_>, name: &str, input: Value) -> Result<Value, CommandError> {
    match name {
        "agent_session.open" => open(cx, parse(input)?).await,
        "agent_session.checkpoint" => checkpoint(cx, parse(input)?).await,
        "agent_session.list" => list(cx, parse(input)?).await,
        "agent_session.get" => get(cx, parse(input)?).await,
        _ => Err(CommandError::Unknown(name.to_owned())),
    }
}

fn session_err(e: AgentSessionError) -> CommandError {
    CommandError::refused(e.code(), e.to_string())
}

fn deserialize_patch<'de, T, D>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    T: Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    Ok(Some(Option::deserialize(deserializer)?))
}

fn serialize_session(row: &AgentSessionRow) -> Value {
    json!({
        "id": row.id,
        "company_id": row.company_id,
        "person_id": row.person_id,
        "user": row.person_name,
        "agent": row.agent,
        "client": row.client,
        "status": row.status,
        "external_session_id": row.external_session_id,
        "started_at": row.started_at,
        "ended_at": row.ended_at,
        "summary": row.summary,
        "index_line": agent_session::index_line(row.summary.as_deref()),
        "decisions": row.decisions,
        "open_items": row.open_items,
        "change_summary": row.change_summary,
        "turns": row.turns,
        "tool_calls": row.tool_calls,
        "created_at": row.created_at,
        "updated_at": row.updated_at,
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OpenInput {
    agent: Option<String>,
    client: Option<String>,
    external_session_id: Option<String>,
    started_at: Option<String>,
}

async fn open(cx: &mut Cx<'_>, input: OpenInput) -> Result<Value, CommandError> {
    let agent = agent_session::parse_agent_or_default(input.agent.as_deref()).map_err(session_err)?;
    let client = agent_session::parse_client_or_default(input.client.as_deref()).map_err(session_err)?;
    let external_session_id =
        agent_session::normalize_external_session_id(input.external_session_id.as_deref()).map_err(session_err)?;
    let started_at = match input.started_at.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        None => cx.now,
        Some(raw) => agent_session::parse_timestamp("started_at", raw).map_err(CommandError::Invalid)?,
    };
    let person_id = match cx.actor {
        Actor::Person { person_id } => Some(*person_id),
        Actor::Agent { .. } | Actor::System => None,
    };

    let created = agent_sessions::create(
        &mut cx.tx,
        NewAgentSession {
            company_id: cx.company_id,
            person_id,
            agent,
            client,
            external_session_id: external_session_id.as_deref(),
            started_at,
            at: cx.now,
        },
    )
    .await?;

    if let Actor::Agent { key_id, .. } = cx.actor {
        agent_runs::ensure_session_run(
            &mut cx.tx,
            cx.company_id,
            created.id,
            ActorKind::Agent,
            Some(*key_id),
            cx.now,
        )
        .await?;
        if cx.run_id.is_none() {
            cx.run_id = Some(created.id);
        }
    }

    cx.emit(
        "agent_session.opened",
        Some(created.id),
        json!({
            "agent": created.agent,
            "client": created.client,
            "external_session_id": created.external_session_id,
            "started_at": created.started_at,
        }),
    )
    .await?;

    Ok(json!({ "session": serialize_session(&created) }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CheckpointInput {
    id: Uuid,
    #[serde(default, deserialize_with = "deserialize_patch")]
    summary: Option<Option<String>>,
    decisions: Option<Vec<String>>,
    open_items: Option<Vec<String>>,
    change_summary: Option<Value>,
    turns: Option<i32>,
    tool_calls: Option<i32>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    external_session_id: Option<Option<String>>,
    ended: Option<bool>,
}

async fn checkpoint(cx: &mut Cx<'_>, input: CheckpointInput) -> Result<Value, CommandError> {
    let existing = agent_sessions::get_for_update(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("agent_session"))?;

    let summary = match input.summary {
        None => existing.summary.clone(),
        Some(None) => None,
        Some(Some(raw)) => Some(agent_session::validate_summary(&raw).map_err(session_err)?),
    };
    let decisions = match input.decisions {
        None => existing.decisions.clone(),
        Some(items) => agent_session::validate_decisions(items).map_err(session_err)?,
    };
    let open_items = match input.open_items {
        None => existing.open_items.clone(),
        Some(items) => agent_session::validate_open_items(items).map_err(session_err)?,
    };
    let change_summary = match input.change_summary {
        None => existing.change_summary.clone(),
        Some(val) => agent_session::validate_change_summary(val).map_err(session_err)?,
    };
    let turns = match input.turns {
        None => existing.turns,
        Some(n) => agent_session::validate_turns(n).map_err(session_err)?,
    };
    let tool_calls = match input.tool_calls {
        None => existing.tool_calls,
        Some(n) => agent_session::validate_tool_calls(n).map_err(session_err)?,
    };
    let external_session_id = match input.external_session_id {
        None => existing.external_session_id.clone(),
        Some(None) => None,
        Some(Some(raw)) => agent_session::normalize_external_session_id(Some(&raw)).map_err(session_err)?,
    };

    let ending = input.ended == Some(true);
    let status = if ending { SessionStatus::Ended } else { existing.status };
    let ended_at = if ending {
        existing.ended_at.or(Some(cx.now))
    } else {
        existing.ended_at
    };

    let changed = status != existing.status
        || ended_at != existing.ended_at
        || external_session_id != existing.external_session_id
        || summary != existing.summary
        || decisions != existing.decisions
        || open_items != existing.open_items
        || change_summary != existing.change_summary
        || turns != existing.turns
        || tool_calls != existing.tool_calls;

    if !changed {
        return Ok(json!({ "session": serialize_session(&existing) }));
    }

    let updated = agent_sessions::update(
        &mut cx.tx,
        existing.id,
        UpdateAgentSession {
            status,
            ended_at,
            external_session_id: external_session_id.as_deref(),
            summary: summary.as_deref(),
            decisions: &decisions,
            open_items: &open_items,
            change_summary: &change_summary,
            turns,
            tool_calls,
            at: cx.now,
        },
    )
    .await?
    .ok_or(CommandError::NotFound("agent_session"))?;

    let event_kind = if !existing.status.is_ended() && updated.status.is_ended() {
        "agent_session.ended"
    } else {
        "agent_session.checkpointed"
    };

    cx.emit(
        event_kind,
        Some(updated.id),
        json!({
            "status": updated.status,
            "ended_at": updated.ended_at,
            "turns": updated.turns,
            "tool_calls": updated.tool_calls,
            "decisions_count": updated.decisions.len(),
            "open_items_count": updated.open_items.len(),
            "index_line": agent_session::index_line(updated.summary.as_deref()),
        }),
    )
    .await?;

    Ok(json!({ "session": serialize_session(&updated) }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListInput {
    since: Option<String>,
    agent: Option<String>,
    limit: Option<i64>,
}

async fn list(cx: &mut Cx<'_>, input: ListInput) -> Result<Value, CommandError> {
    let since = match input.since.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        None => None,
        Some(raw) => Some(agent_session::parse_timestamp("since", raw).map_err(CommandError::Invalid)?),
    };
    let agent = agent_session::parse_agent_filter(input.agent.as_deref()).map_err(session_err)?;
    let limit = agent_session::resolve_list_limit(input.limit).map_err(session_err)?;

    let rows = agent_sessions::list(&mut cx.tx, AgentSessionFilter { since, agent, limit }).await?;
    let sessions: Vec<Value> = rows.iter().map(serialize_session).collect();
    Ok(json!({ "sessions": sessions }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GetInput {
    id: Uuid,
}

async fn get(cx: &mut Cx<'_>, input: GetInput) -> Result<Value, CommandError> {
    let row = agent_sessions::get(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("agent_session"))?;
    Ok(json!({ "session": serialize_session(&row) }))
}
