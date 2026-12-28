//! Immutable log of agent and AI mutation authorization decisions.
//!
//! Rows are append-only (a Postgres trigger refuses UPDATE and DELETE) and
//! scoped per company by forced row-level security.

use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::Value;
use sqlx::Row;
use uuid::Uuid;
use visibooks_domain::mutation_policy::Outcome;

use crate::events::ActorKind;
use crate::{Tx, new_id};

pub struct NewMutationDecision<'a> {
    pub company_id: Uuid,
    pub policy_name: &'a str,
    pub policy_version: i32,
    pub action: &'a str,
    pub outcome: Outcome,
    pub reason: &'a str,
    pub source: &'a str,
    pub evidence: &'a Value,
    pub initiator_kind: ActorKind,
    pub initiator_id: Option<Uuid>,
    pub subject_id: Option<Uuid>,
    pub run_id: Option<Uuid>,
    pub at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize)]
pub struct MutationDecisionRecord {
    pub id: Uuid,
    pub company_id: Uuid,
    pub policy_name: String,
    pub policy_version: i32,
    pub action: String,
    pub outcome: String,
    pub reason: String,
    pub source: String,
    pub evidence: Value,
    pub initiator_kind: String,
    pub initiator_id: Option<Uuid>,
    pub subject_id: Option<Uuid>,
    pub run_id: Option<Uuid>,
    pub created_at: DateTime<Utc>,
}

fn from_row(r: &sqlx::postgres::PgRow) -> MutationDecisionRecord {
    MutationDecisionRecord {
        id: r.get("id"),
        company_id: r.get("company_id"),
        policy_name: r.get("policy_name"),
        policy_version: r.get("policy_version"),
        action: r.get("action"),
        outcome: r.get("outcome"),
        reason: r.get("reason"),
        source: r.get("source"),
        evidence: r.get("evidence"),
        initiator_kind: r.get("initiator_kind"),
        initiator_id: r.get("initiator_id"),
        subject_id: r.get("subject_id"),
        run_id: r.get("run_id"),
        created_at: r.get("created_at"),
    }
}

/// Appends one immutable mutation decision in the caller's company-scoped
/// transaction.
pub async fn record(tx: &mut Tx, d: NewMutationDecision<'_>) -> anyhow::Result<MutationDecisionRecord> {
    let id = new_id();
    let row = sqlx::query(
        "INSERT INTO mutation_decisions (
             id, company_id, policy_name, policy_version, action, outcome,
             reason, source, evidence, initiator_kind, initiator_id, subject_id, run_id, created_at
         )
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14)
         RETURNING id, company_id, policy_name, policy_version, action, outcome,
                   reason, source, evidence, initiator_kind, initiator_id, subject_id, run_id, created_at",
    )
    .bind(id)
    .bind(d.company_id)
    .bind(d.policy_name)
    .bind(d.policy_version)
    .bind(d.action)
    .bind(d.outcome.as_str())
    .bind(d.reason)
    .bind(d.source)
    .bind(d.evidence)
    .bind(d.initiator_kind.as_str())
    .bind(d.initiator_id)
    .bind(d.subject_id)
    .bind(d.run_id)
    .bind(d.at)
    .fetch_one(&mut **tx)
    .await?;
    Ok(from_row(&row))
}

pub async fn get(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<MutationDecisionRecord>> {
    let row = sqlx::query(
        "SELECT id, company_id, policy_name, policy_version, action, outcome,
                reason, source, evidence, initiator_kind, initiator_id, subject_id, run_id, created_at
         FROM mutation_decisions
         WHERE id = $1",
    )
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(from_row))
}

/// Newest first.
pub async fn list(tx: &mut Tx, subject_id: Option<Uuid>, limit: i64) -> anyhow::Result<Vec<MutationDecisionRecord>> {
    let rows = sqlx::query(
        "SELECT id, company_id, policy_name, policy_version, action, outcome,
                reason, source, evidence, initiator_kind, initiator_id, subject_id, run_id, created_at
         FROM mutation_decisions
         WHERE ($1::uuid IS NULL OR subject_id = $1)
         ORDER BY created_at DESC, id DESC
         LIMIT $2",
    )
    .bind(subject_id)
    .bind(limit)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.iter().map(from_row).collect())
}

/// All mutation decisions recorded under one run, oldest first.
pub async fn list_for_run(tx: &mut Tx, run_id: Uuid) -> anyhow::Result<Vec<MutationDecisionRecord>> {
    let rows = sqlx::query(
        "SELECT id, company_id, policy_name, policy_version, action, outcome,
                reason, source, evidence, initiator_kind, initiator_id, subject_id, run_id, created_at
         FROM mutation_decisions
         WHERE run_id = $1
         ORDER BY created_at ASC, id ASC",
    )
    .bind(run_id)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.iter().map(from_row).collect())
}
