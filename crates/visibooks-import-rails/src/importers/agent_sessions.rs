//! Imports Rails `books_agent_sessions` into VisiBooks `agent_sessions`.
//!
//! - Maps `user_id` through `import_id_map` for `"users"`; if a referenced user
//!   was not imported, flags `unmapped_user` and imports with `person_id = NULL`.
//! - Validates `agent`, `client`, `status`, `external_session_id`, `summary`,
//!   `decisions`, `open_items`, `change_summary`, `turns`, and `tool_calls`
//!   with the same domain rules enforced by live commands.
//! - Bad rows are flagged and skipped without aborting the company import.

use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sqlx::{Acquire, Row};
use uuid::Uuid;
use visibooks_domain::agent_session::{self, AgentKind, SessionClient, SessionStatus};
use visibooks_store::import::UpsertOutcome;
use visibooks_store::new_id;

use crate::ImportContext;
use crate::importers::people::RAILS_TABLE_USERS;
use crate::importers::{BoxFuture, TableImporter};
use crate::report::TableOutcome;

pub const RAILS_TABLE_AGENT_SESSIONS: &str = "books_agent_sessions";

pub struct AgentSessionsImporter;

fn parse_string_list(raw: Option<Value>, field: &str) -> Result<Vec<String>, String> {
    match raw {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => {
            let mut out = Vec::with_capacity(items.len());
            for (idx, item) in items.into_iter().enumerate() {
                match item {
                    Value::String(s) => out.push(s),
                    other => {
                        return Err(format!("{field}[{idx}] must be a string, got {other}"));
                    }
                }
            }
            Ok(out)
        }
        Some(_) => Err(format!("{field} must be a JSON array of strings")),
    }
}

impl TableImporter for AgentSessionsImporter {
    fn table_name(&self) -> &'static str {
        RAILS_TABLE_AGENT_SESSIONS
    }

    fn import<'a>(&'a self, cx: &'a mut ImportContext) -> BoxFuture<'a, anyhow::Result<TableOutcome>> {
        Box::pin(async move {
            let mut outcome = TableOutcome::new(RAILS_TABLE_AGENT_SESSIONS);

            if !cx.rails_table_exists(RAILS_TABLE_AGENT_SESSIONS).await? {
                return Ok(outcome);
            }

            let rows = sqlx::query(
                "SELECT id, user_id, agent, client, status, external_session_id,
                        started_at::timestamptz AS started_at,
                        ended_at::timestamptz AS ended_at,
                        summary, decisions, open_items, change_summary,
                        turns, tool_calls,
                        created_at::timestamptz AS created_at,
                        updated_at::timestamptz AS updated_at
                 FROM books_agent_sessions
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

            let users_map = cx.load_id_map(RAILS_TABLE_USERS).await?;
            let existing_map = cx.load_id_map(RAILS_TABLE_AGENT_SESSIONS).await?;

            for row in &rows {
                let rails_id: i64 = row.get("id");
                let rails_user_id: Option<i64> = row.get("user_id");
                let raw_agent: String = row.get("agent");
                let raw_client: String = row.get("client");
                let raw_status: String = row.get("status");
                let raw_external_id: Option<String> = row.get("external_session_id");
                let started_at: DateTime<Utc> = row.get("started_at");
                let ended_at: Option<DateTime<Utc>> = row.get("ended_at");
                let raw_summary: Option<String> = row.get("summary");
                let raw_decisions: Option<Value> = row.get("decisions");
                let raw_open_items: Option<Value> = row.get("open_items");
                let raw_change_summary: Value = row
                    .get::<Option<Value>, _>("change_summary")
                    .unwrap_or_else(|| json!({}));
                let raw_turns: i32 = row.get("turns");
                let raw_tool_calls: i32 = row.get("tool_calls");
                let created_at: DateTime<Utc> = row.get("created_at");
                let updated_at: DateTime<Utc> = row.get("updated_at");

                let agent = match AgentKind::parse(raw_agent.trim()) {
                    Some(a) => a,
                    None => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "invalid_agent",
                            format!("Rails agent_session {rails_id} has unrecognized agent {raw_agent:?}; skipped"),
                        );
                        continue;
                    }
                };

                let client = match SessionClient::parse(raw_client.trim()) {
                    Some(c) => c,
                    None => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "invalid_client",
                            format!("Rails agent_session {rails_id} has unrecognized client {raw_client:?}; skipped"),
                        );
                        continue;
                    }
                };

                let status = match SessionStatus::parse(raw_status.trim()) {
                    Some(s) => s,
                    None => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "invalid_status",
                            format!("Rails agent_session {rails_id} has unrecognized status {raw_status:?}; skipped"),
                        );
                        continue;
                    }
                };

                let external_session_id = match agent_session::normalize_external_session_id(raw_external_id.as_deref())
                {
                    Ok(v) => v,
                    Err(e) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            e.code(),
                            format!("Rails agent_session {rails_id}: {e}; skipped"),
                        );
                        continue;
                    }
                };

                let summary = match raw_summary {
                    None => None,
                    Some(s) => match agent_session::validate_summary(&s) {
                        Ok(valid) => Some(valid),
                        Err(e) => {
                            outcome.record_skipped();
                            outcome.flag(
                                rails_id,
                                e.code(),
                                format!("Rails agent_session {rails_id}: {e}; skipped"),
                            );
                            continue;
                        }
                    },
                };

                let decisions = match parse_string_list(raw_decisions, "decisions") {
                    Ok(items) => match agent_session::validate_decisions(items) {
                        Ok(valid) => valid,
                        Err(e) => {
                            outcome.record_skipped();
                            outcome.flag(
                                rails_id,
                                e.code(),
                                format!("Rails agent_session {rails_id}: {e}; skipped"),
                            );
                            continue;
                        }
                    },
                    Err(msg) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "invalid_decisions",
                            format!("Rails agent_session {rails_id}: {msg}; skipped"),
                        );
                        continue;
                    }
                };

                let open_items = match parse_string_list(raw_open_items, "open_items") {
                    Ok(items) => match agent_session::validate_open_items(items) {
                        Ok(valid) => valid,
                        Err(e) => {
                            outcome.record_skipped();
                            outcome.flag(
                                rails_id,
                                e.code(),
                                format!("Rails agent_session {rails_id}: {e}; skipped"),
                            );
                            continue;
                        }
                    },
                    Err(msg) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "invalid_open_items",
                            format!("Rails agent_session {rails_id}: {msg}; skipped"),
                        );
                        continue;
                    }
                };

                let change_summary = match agent_session::validate_change_summary(raw_change_summary) {
                    Ok(valid) => valid,
                    Err(e) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            e.code(),
                            format!("Rails agent_session {rails_id}: {e}; skipped"),
                        );
                        continue;
                    }
                };

                let turns = match agent_session::validate_turns(raw_turns) {
                    Ok(v) => v,
                    Err(e) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            e.code(),
                            format!("Rails agent_session {rails_id}: {e}; skipped"),
                        );
                        continue;
                    }
                };

                let tool_calls = match agent_session::validate_tool_calls(raw_tool_calls) {
                    Ok(v) => v,
                    Err(e) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            e.code(),
                            format!("Rails agent_session {rails_id}: {e}; skipped"),
                        );
                        continue;
                    }
                };

                let person_id = match rails_user_id {
                    Some(uid) => match users_map.get(&uid).copied() {
                        Some(pid) => Some(pid),
                        None => {
                            outcome.flag(
                                rails_id,
                                "unmapped_user",
                                format!(
                                    "Rails agent_session {rails_id} references user {uid} \
                                     which is not in import_id_map; imported with person_id = null"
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
                            "SELECT person_id, agent, client, status, external_session_id,
                                    started_at, ended_at, summary, decisions, open_items,
                                    change_summary, turns, tool_calls
                             FROM agent_sessions
                             WHERE id = $1",
                        )
                        .bind(id)
                        .fetch_optional(&mut *sp)
                        .await?;

                        if let Some(cur) = current {
                            let cur_person_id: Option<Uuid> = cur.get("person_id");
                            let cur_agent: String = cur.get("agent");
                            let cur_client: String = cur.get("client");
                            let cur_status: String = cur.get("status");
                            let cur_external_id: Option<String> = cur.get("external_session_id");
                            let cur_started_at: DateTime<Utc> = cur.get("started_at");
                            let cur_ended_at: Option<DateTime<Utc>> = cur.get("ended_at");
                            let cur_summary: Option<String> = cur.get("summary");
                            let cur_decisions: Vec<String> = cur.get("decisions");
                            let cur_open_items: Vec<String> = cur.get("open_items");
                            let cur_change_summary: Value = cur.get("change_summary");
                            let cur_turns: i32 = cur.get("turns");
                            let cur_tool_calls: i32 = cur.get("tool_calls");

                            if cur_person_id == person_id
                                && cur_agent == agent.as_str()
                                && cur_client == client.as_str()
                                && cur_status == status.as_str()
                                && cur_external_id == external_session_id
                                && cur_started_at == started_at
                                && cur_ended_at == ended_at
                                && cur_summary == summary
                                && cur_decisions == decisions
                                && cur_open_items == open_items
                                && cur_change_summary == change_summary
                                && cur_turns == turns
                                && cur_tool_calls == tool_calls
                            {
                                return Ok(UpsertOutcome::Unchanged);
                            }

                            sqlx::query(
                                "UPDATE agent_sessions
                                 SET person_id = $2, agent = $3, client = $4, status = $5,
                                     external_session_id = $6, started_at = $7, ended_at = $8,
                                     summary = $9, decisions = $10, open_items = $11,
                                     change_summary = $12, turns = $13, tool_calls = $14,
                                     updated_at = $15
                                 WHERE id = $1",
                            )
                            .bind(id)
                            .bind(person_id)
                            .bind(agent.as_str())
                            .bind(client.as_str())
                            .bind(status.as_str())
                            .bind(external_session_id.as_deref())
                            .bind(started_at)
                            .bind(ended_at)
                            .bind(summary.as_deref())
                            .bind(&decisions)
                            .bind(&open_items)
                            .bind(&change_summary)
                            .bind(turns)
                            .bind(tool_calls)
                            .bind(updated_at)
                            .execute(&mut *sp)
                            .await?;

                            return Ok(UpsertOutcome::Updated);
                        }
                    }

                    let id = existing_uuid.unwrap_or_else(new_id);
                    sqlx::query(
                        "INSERT INTO agent_sessions (
                             id, company_id, person_id, agent, client, status,
                             external_session_id, started_at, ended_at, summary,
                             decisions, open_items, change_summary, turns, tool_calls,
                             created_at, updated_at
                         ) VALUES (
                             $1, $2, $3, $4, $5, $6,
                             $7, $8, $9, $10,
                             $11, $12, $13, $14, $15,
                             $16, $17
                         )",
                    )
                    .bind(id)
                    .bind(cx.company_id)
                    .bind(person_id)
                    .bind(agent.as_str())
                    .bind(client.as_str())
                    .bind(status.as_str())
                    .bind(external_session_id.as_deref())
                    .bind(started_at)
                    .bind(ended_at)
                    .bind(summary.as_deref())
                    .bind(&decisions)
                    .bind(&open_items)
                    .bind(&change_summary)
                    .bind(turns)
                    .bind(tool_calls)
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
                    .bind(RAILS_TABLE_AGENT_SESSIONS)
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
                            format!("failed to import Rails agent_session {rails_id}: {e}"),
                        );
                    }
                }
            }

            Ok(outcome)
        })
    }
}
