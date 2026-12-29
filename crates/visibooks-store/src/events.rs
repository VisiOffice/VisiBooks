//! The event log: the audit trail and the change feed for clients.

use chrono::{DateTime, Utc};
use serde::Serialize;
use sqlx::Row;
use uuid::Uuid;

use crate::Tx;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ActorKind {
    Person,
    Agent,
    System,
}

impl ActorKind {
    pub fn as_str(self) -> &'static str {
        match self {
            ActorKind::Person => "person",
            ActorKind::Agent => "agent",
            ActorKind::System => "system",
        }
    }
}

pub struct NewEvent<'a> {
    pub company_id: Uuid,
    pub kind: &'a str,
    pub entity_id: Option<Uuid>,
    pub actor_kind: ActorKind,
    pub actor_id: Option<Uuid>,
    pub command: Option<&'a str>,
    pub mutation_decision_id: Option<Uuid>,
    pub run_id: Option<Uuid>,
    pub payload: &'a serde_json::Value,
    pub at: DateTime<Utc>,
}

pub async fn append(tx: &mut Tx, e: NewEvent<'_>) -> anyhow::Result<i64> {
    let row = sqlx::query(
        "INSERT INTO events (company_id, kind, entity_id, actor_kind, actor_id, command, mutation_decision_id, run_id, payload, created_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10) RETURNING id",
    )
    .bind(e.company_id)
    .bind(e.kind)
    .bind(e.entity_id)
    .bind(e.actor_kind.as_str())
    .bind(e.actor_id)
    .bind(e.command)
    .bind(e.mutation_decision_id)
    .bind(e.run_id)
    .bind(e.payload)
    .bind(e.at)
    .fetch_one(&mut **tx)
    .await?;
    Ok(row.get("id"))
}

pub const DEFAULT_LIMIT: i64 = 50;
pub const MAX_LIMIT: i64 = 200;

#[derive(Debug, Clone, Serialize)]
pub struct Event {
    pub id: i64,
    pub kind: String,
    pub entity_id: Option<Uuid>,
    pub actor_kind: String,
    pub actor_id: Option<Uuid>,
    pub actor_name: Option<String>,
    pub actor_email: Option<String>,
    pub command: Option<String>,
    pub mutation_decision_id: Option<Uuid>,
    pub run_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    pub payload: serde_json::Value,
    pub at: DateTime<Utc>,
}

fn derive_event_summary(kind: &str, payload: &serde_json::Value) -> Option<String> {
    if let Some(s) = payload
        .get("summary")
        .or_else(|| payload.get("attribution"))
        .and_then(serde_json::Value::as_str)
        .filter(|s| !s.is_empty())
    {
        return Some(s.to_owned());
    }
    if kind == "bank_transaction.categorized"
        && let (Some(name), Some(version)) = (
            payload.get("rule_name").and_then(serde_json::Value::as_str),
            payload
                .get("rule_version")
                .and_then(serde_json::Value::as_i64)
                .and_then(|v| i32::try_from(v).ok()),
        )
    {
        return Some(visibooks_domain::rule::format_rule_categorization_attribution(
            name, version,
        ));
    }
    None
}

pub(crate) fn event_from_row(r: &sqlx::postgres::PgRow) -> Event {
    let kind: String = r.get("kind");
    let payload: serde_json::Value = r.get("payload");
    let summary = derive_event_summary(&kind, &payload);
    Event {
        id: r.get("id"),
        kind,
        entity_id: r.get("entity_id"),
        actor_kind: r.get("actor_kind"),
        actor_id: r.get("actor_id"),
        actor_name: r.get("actor_name"),
        actor_email: r.get("actor_email"),
        command: r.get("command"),
        mutation_decision_id: r.get("mutation_decision_id"),
        run_id: r.get("run_id"),
        summary,
        payload,
        at: r.get("created_at"),
    }
}

/// Filter and pagination options for [`list`].
#[derive(Debug, Default, Clone)]
pub struct ListEventsFilter<'a> {
    pub kind: Option<&'a str>,
    pub since: Option<DateTime<Utc>>,
    pub before: Option<i64>,
    pub entity_id: Option<Uuid>,
    pub limit: Option<i64>,
}

/// One page of events returned by [`list`].
#[derive(Debug, Clone, Serialize)]
pub struct EventPage {
    pub events: Vec<Event>,
    pub has_more: bool,
    pub next_before: Option<i64>,
}

/// Newest first. `before` pages backwards by event id (`id < before`),
/// `kind` filters exact event kind, `since` filters `created_at >= since`,
/// and `entity_id` filters by subject. `limit` is clamped to `1..=200`
/// (default `50`).
pub async fn list(tx: &mut Tx, filter: ListEventsFilter<'_>) -> anyhow::Result<EventPage> {
    let limit = filter.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);
    let rows = sqlx::query(
        "SELECT e.id, e.kind, e.entity_id, e.actor_kind, e.actor_id,
                p.name AS actor_name, p.email AS actor_email,
                e.command, e.mutation_decision_id, e.run_id, e.payload, e.created_at
         FROM events e
         LEFT JOIN people p ON e.actor_kind = 'person' AND p.id = e.actor_id
         WHERE ($1::bigint IS NULL OR e.id < $1)
           AND ($2::uuid IS NULL OR e.entity_id = $2)
           AND ($3::text IS NULL OR e.kind = $3)
           AND ($4::timestamptz IS NULL OR e.created_at >= $4)
         ORDER BY e.id DESC
         LIMIT $5",
    )
    .bind(filter.before)
    .bind(filter.entity_id)
    .bind(filter.kind)
    .bind(filter.since)
    .bind(limit + 1)
    .fetch_all(&mut **tx)
    .await?;

    let has_more = rows.len() > limit as usize;
    let events: Vec<Event> = rows.iter().take(limit as usize).map(event_from_row).collect();
    let next_before = has_more.then(|| events.last().map(|e| e.id)).flatten();

    Ok(EventPage {
        events,
        has_more,
        next_before,
    })
}

/// One item in `agent.activity`: an event from the shared `events` log whose
/// actor is an agent (`actor_kind = 'agent'`), enriched with the agent key's name.
#[derive(Debug, Clone, Serialize)]
pub struct AgentActivityEvent {
    pub id: i64,
    pub kind: String,
    pub entity_id: Option<Uuid>,
    pub at: DateTime<Utc>,
    pub command: Option<String>,
    pub agent_key_id: Option<Uuid>,
    pub agent_key_name: Option<String>,
    pub mutation_decision_id: Option<Uuid>,
    pub run_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    pub payload: serde_json::Value,
}

fn agent_activity_from_row(r: &sqlx::postgres::PgRow) -> AgentActivityEvent {
    let kind: String = r.get("kind");
    let payload: serde_json::Value = r.get("payload");
    let summary = derive_event_summary(&kind, &payload);
    AgentActivityEvent {
        id: r.get("id"),
        kind,
        entity_id: r.get("entity_id"),
        at: r.get("created_at"),
        command: r.get("command"),
        agent_key_id: r.get("agent_key_id"),
        agent_key_name: r.get("agent_key_name"),
        mutation_decision_id: r.get("mutation_decision_id"),
        run_id: r.get("run_id"),
        summary,
        payload,
    }
}

/// Filter and pagination options for [`list_agent_activity`].
#[derive(Debug, Default, Clone)]
pub struct AgentActivityFilter {
    pub since: Option<DateTime<Utc>>,
    pub before: Option<i64>,
    pub agent_key_id: Option<Uuid>,
    pub limit: Option<i64>,
}

/// One page of agent activity events returned by [`list_agent_activity`].
#[derive(Debug, Clone, Serialize)]
pub struct AgentActivityPage {
    pub events: Vec<AgentActivityEvent>,
    pub has_more: bool,
    pub next_before: Option<i64>,
}

/// Filtered view of the one `events` log where `actor_kind = 'agent'`, newest
/// first. Never filters by event-kind prefix. `since` filters `created_at >= since`,
/// `before` pages backwards by event id (`id < before`), `agent_key_id` filters
/// to one agent key (`actor_id = agent_key_id`), and `limit` is clamped to
/// `1..=200` (default `50`).
pub async fn list_agent_activity(tx: &mut Tx, filter: AgentActivityFilter) -> anyhow::Result<AgentActivityPage> {
    let limit = filter.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);
    let rows = sqlx::query(
        "SELECT e.id, e.kind, e.entity_id, e.created_at,
                e.command, e.actor_id AS agent_key_id, ak.name AS agent_key_name,
                e.mutation_decision_id, e.run_id, e.payload
         FROM events e
         LEFT JOIN agent_keys ak
                ON ak.id = e.actor_id AND ak.company_id = e.company_id
         WHERE e.actor_kind = 'agent'
           AND ($1::bigint IS NULL OR e.id < $1)
           AND ($2::timestamptz IS NULL OR e.created_at >= $2)
           AND ($3::uuid IS NULL OR e.actor_id = $3)
         ORDER BY e.id DESC
         LIMIT $4",
    )
    .bind(filter.before)
    .bind(filter.since)
    .bind(filter.agent_key_id)
    .bind(limit + 1)
    .fetch_all(&mut **tx)
    .await?;

    let has_more = rows.len() > limit as usize;
    let events: Vec<AgentActivityEvent> = rows.iter().take(limit as usize).map(agent_activity_from_row).collect();
    let next_before = has_more.then(|| events.last().map(|e| e.id)).flatten();

    Ok(AgentActivityPage {
        events,
        has_more,
        next_before,
    })
}

/// Events for one entity (for detail pages), newest first. `limit` is clamped
/// to `1..=200`.
pub async fn events_for_entity(tx: &mut Tx, entity_id: Uuid, limit: i64) -> anyhow::Result<Vec<Event>> {
    let limit = limit.clamp(1, MAX_LIMIT);
    let rows = sqlx::query(
        "SELECT e.id, e.kind, e.entity_id, e.actor_kind, e.actor_id,
                p.name AS actor_name, p.email AS actor_email,
                e.command, e.mutation_decision_id, e.run_id, e.payload, e.created_at
         FROM events e
         LEFT JOIN people p ON e.actor_kind = 'person' AND p.id = e.actor_id
         WHERE e.entity_id = $1
         ORDER BY e.id DESC
         LIMIT $2",
    )
    .bind(entity_id)
    .bind(limit)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.iter().map(event_from_row).collect())
}

/// Records a confirm token as used. False if it was used before.
pub async fn consume_confirm_token(
    tx: &mut Tx,
    company_id: Uuid,
    token_hash: &[u8],
    command: &str,
    at: DateTime<Utc>,
) -> anyhow::Result<bool> {
    let r = sqlx::query(
        "INSERT INTO used_confirm_tokens (company_id, token_hash, command, used_at)
         VALUES ($1, $2, $3, $4) ON CONFLICT DO NOTHING",
    )
    .bind(company_id)
    .bind(token_hash)
    .bind(command)
    .bind(at)
    .execute(&mut **tx)
    .await?;
    Ok(r.rows_affected() == 1)
}

/// Returns whether an `invoice_viewed` event for `invoice_id` and `ip_address`
/// was already recorded within the last hour (strictly after `now - 1 hour`).
/// Must run inside a company-scoped transaction.
pub async fn has_recent_invoice_view(
    tx: &mut Tx,
    invoice_id: Uuid,
    ip_address: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<bool> {
    let cutoff = now - chrono::Duration::hours(1);
    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS (
             SELECT 1
             FROM events
             WHERE kind = 'invoice_viewed'
               AND entity_id = $1
               AND payload->>'ip_address' = $2
               AND created_at > $3
         )",
    )
    .bind(invoice_id)
    .bind(ip_address)
    .bind(cutoff)
    .fetch_one(&mut **tx)
    .await?;
    Ok(exists)
}

/// Lists company events matching any of `kinds`, ordered oldest-first by event
/// id (used by `business_context.playbook` to derive automation policy history
/// from `settings.updated`, `agent.all_paused`, and `agent.all_resumed`).
pub async fn list_by_kinds_oldest_first(tx: &mut Tx, kinds: &[&str]) -> anyhow::Result<Vec<Event>> {
    if kinds.is_empty() {
        return Ok(Vec::new());
    }
    let rows = sqlx::query(
        "SELECT e.id, e.kind, e.entity_id, e.actor_kind, e.actor_id,
                p.name AS actor_name, p.email AS actor_email,
                e.command, e.mutation_decision_id, e.run_id, e.payload, e.created_at
         FROM events e
         LEFT JOIN people p ON e.actor_kind = 'person' AND p.id = e.actor_id
         WHERE e.kind = ANY($1)
         ORDER BY e.id ASC",
    )
    .bind(kinds)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.iter().map(event_from_row).collect())
}
