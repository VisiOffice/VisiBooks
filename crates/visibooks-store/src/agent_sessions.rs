//! Company-scoped agent sessions storage.
//!
//! All queries run inside a company-scoped transaction (`Store::begin`) so
//! forced row-level security isolates sessions per company.

use anyhow::Context;
use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::Row;
use uuid::Uuid;
use visibooks_domain::agent_session::{AgentKind, MAX_LIST_LIMIT, SessionClient, SessionStatus};

use crate::{Tx, new_id};

#[derive(Debug, Clone)]
pub struct AgentSessionRow {
    pub id: Uuid,
    pub company_id: Uuid,
    pub person_id: Option<Uuid>,
    pub person_name: Option<String>,
    pub agent: AgentKind,
    pub client: SessionClient,
    pub status: SessionStatus,
    pub external_session_id: Option<String>,
    pub started_at: DateTime<Utc>,
    pub ended_at: Option<DateTime<Utc>>,
    pub summary: Option<String>,
    pub decisions: Vec<String>,
    pub open_items: Vec<String>,
    pub change_summary: Value,
    pub turns: i32,
    pub tool_calls: i32,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

pub struct NewAgentSession<'a> {
    pub company_id: Uuid,
    pub person_id: Option<Uuid>,
    pub agent: AgentKind,
    pub client: SessionClient,
    pub external_session_id: Option<&'a str>,
    pub started_at: DateTime<Utc>,
    pub at: DateTime<Utc>,
}

pub struct UpdateAgentSession<'a> {
    pub status: SessionStatus,
    pub ended_at: Option<DateTime<Utc>>,
    pub external_session_id: Option<&'a str>,
    pub summary: Option<&'a str>,
    pub decisions: &'a [String],
    pub open_items: &'a [String],
    pub change_summary: &'a Value,
    pub turns: i32,
    pub tool_calls: i32,
    pub at: DateTime<Utc>,
}

#[derive(Debug, Default, Clone)]
pub struct AgentSessionFilter {
    pub since: Option<DateTime<Utc>>,
    pub agent: Option<AgentKind>,
    pub limit: i64,
}

fn from_row(r: &sqlx::postgres::PgRow, person_name: Option<String>) -> anyhow::Result<AgentSessionRow> {
    let raw_agent: String = r.get("agent");
    let agent = AgentKind::parse(&raw_agent).with_context(|| format!("invalid agent_sessions.agent '{raw_agent}'"))?;
    let raw_client: String = r.get("client");
    let client =
        SessionClient::parse(&raw_client).with_context(|| format!("invalid agent_sessions.client '{raw_client}'"))?;
    let raw_status: String = r.get("status");
    let status =
        SessionStatus::parse(&raw_status).with_context(|| format!("invalid agent_sessions.status '{raw_status}'"))?;

    Ok(AgentSessionRow {
        id: r.get("id"),
        company_id: r.get("company_id"),
        person_id: r.get("person_id"),
        person_name,
        agent,
        client,
        status,
        external_session_id: r.get("external_session_id"),
        started_at: r.get("started_at"),
        ended_at: r.get("ended_at"),
        summary: r.get("summary"),
        decisions: r.get("decisions"),
        open_items: r.get("open_items"),
        change_summary: r.get("change_summary"),
        turns: r.get("turns"),
        tool_calls: r.get("tool_calls"),
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
    })
}

fn from_row_with_person(r: &sqlx::postgres::PgRow) -> anyhow::Result<AgentSessionRow> {
    let person_name: Option<String> = r.get("person_name");
    from_row(r, person_name)
}

/// Inserts a new `open` agent session and returns the hydrated row.
pub async fn create(tx: &mut Tx, s: NewAgentSession<'_>) -> anyhow::Result<AgentSessionRow> {
    let id = new_id();
    sqlx::query(
        "INSERT INTO agent_sessions (
             id, company_id, person_id, agent, client, status,
             external_session_id, started_at, created_at, updated_at
         )
         VALUES ($1, $2, $3, $4, $5, 'open', $6, $7, $8, $8)",
    )
    .bind(id)
    .bind(s.company_id)
    .bind(s.person_id)
    .bind(s.agent.as_str())
    .bind(s.client.as_str())
    .bind(s.external_session_id)
    .bind(s.started_at)
    .bind(s.at)
    .execute(&mut **tx)
    .await?;

    get(tx, id)
        .await?
        .context("newly inserted agent_session missing in transaction")
}

/// Fetches one agent session hydrated with the person's name.
pub async fn get(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<AgentSessionRow>> {
    let row = sqlx::query(
        "SELECT s.id, s.company_id, s.person_id, p.name AS person_name,
                s.agent, s.client, s.status, s.external_session_id,
                s.started_at, s.ended_at, s.summary, s.decisions,
                s.open_items, s.change_summary, s.turns, s.tool_calls,
                s.created_at, s.updated_at
         FROM agent_sessions s
         LEFT JOIN people p ON p.id = s.person_id
         WHERE s.id = $1",
    )
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?;
    row.as_ref().map(from_row_with_person).transpose()
}

/// Locks an agent session row with `FOR UPDATE` so concurrent checkpoints
/// serialize cleanly.
pub async fn get_for_update(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<AgentSessionRow>> {
    let row = sqlx::query(
        "SELECT id, company_id, person_id, agent, client, status,
                external_session_id, started_at, ended_at, summary,
                decisions, open_items, change_summary, turns, tool_calls,
                created_at, updated_at
         FROM agent_sessions
         WHERE id = $1
         FOR UPDATE",
    )
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?;
    row.as_ref().map(|r| from_row(r, None)).transpose()
}

/// Updates an existing agent session and returns the hydrated row.
pub async fn update(tx: &mut Tx, id: Uuid, u: UpdateAgentSession<'_>) -> anyhow::Result<Option<AgentSessionRow>> {
    let res = sqlx::query(
        "UPDATE agent_sessions
         SET status = $2,
             ended_at = $3,
             external_session_id = $4,
             summary = $5,
             decisions = $6,
             open_items = $7,
             change_summary = $8,
             turns = $9,
             tool_calls = $10,
             updated_at = $11
         WHERE id = $1",
    )
    .bind(id)
    .bind(u.status.as_str())
    .bind(u.ended_at)
    .bind(u.external_session_id)
    .bind(u.summary)
    .bind(u.decisions)
    .bind(u.open_items)
    .bind(u.change_summary)
    .bind(u.turns)
    .bind(u.tool_calls)
    .bind(u.at)
    .execute(&mut **tx)
    .await?;
    if res.rows_affected() == 0 {
        return Ok(None);
    }
    get(tx, id).await
}

/// Lists agent sessions newest first (`started_at DESC, id DESC`), optionally
/// filtered by `since` (`started_at >= since`) and `agent`, capped to
/// `1..=MAX_LIST_LIMIT`.
pub async fn list(tx: &mut Tx, filter: AgentSessionFilter) -> anyhow::Result<Vec<AgentSessionRow>> {
    let capped = filter.limit.clamp(1, MAX_LIST_LIMIT);
    let rows = sqlx::query(
        "SELECT s.id, s.company_id, s.person_id, p.name AS person_name,
                s.agent, s.client, s.status, s.external_session_id,
                s.started_at, s.ended_at, s.summary, s.decisions,
                s.open_items, s.change_summary, s.turns, s.tool_calls,
                s.created_at, s.updated_at
         FROM agent_sessions s
         LEFT JOIN people p ON p.id = s.person_id
         WHERE ($1::timestamptz IS NULL OR s.started_at >= $1)
           AND ($2::text IS NULL OR s.agent = $2)
         ORDER BY s.started_at DESC, s.id DESC
         LIMIT $3",
    )
    .bind(filter.since)
    .bind(filter.agent.map(AgentKind::as_str))
    .bind(capped)
    .fetch_all(&mut **tx)
    .await?;
    rows.iter().map(from_row_with_person).collect()
}
