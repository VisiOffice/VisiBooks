//! Company-scoped business context storage (`business_contexts`).
//!
//! All queries run inside a company-scoped transaction (`Store::begin`) so
//! forced row-level security isolates business contexts per company.

use anyhow::Context;
use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::Row;
use uuid::Uuid;
use visibooks_domain::business_context::{
    AnswerSource, BusinessContextStatus, GET_CONTEXT_MAX_LIMIT, LIST_MAX_LIMIT, MemoryScope,
};

use crate::{Tx, new_id};

#[derive(Debug, Clone)]
pub struct BusinessContextRow {
    pub id: Uuid,
    pub company_id: Uuid,
    pub agent_key_id: Option<Uuid>,
    pub agent_key_name: Option<String>,
    pub asked_by_person_id: Option<Uuid>,
    pub asked_by_person_name: Option<String>,
    pub context_key: String,
    pub title: Option<String>,
    pub question: String,
    pub why_it_matters: Option<String>,
    pub options: Value,
    pub resources: Value,
    pub answer: Option<String>,
    pub status: BusinessContextStatus,
    pub memory_scope: Option<MemoryScope>,
    pub answer_source: Option<AnswerSource>,
    pub source_note: Option<String>,
    pub answered_by: Option<Uuid>,
    pub answered_by_name: Option<String>,
    pub answered_at: Option<DateTime<Utc>>,
    pub dismissed_by: Option<Uuid>,
    pub dismissed_by_name: Option<String>,
    pub dismissed_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

pub struct NewPendingContext<'a> {
    pub company_id: Uuid,
    pub agent_key_id: Option<Uuid>,
    pub asked_by_person_id: Option<Uuid>,
    pub context_key: &'a str,
    pub title: Option<&'a str>,
    pub question: &'a str,
    pub why_it_matters: &'a str,
    pub options: &'a Value,
    pub resources: &'a Value,
    pub at: DateTime<Utc>,
}

pub struct NewAnsweredContext<'a> {
    pub company_id: Uuid,
    pub agent_key_id: Option<Uuid>,
    pub asked_by_person_id: Option<Uuid>,
    pub context_key: &'a str,
    pub title: Option<&'a str>,
    pub question: &'a str,
    pub why_it_matters: Option<&'a str>,
    pub options: &'a Value,
    pub resources: &'a Value,
    pub answer: &'a str,
    pub memory_scope: MemoryScope,
    pub answer_source: AnswerSource,
    pub source_note: Option<&'a str>,
    pub answered_by: Option<Uuid>,
    pub at: DateTime<Utc>,
}

pub struct GetContextFilter<'a> {
    pub context_key: Option<&'a str>,
    pub status: Option<BusinessContextStatus>,
    pub q_like: Option<&'a str>,
    pub limit: i64,
}

const HYDRATED_SELECT: &str = "
    SELECT bc.id, bc.company_id,
           bc.agent_key_id, ak.name AS agent_key_name,
           bc.asked_by_person_id, ap.name AS asked_by_person_name,
           bc.context_key, bc.title, bc.question, bc.why_it_matters,
           bc.options, bc.resources, bc.answer, bc.status,
           bc.memory_scope, bc.answer_source, bc.source_note,
           bc.answered_by, ansp.name AS answered_by_name, bc.answered_at,
           bc.dismissed_by, disp.name AS dismissed_by_name, bc.dismissed_at,
           bc.created_at, bc.updated_at
    FROM business_contexts bc
    LEFT JOIN agent_keys ak ON ak.id = bc.agent_key_id
    LEFT JOIN people ap ON ap.id = bc.asked_by_person_id
    LEFT JOIN people ansp ON ansp.id = bc.answered_by
    LEFT JOIN people disp ON disp.id = bc.dismissed_by
";

fn parse_enums(
    raw_status: &str,
    raw_scope: Option<&str>,
    raw_source: Option<&str>,
) -> anyhow::Result<(BusinessContextStatus, Option<MemoryScope>, Option<AnswerSource>)> {
    let status = BusinessContextStatus::parse(raw_status)
        .with_context(|| format!("invalid business_contexts.status '{raw_status}'"))?;
    let memory_scope = raw_scope
        .map(|s| MemoryScope::parse(s).with_context(|| format!("invalid business_contexts.memory_scope '{s}'")))
        .transpose()?;
    let answer_source = raw_source
        .map(|s| AnswerSource::parse(s).with_context(|| format!("invalid business_contexts.answer_source '{s}'")))
        .transpose()?;
    Ok((status, memory_scope, answer_source))
}

fn from_row_hydrated(r: &sqlx::postgres::PgRow) -> anyhow::Result<BusinessContextRow> {
    let raw_status: String = r.get("status");
    let raw_scope: Option<String> = r.get("memory_scope");
    let raw_source: Option<String> = r.get("answer_source");
    let (status, memory_scope, answer_source) = parse_enums(&raw_status, raw_scope.as_deref(), raw_source.as_deref())?;
    Ok(BusinessContextRow {
        id: r.get("id"),
        company_id: r.get("company_id"),
        agent_key_id: r.get("agent_key_id"),
        agent_key_name: r.get("agent_key_name"),
        asked_by_person_id: r.get("asked_by_person_id"),
        asked_by_person_name: r.get("asked_by_person_name"),
        context_key: r.get("context_key"),
        title: r.get("title"),
        question: r.get("question"),
        why_it_matters: r.get("why_it_matters"),
        options: r.get("options"),
        resources: r.get("resources"),
        answer: r.get("answer"),
        status,
        memory_scope,
        answer_source,
        source_note: r.get("source_note"),
        answered_by: r.get("answered_by"),
        answered_by_name: r.get("answered_by_name"),
        answered_at: r.get("answered_at"),
        dismissed_by: r.get("dismissed_by"),
        dismissed_by_name: r.get("dismissed_by_name"),
        dismissed_at: r.get("dismissed_at"),
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
    })
}

fn from_base_row(r: &sqlx::postgres::PgRow) -> anyhow::Result<BusinessContextRow> {
    let raw_status: String = r.get("status");
    let raw_scope: Option<String> = r.get("memory_scope");
    let raw_source: Option<String> = r.get("answer_source");
    let (status, memory_scope, answer_source) = parse_enums(&raw_status, raw_scope.as_deref(), raw_source.as_deref())?;
    Ok(BusinessContextRow {
        id: r.get("id"),
        company_id: r.get("company_id"),
        agent_key_id: r.get("agent_key_id"),
        agent_key_name: None,
        asked_by_person_id: r.get("asked_by_person_id"),
        asked_by_person_name: None,
        context_key: r.get("context_key"),
        title: r.get("title"),
        question: r.get("question"),
        why_it_matters: r.get("why_it_matters"),
        options: r.get("options"),
        resources: r.get("resources"),
        answer: r.get("answer"),
        status,
        memory_scope,
        answer_source,
        source_note: r.get("source_note"),
        answered_by: r.get("answered_by"),
        answered_by_name: None,
        answered_at: r.get("answered_at"),
        dismissed_by: r.get("dismissed_by"),
        dismissed_by_name: None,
        dismissed_at: r.get("dismissed_at"),
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
    })
}

/// Fetches one business context of any status by id, hydrated with actor names.
pub async fn get(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<BusinessContextRow>> {
    let sql = format!("{HYDRATED_SELECT} WHERE bc.id = $1");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(from_row_hydrated).transpose()
}

/// Locks a business context row `FOR UPDATE` so concurrent answers/dismissals
/// serialize cleanly on the single pending row.
pub async fn get_for_update(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<BusinessContextRow>> {
    let row = sqlx::query(
        "SELECT id, company_id, agent_key_id, asked_by_person_id,
                context_key, title, question, why_it_matters,
                options, resources, answer, status,
                memory_scope, answer_source, source_note,
                answered_by, answered_at, dismissed_by, dismissed_at,
                created_at, updated_at
         FROM business_contexts
         WHERE id = $1
         FOR UPDATE",
    )
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?;
    row.as_ref().map(from_base_row).transpose()
}

/// Returns the single `pending` question for `context_key`, if one exists.
pub async fn find_pending_by_key(tx: &mut Tx, context_key: &str) -> anyhow::Result<Option<BusinessContextRow>> {
    let sql = format!("{HYDRATED_SELECT} WHERE bc.context_key = $1 AND bc.status = 'pending' LIMIT 1");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(context_key)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(from_row_hydrated).transpose()
}

/// Returns the latest `answered` entity-scope memory for `context_key`, if any.
pub async fn find_answered_entity_by_key(tx: &mut Tx, context_key: &str) -> anyhow::Result<Option<BusinessContextRow>> {
    let sql = format!(
        "{HYDRATED_SELECT}
         WHERE bc.context_key = $1
           AND bc.status = 'answered'
           AND bc.memory_scope = 'entity'
         ORDER BY bc.created_at DESC, bc.id DESC
         LIMIT 1"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(context_key)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(from_row_hydrated).transpose()
}

/// Inserts a new `pending` question if no pending row already exists for
/// `(company_id, context_key)`. Returns `Ok(None)` if a concurrent insert won
/// the partial unique index.
pub async fn insert_pending_if_absent(
    tx: &mut Tx,
    input: NewPendingContext<'_>,
) -> anyhow::Result<Option<BusinessContextRow>> {
    let id = new_id();
    let inserted = sqlx::query(
        "INSERT INTO business_contexts (
             id, company_id, agent_key_id, asked_by_person_id,
             context_key, title, question, why_it_matters,
             options, resources, status, created_at, updated_at
         )
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, 'pending', $11, $11)
         ON CONFLICT (company_id, context_key) WHERE status = 'pending' DO NOTHING
         RETURNING id",
    )
    .bind(id)
    .bind(input.company_id)
    .bind(input.agent_key_id)
    .bind(input.asked_by_person_id)
    .bind(input.context_key)
    .bind(input.title)
    .bind(input.question)
    .bind(input.why_it_matters)
    .bind(input.options)
    .bind(input.resources)
    .bind(input.at)
    .fetch_optional(&mut **tx)
    .await?;

    let Some(row) = inserted else {
        return Ok(None);
    };
    let created_id: Uuid = row.get("id");
    let hydrated = get(tx, created_id)
        .await?
        .context("newly inserted business_context missing in transaction")?;
    Ok(Some(hydrated))
}

/// Marks every existing `answered` entity-scope row for `context_key` (except
/// `exclude_id`, if provided) as `superseded`.
pub async fn supersede_entity_memory(
    tx: &mut Tx,
    context_key: &str,
    exclude_id: Option<Uuid>,
    at: DateTime<Utc>,
) -> anyhow::Result<u64> {
    let res = sqlx::query(
        "UPDATE business_contexts
         SET status = 'superseded',
             updated_at = $3
         WHERE context_key = $1
           AND status = 'answered'
           AND memory_scope = 'entity'
           AND ($2::uuid IS NULL OR id <> $2)",
    )
    .bind(context_key)
    .bind(exclude_id)
    .bind(at)
    .execute(&mut **tx)
    .await?;
    Ok(res.rows_affected())
}

/// Creates a new row directly in `answered` status (used by `record_decision`
/// and person `create`). When `memory_scope == Entity`, supersedes every
/// earlier answered entity-scope row with the same `context_key` in the same
/// transaction.
pub async fn create_answered(tx: &mut Tx, input: NewAnsweredContext<'_>) -> anyhow::Result<(BusinessContextRow, u64)> {
    let superseded = if input.memory_scope == MemoryScope::Entity {
        supersede_entity_memory(tx, input.context_key, None, input.at).await?
    } else {
        0
    };

    let id = new_id();
    sqlx::query(
        "INSERT INTO business_contexts (
             id, company_id, agent_key_id, asked_by_person_id,
             context_key, title, question, why_it_matters,
             options, resources, answer, status,
             memory_scope, answer_source, source_note,
             answered_by, answered_at, created_at, updated_at
         )
         VALUES (
             $1, $2, $3, $4,
             $5, $6, $7, $8,
             $9, $10, $11, 'answered',
             $12, $13, $14,
             $15, $16, $16, $16
         )",
    )
    .bind(id)
    .bind(input.company_id)
    .bind(input.agent_key_id)
    .bind(input.asked_by_person_id)
    .bind(input.context_key)
    .bind(input.title)
    .bind(input.question)
    .bind(input.why_it_matters)
    .bind(input.options)
    .bind(input.resources)
    .bind(input.answer)
    .bind(input.memory_scope.as_str())
    .bind(input.answer_source.as_str())
    .bind(input.source_note)
    .bind(input.answered_by)
    .bind(input.at)
    .execute(&mut **tx)
    .await?;

    let hydrated = get(tx, id)
        .await?
        .context("newly inserted answered business_context missing in transaction")?;
    Ok((hydrated, superseded))
}

/// Transitions a `pending` row to `answered`. When `memory_scope == Entity`,
/// supersedes every earlier answered entity-scope row for the same
/// `context_key` in the same transaction. Returns `None` if the row was not
/// found or no longer pending.
#[allow(clippy::too_many_arguments)]
pub async fn answer_pending(
    tx: &mut Tx,
    id: Uuid,
    context_key: &str,
    answer: &str,
    memory_scope: MemoryScope,
    answer_source: AnswerSource,
    answered_by: Uuid,
    at: DateTime<Utc>,
) -> anyhow::Result<Option<(BusinessContextRow, u64)>> {
    let superseded = if memory_scope == MemoryScope::Entity {
        supersede_entity_memory(tx, context_key, Some(id), at).await?
    } else {
        0
    };

    let updated = sqlx::query(
        "UPDATE business_contexts
         SET status = 'answered',
             answer = $2,
             memory_scope = $3,
             answer_source = $4,
             answered_by = $5,
             answered_at = $6,
             updated_at = $6
         WHERE id = $1 AND status = 'pending'",
    )
    .bind(id)
    .bind(answer)
    .bind(memory_scope.as_str())
    .bind(answer_source.as_str())
    .bind(answered_by)
    .bind(at)
    .execute(&mut **tx)
    .await?;

    if updated.rows_affected() == 0 {
        return Ok(None);
    }
    let hydrated = get(tx, id)
        .await?
        .context("updated business_context missing in transaction")?;
    Ok(Some((hydrated, superseded)))
}

/// Transitions a `pending` row to `dismissed`. Returns `None` if not found or
/// no longer pending.
pub async fn dismiss_pending(
    tx: &mut Tx,
    id: Uuid,
    dismissed_by: Uuid,
    at: DateTime<Utc>,
) -> anyhow::Result<Option<BusinessContextRow>> {
    let updated = sqlx::query(
        "UPDATE business_contexts
         SET status = 'dismissed',
             dismissed_by = $2,
             dismissed_at = $3,
             updated_at = $3
         WHERE id = $1 AND status = 'pending'",
    )
    .bind(id)
    .bind(dismissed_by)
    .bind(at)
    .execute(&mut **tx)
    .await?;

    if updated.rows_affected() == 0 {
        return Ok(None);
    }
    get(tx, id).await
}

/// Lists business contexts newest first, optionally filtered by `status`,
/// capped to `1..=LIST_MAX_LIMIT`.
pub async fn list(
    tx: &mut Tx,
    status: Option<BusinessContextStatus>,
    limit: i64,
) -> anyhow::Result<Vec<BusinessContextRow>> {
    let capped = limit.clamp(1, LIST_MAX_LIMIT);
    let sql = format!(
        "{HYDRATED_SELECT}
         WHERE ($1::text IS NULL OR bc.status = $1)
         ORDER BY bc.created_at DESC, bc.id DESC
         LIMIT $2"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(status.map(BusinessContextStatus::as_str))
        .bind(capped)
        .fetch_all(&mut **tx)
        .await?;
    rows.iter().map(from_row_hydrated).collect()
}

/// Agent/context read matching Rails `AgentController#business_context`:
/// - `context_key` present -> pending and answered rows for that key
/// - else `status` present -> rows in that status
/// - else -> only answered entity-scope memory
///
/// Optional `q_like` filters case-insensitively across `question`, `answer`,
/// and `context_key`. Ordered newest first, capped to `1..=200`.
pub async fn get_context(tx: &mut Tx, filter: GetContextFilter<'_>) -> anyhow::Result<Vec<BusinessContextRow>> {
    let capped = filter.limit.clamp(1, GET_CONTEXT_MAX_LIMIT);
    let rows = if let Some(key) = filter.context_key {
        let sql = format!(
            "{HYDRATED_SELECT}
             WHERE bc.context_key = $1
               AND bc.status IN ('pending', 'answered')
               AND (
                   $2::text IS NULL
                   OR bc.question ILIKE $2 ESCAPE '\\'
                   OR COALESCE(bc.answer, '') ILIKE $2 ESCAPE '\\'
                   OR bc.context_key ILIKE $2 ESCAPE '\\'
               )
             ORDER BY bc.created_at DESC, bc.id DESC
             LIMIT $3"
        );
        sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(key)
            .bind(filter.q_like)
            .bind(capped)
            .fetch_all(&mut **tx)
            .await?
    } else if let Some(status) = filter.status {
        let sql = format!(
            "{HYDRATED_SELECT}
             WHERE bc.status = $1
               AND (
                   $2::text IS NULL
                   OR bc.question ILIKE $2 ESCAPE '\\'
                   OR COALESCE(bc.answer, '') ILIKE $2 ESCAPE '\\'
                   OR bc.context_key ILIKE $2 ESCAPE '\\'
               )
             ORDER BY bc.created_at DESC, bc.id DESC
             LIMIT $3"
        );
        sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(status.as_str())
            .bind(filter.q_like)
            .bind(capped)
            .fetch_all(&mut **tx)
            .await?
    } else {
        let sql = format!(
            "{HYDRATED_SELECT}
             WHERE bc.status = 'answered'
               AND bc.memory_scope = 'entity'
               AND (
                   $1::text IS NULL
                   OR bc.question ILIKE $1 ESCAPE '\\'
                   OR COALESCE(bc.answer, '') ILIKE $1 ESCAPE '\\'
                   OR bc.context_key ILIKE $1 ESCAPE '\\'
               )
             ORDER BY bc.created_at DESC, bc.id DESC
             LIMIT $2"
        );
        sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(filter.q_like)
            .bind(capped)
            .fetch_all(&mut **tx)
            .await?
    };

    rows.iter().map(from_row_hydrated).collect()
}

/// Lists every entity-scope owner ruling (`answered` and `superseded`) ordered
/// oldest-first (`created_at ASC, id ASC`), used by `business_context.playbook`
/// to compute per-key versions and full owner ruling history.
pub async fn list_entity_rulings_history(tx: &mut Tx) -> anyhow::Result<Vec<BusinessContextRow>> {
    let sql = format!(
        "{HYDRATED_SELECT}
         WHERE bc.memory_scope = 'entity'
           AND bc.status IN ('answered', 'superseded')
         ORDER BY bc.created_at ASC, bc.id ASC"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql)).fetch_all(&mut **tx).await?;
    rows.iter().map(from_row_hydrated).collect()
}
