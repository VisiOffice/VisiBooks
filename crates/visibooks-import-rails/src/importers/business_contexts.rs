//! Imports Rails `books_business_contexts` into VisiBooks `business_contexts`
//! (issue #114).
//!
//! - Maps Rails integer enums for `status` (`0..=3`), `memory_scope` (`0..=1`),
//!   and `answer_source` (`0..=1`).
//! - Links `api_key_id` through `import_id_map` for `"api_keys"` (leaving
//!   `agent_key_id = NULL` and flagging when missing) and `answered_by_user_id`
//!   through `"users"` (leaving `answered_by = NULL` and flagging when missing).
//! - Validates domain limits (`context_key`, `title`, `question`,
//!   `why_it_matters`, `source_note`, `options <= 6`, `resources <= 20`, and
//!   answered-row completeness).
//! - Uses per-row savepoints so malformed rows or duplicate pending keys are
//!   flagged and skipped without aborting the company import.

use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sqlx::{Acquire, Row};
use uuid::Uuid;
use visibooks_domain::business_context::{
    self, AnswerSource, BusinessContextStatus, MemoryScope, OPTIONS_MAX, RESOURCES_MAX,
};
use visibooks_store::import::UpsertOutcome;
use visibooks_store::new_id;

use crate::ImportContext;
use crate::importers::agent_keys::RAILS_TABLE_API_KEYS;
use crate::importers::people::RAILS_TABLE_USERS;
use crate::importers::{BoxFuture, TableImporter};
use crate::report::TableOutcome;

pub const RAILS_TABLE_BUSINESS_CONTEXTS: &str = "books_business_contexts";

pub struct BusinessContextsImporter;

fn map_rails_status(raw: i32) -> Result<BusinessContextStatus, (&'static str, String)> {
    match raw {
        0 => Ok(BusinessContextStatus::Pending),
        1 => Ok(BusinessContextStatus::Answered),
        2 => Ok(BusinessContextStatus::Dismissed),
        3 => Ok(BusinessContextStatus::Superseded),
        other => Err((
            "unknown_status",
            format!("unrecognized Rails business_context status {other}; skipped"),
        )),
    }
}

fn map_rails_memory_scope(raw: Option<i32>) -> Result<Option<MemoryScope>, (&'static str, String)> {
    match raw {
        None => Ok(None),
        Some(0) => Ok(Some(MemoryScope::Once)),
        Some(1) => Ok(Some(MemoryScope::Entity)),
        Some(other) => Err((
            "unknown_memory_scope",
            format!("unrecognized Rails business_context memory_scope {other}; skipped"),
        )),
    }
}

fn map_rails_answer_source(raw: Option<i32>) -> Result<Option<AnswerSource>, (&'static str, String)> {
    match raw {
        None => Ok(None),
        Some(0) => Ok(Some(AnswerSource::OwnerReview)),
        Some(1) => Ok(Some(AnswerSource::AgentReported)),
        Some(other) => Err((
            "unknown_answer_source",
            format!("unrecognized Rails business_context answer_source {other}; skipped"),
        )),
    }
}

impl TableImporter for BusinessContextsImporter {
    fn table_name(&self) -> &'static str {
        RAILS_TABLE_BUSINESS_CONTEXTS
    }

    fn import<'a>(&'a self, cx: &'a mut ImportContext) -> BoxFuture<'a, anyhow::Result<TableOutcome>> {
        Box::pin(async move {
            let mut outcome = TableOutcome::new(RAILS_TABLE_BUSINESS_CONTEXTS);

            if !cx.rails_table_exists(RAILS_TABLE_BUSINESS_CONTEXTS).await? {
                return Ok(outcome);
            }

            let rows = sqlx::query(
                "SELECT id, api_key_id, answered_by_user_id,
                        context_key, title, question, why_it_matters,
                        options, resources, answer, status,
                        memory_scope, answer_source, source_note,
                        answered_at::timestamptz AS answered_at,
                        dismissed_at::timestamptz AS dismissed_at,
                        created_at::timestamptz AS created_at,
                        updated_at::timestamptz AS updated_at
                 FROM books_business_contexts
                 WHERE owner_type = $1 AND owner_id = $2
                 ORDER BY id",
            )
            .bind(cx.rails_owner_type)
            .bind(cx.rails_company_id)
            .fetch_all(&mut *cx.rails_tx)
            .await?;

            if rows.is_empty() {
                return Ok(outcome);
            }

            let has_api_keys_table = cx.rails_table_exists(RAILS_TABLE_API_KEYS).await?;
            let users_map = cx.load_id_map(RAILS_TABLE_USERS).await?;
            let agent_keys_map = cx.load_id_map(RAILS_TABLE_API_KEYS).await?;
            let existing_map = cx.load_id_map(RAILS_TABLE_BUSINESS_CONTEXTS).await?;

            for row in &rows {
                let rails_id: i64 = row.get("id");
                let rails_api_key_id: Option<i64> = row.get("api_key_id");
                let rails_answered_by: Option<i64> = row.get("answered_by_user_id");
                let raw_context_key: String = row.get("context_key");
                let raw_title: Option<String> = row.get("title");
                let raw_question: String = row.get("question");
                let raw_why: Option<String> = row.get("why_it_matters");
                let options: Value = row.get::<Option<Value>, _>("options").unwrap_or_else(|| json!([]));
                let resources: Value = row.get::<Option<Value>, _>("resources").unwrap_or_else(|| json!([]));
                let raw_answer: Option<String> = row.get("answer");
                let raw_status: i32 = row.get("status");
                let raw_memory_scope: Option<i32> = row.get("memory_scope");
                let raw_answer_source: Option<i32> = row.get("answer_source");
                let raw_source_note: Option<String> = row.get("source_note");
                let answered_at: Option<DateTime<Utc>> = row.get("answered_at");
                let dismissed_at: Option<DateTime<Utc>> = row.get("dismissed_at");
                let created_at: DateTime<Utc> = row.get("created_at");
                let updated_at: DateTime<Utc> = row.get("updated_at");

                let status = match map_rails_status(raw_status) {
                    Ok(s) => s,
                    Err((code, msg)) => {
                        outcome.record_skipped();
                        outcome.flag(rails_id, code, format!("Rails business_context {rails_id}: {msg}"));
                        continue;
                    }
                };
                let memory_scope = match map_rails_memory_scope(raw_memory_scope) {
                    Ok(s) => s,
                    Err((code, msg)) => {
                        outcome.record_skipped();
                        outcome.flag(rails_id, code, format!("Rails business_context {rails_id}: {msg}"));
                        continue;
                    }
                };
                let answer_source = match map_rails_answer_source(raw_answer_source) {
                    Ok(s) => s,
                    Err((code, msg)) => {
                        outcome.record_skipped();
                        outcome.flag(rails_id, code, format!("Rails business_context {rails_id}: {msg}"));
                        continue;
                    }
                };

                let context_key = match business_context::validate_context_key(&raw_context_key) {
                    Ok(k) => k,
                    Err(e) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "invalid_context_key",
                            format!("Rails business_context {rails_id} has invalid context_key ({e}); skipped"),
                        );
                        continue;
                    }
                };
                let title = match business_context::validate_title(raw_title.as_deref()) {
                    Ok(t) => t,
                    Err(e) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "invalid_title",
                            format!("Rails business_context {rails_id} has invalid title ({e}); skipped"),
                        );
                        continue;
                    }
                };
                let question = match business_context::validate_question(&raw_question) {
                    Ok(q) => q,
                    Err(e) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "invalid_question",
                            format!("Rails business_context {rails_id} has invalid question ({e}); skipped"),
                        );
                        continue;
                    }
                };
                let why_it_matters = match business_context::validate_why_it_matters(raw_why.as_deref(), false) {
                    Ok(w) => w,
                    Err(e) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "invalid_why_it_matters",
                            format!("Rails business_context {rails_id} has invalid why_it_matters ({e}); skipped"),
                        );
                        continue;
                    }
                };
                let source_note = match business_context::validate_source_note(raw_source_note.as_deref(), false) {
                    Ok(n) => n,
                    Err(e) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "invalid_source_note",
                            format!("Rails business_context {rails_id} has invalid source_note ({e}); skipped"),
                        );
                        continue;
                    }
                };

                match options.as_array() {
                    Some(arr) if arr.len() <= OPTIONS_MAX => {}
                    _ => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "invalid_options",
                            format!(
                                "Rails business_context {rails_id} options must be an array of at most {OPTIONS_MAX} items; skipped"
                            ),
                        );
                        continue;
                    }
                }
                match resources.as_array() {
                    Some(arr) if arr.len() <= RESOURCES_MAX => {}
                    _ => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "invalid_resources",
                            format!(
                                "Rails business_context {rails_id} resources must be an array of at most {RESOURCES_MAX} items; skipped"
                            ),
                        );
                        continue;
                    }
                }

                let answer = raw_answer
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);

                if status == BusinessContextStatus::Answered
                    && (answer.is_none() || memory_scope.is_none() || answer_source.is_none())
                {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "incomplete_answered_context",
                        format!(
                            "Rails answered business_context {rails_id} is missing answer, memory_scope, or answer_source; skipped"
                        ),
                    );
                    continue;
                }

                let agent_key_id = match rails_api_key_id {
                    Some(kid) => match agent_keys_map.get(&kid).copied() {
                        Some(key_uuid) => Some(key_uuid),
                        None => {
                            if has_api_keys_table {
                                outcome.flag(
                                    rails_id,
                                    "unmapped_agent_key",
                                    format!(
                                        "Rails business_context {rails_id} references api_key {kid} \
                                         which is not in import_id_map; imported with agent_key_id = null"
                                    ),
                                );
                            }
                            None
                        }
                    },
                    None => None,
                };

                let answered_by = match rails_answered_by {
                    Some(uid) => match users_map.get(&uid).copied() {
                        Some(pid) => Some(pid),
                        None => {
                            outcome.flag(
                                rails_id,
                                "unmapped_answered_by",
                                format!(
                                    "Rails business_context {rails_id} references answered_by_user {uid} \
                                     which is not in import_id_map; imported with answered_by = null"
                                ),
                            );
                            None
                        }
                    },
                    None => None,
                };

                let existing_uuid = existing_map.get(&rails_id).copied();
                let mut sp = cx.target_tx.begin().await?;
                let res: anyhow::Result<UpsertOutcome> = async {
                    if let Some(id) = existing_uuid {
                        let current = sqlx::query(
                            "SELECT agent_key_id, context_key, title, question, why_it_matters,
                                    options, resources, answer, status, memory_scope,
                                    answer_source, source_note, answered_by, answered_at, dismissed_at
                             FROM business_contexts
                             WHERE id = $1",
                        )
                        .bind(id)
                        .fetch_optional(&mut *sp)
                        .await?;

                        if let Some(cur) = current {
                            let cur_agent_key_id: Option<Uuid> = cur.get("agent_key_id");
                            let cur_context_key: String = cur.get("context_key");
                            let cur_title: Option<String> = cur.get("title");
                            let cur_question: String = cur.get("question");
                            let cur_why: Option<String> = cur.get("why_it_matters");
                            let cur_options: Value = cur.get("options");
                            let cur_resources: Value = cur.get("resources");
                            let cur_answer: Option<String> = cur.get("answer");
                            let cur_status: String = cur.get("status");
                            let cur_scope: Option<String> = cur.get("memory_scope");
                            let cur_source: Option<String> = cur.get("answer_source");
                            let cur_note: Option<String> = cur.get("source_note");
                            let cur_answered_by: Option<Uuid> = cur.get("answered_by");
                            let cur_answered_at: Option<DateTime<Utc>> = cur.get("answered_at");
                            let cur_dismissed_at: Option<DateTime<Utc>> = cur.get("dismissed_at");

                            if cur_agent_key_id == agent_key_id
                                && cur_context_key == context_key
                                && cur_title == title
                                && cur_question == question
                                && cur_why == why_it_matters
                                && cur_options == options
                                && cur_resources == resources
                                && cur_answer == answer
                                && cur_status == status.as_str()
                                && cur_scope.as_deref() == memory_scope.map(MemoryScope::as_str)
                                && cur_source.as_deref() == answer_source.map(AnswerSource::as_str)
                                && cur_note == source_note
                                && cur_answered_by == answered_by
                                && cur_answered_at == answered_at
                                && cur_dismissed_at == dismissed_at
                            {
                                return Ok(UpsertOutcome::Unchanged);
                            }

                            sqlx::query(
                                "UPDATE business_contexts
                                 SET agent_key_id = $2, context_key = $3, title = $4,
                                     question = $5, why_it_matters = $6, options = $7,
                                     resources = $8, answer = $9, status = $10,
                                     memory_scope = $11, answer_source = $12, source_note = $13,
                                     answered_by = $14, answered_at = $15, dismissed_at = $16,
                                     updated_at = $17
                                 WHERE id = $1",
                            )
                            .bind(id)
                            .bind(agent_key_id)
                            .bind(&context_key)
                            .bind(title.as_deref())
                            .bind(&question)
                            .bind(why_it_matters.as_deref())
                            .bind(&options)
                            .bind(&resources)
                            .bind(answer.as_deref())
                            .bind(status.as_str())
                            .bind(memory_scope.map(MemoryScope::as_str))
                            .bind(answer_source.map(AnswerSource::as_str))
                            .bind(source_note.as_deref())
                            .bind(answered_by)
                            .bind(answered_at)
                            .bind(dismissed_at)
                            .bind(updated_at)
                            .execute(&mut *sp)
                            .await?;

                            return Ok(UpsertOutcome::Updated);
                        }
                    }

                    let id = existing_uuid.unwrap_or_else(new_id);
                    sqlx::query(
                        "INSERT INTO business_contexts (
                             id, company_id, agent_key_id, asked_by_person_id,
                             context_key, title, question, why_it_matters,
                             options, resources, answer, status,
                             memory_scope, answer_source, source_note,
                             answered_by, answered_at, dismissed_by, dismissed_at,
                             created_at, updated_at
                         ) VALUES (
                             $1, $2, $3, NULL,
                             $4, $5, $6, $7,
                             $8, $9, $10, $11,
                             $12, $13, $14,
                             $15, $16, NULL, $17,
                             $18, $19
                         )",
                    )
                    .bind(id)
                    .bind(cx.company_id)
                    .bind(agent_key_id)
                    .bind(&context_key)
                    .bind(title.as_deref())
                    .bind(&question)
                    .bind(why_it_matters.as_deref())
                    .bind(&options)
                    .bind(&resources)
                    .bind(answer.as_deref())
                    .bind(status.as_str())
                    .bind(memory_scope.map(MemoryScope::as_str))
                    .bind(answer_source.map(AnswerSource::as_str))
                    .bind(source_note.as_deref())
                    .bind(answered_by)
                    .bind(answered_at)
                    .bind(dismissed_at)
                    .bind(created_at)
                    .bind(updated_at)
                    .execute(&mut *sp)
                    .await?;

                    sqlx::query(
                        "INSERT INTO import_id_map (company_id, rails_table, rails_id, new_id, imported_at)
                         VALUES ($1, $2, $3, $4, $5)
                         ON CONFLICT (company_id, rails_table, rails_id) DO NOTHING",
                    )
                    .bind(cx.company_id)
                    .bind(RAILS_TABLE_BUSINESS_CONTEXTS)
                    .bind(rails_id)
                    .bind(id)
                    .bind(cx.now)
                    .execute(&mut *sp)
                    .await?;

                    Ok(UpsertOutcome::Inserted)
                }
                .await;

                match res {
                    Ok(upsert) => {
                        sp.commit().await?;
                        outcome.record_upsert(upsert);
                    }
                    Err(e) => {
                        sp.rollback().await?;
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "upsert_failed",
                            format!("failed to import Rails business_context {rails_id}: {e}"),
                        );
                    }
                }
            }

            Ok(outcome)
        })
    }
}
