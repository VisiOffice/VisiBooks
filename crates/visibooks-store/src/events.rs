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
    pub payload: &'a serde_json::Value,
    pub at: DateTime<Utc>,
}

pub async fn append(tx: &mut Tx, e: NewEvent<'_>) -> anyhow::Result<i64> {
    let row = sqlx::query(
        "INSERT INTO events (company_id, kind, entity_id, actor_kind, actor_id, command, mutation_decision_id, payload, created_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9) RETURNING id",
    )
    .bind(e.company_id)
    .bind(e.kind)
    .bind(e.entity_id)
    .bind(e.actor_kind.as_str())
    .bind(e.actor_id)
    .bind(e.command)
    .bind(e.mutation_decision_id)
    .bind(e.payload)
    .bind(e.at)
    .fetch_one(&mut **tx)
    .await?;
    Ok(row.get("id"))
}

#[derive(Debug, Serialize)]
pub struct Event {
    pub id: i64,
    pub kind: String,
    pub entity_id: Option<Uuid>,
    pub actor_kind: String,
    pub actor_id: Option<Uuid>,
    pub command: Option<String>,
    pub mutation_decision_id: Option<Uuid>,
    pub payload: serde_json::Value,
    pub at: DateTime<Utc>,
}

/// Newest first. `before_id` pages backwards.
pub async fn list(
    tx: &mut Tx,
    before_id: Option<i64>,
    entity_id: Option<Uuid>,
    limit: i64,
) -> anyhow::Result<Vec<Event>> {
    let rows = sqlx::query(
        "SELECT id, kind, entity_id, actor_kind, actor_id, command, mutation_decision_id, payload, created_at FROM events
         WHERE ($1::bigint IS NULL OR id < $1) AND ($2::uuid IS NULL OR entity_id = $2)
         ORDER BY id DESC LIMIT $3",
    )
    .bind(before_id)
    .bind(entity_id)
    .bind(limit)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows
        .iter()
        .map(|r| Event {
            id: r.get("id"),
            kind: r.get("kind"),
            entity_id: r.get("entity_id"),
            actor_kind: r.get("actor_kind"),
            actor_id: r.get("actor_id"),
            command: r.get("command"),
            mutation_decision_id: r.get("mutation_decision_id"),
            payload: r.get("payload"),
            at: r.get("created_at"),
        })
        .collect())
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
