//! Company-scoped agent proposals storage.
//!
//! All queries run inside a company-scoped transaction (`Store::begin`) so
//! forced row-level security isolates proposals per company.

use anyhow::Context;
use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::Row;
use uuid::Uuid;
use visibooks_domain::proposal::{MAX_LIST_LIMIT, ProposalStatus};

use crate::{Tx, new_id};

#[derive(Debug, Clone)]
pub struct AgentProposalRow {
    pub id: Uuid,
    pub company_id: Uuid,
    pub kind: String,
    pub title: Option<String>,
    pub rationale: String,
    pub payload: Value,
    pub preview: Value,
    pub status: ProposalStatus,
    pub result: Value,
    pub proposed_by: Option<Uuid>,
    pub proposed_by_name: Option<String>,
    pub reviewed_by: Option<Uuid>,
    pub reviewed_by_name: Option<String>,
    pub reviewed_at: Option<DateTime<Utc>>,
    pub executed_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

pub struct NewProposal<'a> {
    pub company_id: Uuid,
    pub kind: &'a str,
    pub title: Option<&'a str>,
    pub rationale: &'a str,
    pub payload: &'a Value,
    pub preview: &'a Value,
    pub proposed_by: Option<Uuid>,
    pub at: DateTime<Utc>,
}

fn from_row_with_names(r: &sqlx::postgres::PgRow) -> anyhow::Result<AgentProposalRow> {
    let raw_status: String = r.get("status");
    let status =
        ProposalStatus::parse(&raw_status).with_context(|| format!("invalid agent_proposals.status '{raw_status}'"))?;
    Ok(AgentProposalRow {
        id: r.get("id"),
        company_id: r.get("company_id"),
        kind: r.get("kind"),
        title: r.get("title"),
        rationale: r.get("rationale"),
        payload: r.get("payload"),
        preview: r.get("preview"),
        status,
        result: r.get("result"),
        proposed_by: r.get("proposed_by"),
        proposed_by_name: r.get("proposed_by_name"),
        reviewed_by: r.get("reviewed_by"),
        reviewed_by_name: r.get("reviewed_by_name"),
        reviewed_at: r.get("reviewed_at"),
        executed_at: r.get("executed_at"),
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
    })
}

fn from_base_row(r: &sqlx::postgres::PgRow) -> anyhow::Result<AgentProposalRow> {
    let raw_status: String = r.get("status");
    let status =
        ProposalStatus::parse(&raw_status).with_context(|| format!("invalid agent_proposals.status '{raw_status}'"))?;
    Ok(AgentProposalRow {
        id: r.get("id"),
        company_id: r.get("company_id"),
        kind: r.get("kind"),
        title: r.get("title"),
        rationale: r.get("rationale"),
        payload: r.get("payload"),
        preview: r.get("preview"),
        status,
        result: r.get("result"),
        proposed_by: r.get("proposed_by"),
        proposed_by_name: None,
        reviewed_by: r.get("reviewed_by"),
        reviewed_by_name: None,
        reviewed_at: r.get("reviewed_at"),
        executed_at: r.get("executed_at"),
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
    })
}

/// Inserts a new `pending` proposal and returns the hydrated row.
pub async fn create(tx: &mut Tx, p: NewProposal<'_>) -> anyhow::Result<AgentProposalRow> {
    let id = new_id();
    sqlx::query(
        "INSERT INTO agent_proposals (
             id, company_id, kind, title, rationale, payload, preview,
             status, result, proposed_by, created_at, updated_at
         )
         VALUES ($1, $2, $3, $4, $5, $6, $7, 'pending', '{}'::jsonb, $8, $9, $9)",
    )
    .bind(id)
    .bind(p.company_id)
    .bind(p.kind)
    .bind(p.title)
    .bind(p.rationale)
    .bind(p.payload)
    .bind(p.preview)
    .bind(p.proposed_by)
    .bind(p.at)
    .execute(&mut **tx)
    .await?;

    get(tx, id)
        .await?
        .context("newly inserted agent_proposal missing in transaction")
}

/// Fetches one proposal of any status, hydrated with key/reviewer names.
pub async fn get(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<AgentProposalRow>> {
    let row = sqlx::query(
        "SELECT ap.id, ap.company_id, ap.kind, ap.title, ap.rationale,
                ap.payload, ap.preview, ap.status, ap.result,
                ap.proposed_by, ak.name AS proposed_by_name,
                ap.reviewed_by, p.name AS reviewed_by_name,
                ap.reviewed_at, ap.executed_at, ap.created_at, ap.updated_at
         FROM agent_proposals ap
         LEFT JOIN agent_keys ak ON ak.id = ap.proposed_by
         LEFT JOIN people p ON p.id = ap.reviewed_by
         WHERE ap.id = $1",
    )
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?;
    row.as_ref().map(from_row_with_names).transpose()
}

/// Locks a proposal row with `FOR UPDATE` so concurrent approvals/rejections
/// serialize cleanly on the single pending row.
pub async fn get_for_update(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<AgentProposalRow>> {
    let row = sqlx::query(
        "SELECT id, company_id, kind, title, rationale,
                payload, preview, status, result,
                proposed_by, reviewed_by, reviewed_at, executed_at,
                created_at, updated_at
         FROM agent_proposals
         WHERE id = $1
         FOR UPDATE",
    )
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?;
    row.as_ref().map(from_base_row).transpose()
}

/// Lists proposals newest first, optionally filtered by status, capped to `1..=MAX_LIST_LIMIT`.
pub async fn list(tx: &mut Tx, status: Option<ProposalStatus>, limit: i64) -> anyhow::Result<Vec<AgentProposalRow>> {
    let capped = limit.clamp(1, MAX_LIST_LIMIT);
    let rows = sqlx::query(
        "SELECT ap.id, ap.company_id, ap.kind, ap.title, ap.rationale,
                ap.payload, ap.preview, ap.status, ap.result,
                ap.proposed_by, ak.name AS proposed_by_name,
                ap.reviewed_by, p.name AS reviewed_by_name,
                ap.reviewed_at, ap.executed_at, ap.created_at, ap.updated_at
         FROM agent_proposals ap
         LEFT JOIN agent_keys ak ON ak.id = ap.proposed_by
         LEFT JOIN people p ON p.id = ap.reviewed_by
         WHERE ($1::text IS NULL OR ap.status = $1)
         ORDER BY ap.created_at DESC, ap.id DESC
         LIMIT $2",
    )
    .bind(status.map(ProposalStatus::as_str))
    .bind(capped)
    .fetch_all(&mut **tx)
    .await?;
    rows.iter().map(from_row_with_names).collect()
}

/// Transitions a `pending` proposal to `approved`. Returns `None` if the row
/// was not found or no longer pending.
pub async fn mark_approved(
    tx: &mut Tx,
    id: Uuid,
    reviewed_by: Uuid,
    result: &Value,
    at: DateTime<Utc>,
) -> anyhow::Result<Option<AgentProposalRow>> {
    let updated = sqlx::query(
        "UPDATE agent_proposals
         SET status = 'approved',
             reviewed_by = $2,
             reviewed_at = $3,
             executed_at = $3,
             result = $4,
             updated_at = $3
         WHERE id = $1 AND status = 'pending'",
    )
    .bind(id)
    .bind(reviewed_by)
    .bind(at)
    .bind(result)
    .execute(&mut **tx)
    .await?;

    if updated.rows_affected() == 0 {
        return Ok(None);
    }
    get(tx, id).await
}

/// Transitions a `pending` proposal to `failed` (executor error; `executed_at`
/// stays NULL). Returns `None` if the row was not found or no longer pending.
pub async fn mark_failed(
    tx: &mut Tx,
    id: Uuid,
    reviewed_by: Uuid,
    result: &Value,
    at: DateTime<Utc>,
) -> anyhow::Result<Option<AgentProposalRow>> {
    let updated = sqlx::query(
        "UPDATE agent_proposals
         SET status = 'failed',
             reviewed_by = $2,
             reviewed_at = $3,
             executed_at = NULL,
             result = $4,
             updated_at = $3
         WHERE id = $1 AND status = 'pending'",
    )
    .bind(id)
    .bind(reviewed_by)
    .bind(at)
    .bind(result)
    .execute(&mut **tx)
    .await?;

    if updated.rows_affected() == 0 {
        return Ok(None);
    }
    get(tx, id).await
}

/// Transitions a `pending` proposal to `rejected`. Returns `None` if the row
/// was not found or no longer pending.
pub async fn mark_rejected(
    tx: &mut Tx,
    id: Uuid,
    reviewed_by: Uuid,
    result: &Value,
    at: DateTime<Utc>,
) -> anyhow::Result<Option<AgentProposalRow>> {
    let updated = sqlx::query(
        "UPDATE agent_proposals
         SET status = 'rejected',
             reviewed_by = $2,
             reviewed_at = $3,
             executed_at = NULL,
             result = $4,
             updated_at = $3
         WHERE id = $1 AND status = 'pending'",
    )
    .bind(id)
    .bind(reviewed_by)
    .bind(at)
    .bind(result)
    .execute(&mut **tx)
    .await?;

    if updated.rows_affected() == 0 {
        return Ok(None);
    }
    get(tx, id).await
}

/// Lists pending proposals of one `kind`, oldest-first (used by
/// `business_context.playbook` to surface pending proposed rulings awaiting
/// person sign-off).
pub async fn list_pending_by_kind(tx: &mut Tx, kind: &str, limit: i64) -> anyhow::Result<Vec<AgentProposalRow>> {
    let capped = limit.clamp(1, MAX_LIST_LIMIT);
    let rows = sqlx::query(
        "SELECT ap.id, ap.company_id, ap.kind, ap.title, ap.rationale,
                ap.payload, ap.preview, ap.status, ap.result,
                ap.proposed_by, ak.name AS proposed_by_name,
                ap.reviewed_by, p.name AS reviewed_by_name,
                ap.reviewed_at, ap.executed_at, ap.created_at, ap.updated_at
         FROM agent_proposals ap
         LEFT JOIN agent_keys ak ON ak.id = ap.proposed_by
         LEFT JOIN people p ON p.id = ap.reviewed_by
         WHERE ap.status = 'pending' AND ap.kind = $1
         ORDER BY ap.created_at ASC, ap.id ASC
         LIMIT $2",
    )
    .bind(kind)
    .bind(capped)
    .fetch_all(&mut **tx)
    .await?;
    rows.iter().map(from_row_with_names).collect()
}
