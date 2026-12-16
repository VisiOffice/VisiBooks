//! Imports Rails `books_agent_proposals` into VisiBooks `agent_proposals`.
//!
//! - `journal_entry` proposals (including `entry_type: closing`): imports both
//!   `pending` and decided (`approved`, `rejected`, `failed`) rows. Translates
//!   Rails `journal_entry` payloads (`account_id` bigint +
//!   `debit_minor`/`credit_minor`) into VisiBooks payloads (`account_id` UUID +
//!   `side`/`amount`) so pending proposals can be approved via
//!   `proposal.approve` after cutover.
//! - `reversal` proposals: imports both `pending` and decided rows. Remaps
//!   `payload.journal_entry_id` (and `result.reversed_entry_id` /
//!   `result.reversal_entry_id`) through `import_id_map` so pending reversals
//!   can be approved via `proposal.approve` after cutover.
//! - Other Rails kinds (`automation`, `vendor_workflow`, `categorization`,
//!   etc.): imported as decided history only; `pending` rows of unsupported
//!   kinds are flagged and skipped.
//! - Rails `expired` status (enum `3`, unused in Rails and dropped in
//!   VisiBooks) is flagged and skipped.
//! - `proposed_by` is linked through `import_id_map` for `"api_keys"` when the
//!   Rails `api_key_id` was imported into VisiBooks `agent_keys`, and left NULL
//!   otherwise.
//! - Bad rows are flagged and skipped without aborting the company import.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use serde_json::{Map, Value, json};
use sqlx::{Acquire, Row};
use uuid::Uuid;
use visibooks_domain::proposal::{self, ProposalStatus};
use visibooks_store::import::UpsertOutcome;
use visibooks_store::new_id;

use crate::ImportContext;
use crate::importers::agent_keys::RAILS_TABLE_API_KEYS;
use crate::importers::journal_entries::{RAILS_TABLE_ACCOUNTS, RAILS_TABLE_JOURNAL_ENTRIES};
use crate::importers::people::RAILS_TABLE_USERS;
use crate::importers::{BoxFuture, TableImporter};
use crate::report::TableOutcome;

pub const RAILS_TABLE_AGENT_PROPOSALS: &str = "books_agent_proposals";

pub struct AgentProposalsImporter;

fn map_rails_status(raw: i32) -> Result<ProposalStatus, (&'static str, String)> {
    match raw {
        0 => Ok(ProposalStatus::Pending),
        1 => Ok(ProposalStatus::Approved),
        2 => Ok(ProposalStatus::Rejected),
        3 => Err((
            "unsupported_expired_status",
            "Rails status 'expired' (3) was dropped in VisiBooks; skipped".into(),
        )),
        4 => Ok(ProposalStatus::Failed),
        other => Err((
            "unknown_status",
            format!("unrecognized Rails agent_proposal status {other}; skipped"),
        )),
    }
}

/// Translates a Rails `journal_entry` proposal payload into a VisiBooks
/// `journal.create` input payload.
fn translate_journal_entry_payload(
    raw: &Value,
    accounts_map: &HashMap<i64, Uuid>,
) -> Result<Value, (&'static str, String)> {
    let obj = raw
        .as_object()
        .ok_or(("invalid_payload", "journal_entry payload is not a JSON object".into()))?;

    let entry_date = obj
        .get("entry_date")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or(("invalid_payload", "journal_entry payload missing entry_date".into()))?;

    let entry_type = match obj.get("entry_type").and_then(Value::as_str).unwrap_or("standard") {
        "standard" => "standard",
        "adjusting" => "adjusting",
        "closing" => "closing",
        other => {
            return Err((
                "invalid_entry_type",
                format!("unsupported journal_entry entry_type '{other}'"),
            ));
        }
    };

    let raw_lines = obj
        .get("lines")
        .and_then(Value::as_array)
        .filter(|arr| arr.len() >= 2)
        .ok_or((
            "invalid_payload",
            "journal_entry payload must contain at least 2 lines".into(),
        ))?;

    let mut translated_lines = Vec::with_capacity(raw_lines.len());
    for (idx, line) in raw_lines.iter().enumerate() {
        let lobj = line.as_object().ok_or((
            "invalid_payload",
            format!("journal_entry line {} is not a JSON object", idx + 1),
        ))?;

        let rails_account_id = lobj.get("account_id").and_then(Value::as_i64).ok_or((
            "invalid_payload",
            format!("journal_entry line {} missing integer account_id", idx + 1),
        ))?;

        let account_uuid = accounts_map.get(&rails_account_id).copied().ok_or((
            "missing_account",
            format!(
                "journal_entry line {} references account {rails_account_id} which is not in import_id_map",
                idx + 1
            ),
        ))?;

        let debit = lobj.get("debit_minor").and_then(Value::as_i64).unwrap_or(0);
        let credit = lobj.get("credit_minor").and_then(Value::as_i64).unwrap_or(0);
        let (side, amount) = match (debit > 0, credit > 0) {
            (true, false) => ("debit", debit),
            (false, true) => ("credit", credit),
            _ => {
                return Err((
                    "invalid_line_amount",
                    format!(
                        "journal_entry line {} has invalid amounts (debit_minor={debit}, credit_minor={credit})",
                        idx + 1
                    ),
                ));
            }
        };

        let mut line_map = Map::new();
        line_map.insert("account_id".into(), json!(account_uuid));
        line_map.insert("side".into(), json!(side));
        line_map.insert("amount".into(), json!(amount));
        if let Some(memo) = lobj.get("memo").and_then(Value::as_str).map(str::trim)
            && !memo.is_empty()
        {
            line_map.insert("memo".into(), json!(memo));
        }
        if let Some(pos) = lobj.get("position").and_then(Value::as_i64) {
            line_map.insert("position".into(), json!(pos));
        }
        translated_lines.push(Value::Object(line_map));
    }

    let mut out = Map::new();
    out.insert("entry_date".into(), json!(entry_date));
    out.insert("entry_type".into(), json!(entry_type));
    if let Some(memo) = obj.get("memo").and_then(Value::as_str).map(str::trim)
        && !memo.is_empty()
    {
        out.insert("memo".into(), json!(memo));
    }
    out.insert("lines".into(), Value::Array(translated_lines));
    Ok(Value::Object(out))
}

/// Translates a Rails `reversal` proposal payload (`{ "journal_entry_id": bigint }`)
/// into a VisiBooks reversal proposal payload (`{ "journal_entry_id": uuid }`).
fn translate_reversal_payload(raw: &Value, entries_map: &HashMap<i64, Uuid>) -> Result<Value, (&'static str, String)> {
    let obj = raw
        .as_object()
        .ok_or(("invalid_payload", "reversal payload is not a JSON object".into()))?;
    let rails_entry_id = obj.get("journal_entry_id").and_then(Value::as_i64).ok_or((
        "invalid_payload",
        "reversal payload missing integer journal_entry_id".into(),
    ))?;
    let entry_uuid = entries_map.get(&rails_entry_id).copied().ok_or((
        "missing_journal_entry",
        format!("reversal payload references journal_entry {rails_entry_id} which is not in import_id_map"),
    ))?;
    Ok(json!({ "journal_entry_id": entry_uuid }))
}

/// Remaps integer journal entry id fields (`journal_entry_id`,
/// `reversed_entry_id`, `reversal_entry_id`) inside `result` through
/// `entries_map` when present. Returns flags for any referenced entry not found
/// in `entries_map`.
fn remap_result(raw: Value, entries_map: &HashMap<i64, Uuid>) -> (Value, Vec<(&'static str, String)>) {
    let Value::Object(mut map) = raw else {
        return (json!({}), Vec::new());
    };
    let mut flags = Vec::new();
    for field in ["journal_entry_id", "reversed_entry_id", "reversal_entry_id"] {
        if let Some(rails_entry_id) = map.get(field).and_then(Value::as_i64) {
            if let Some(entry_uuid) = entries_map.get(&rails_entry_id).copied() {
                map.insert(field.into(), json!(entry_uuid));
            } else {
                flags.push((
                    "unmapped_result_journal_entry",
                    format!(
                        "result.{field} references journal_entry {rails_entry_id} which is not in import_id_map; preserved original id"
                    ),
                ));
            }
        }
    }
    (Value::Object(map), flags)
}

impl TableImporter for AgentProposalsImporter {
    fn table_name(&self) -> &'static str {
        RAILS_TABLE_AGENT_PROPOSALS
    }

    fn import<'a>(&'a self, cx: &'a mut ImportContext) -> BoxFuture<'a, anyhow::Result<TableOutcome>> {
        Box::pin(async move {
            let mut outcome = TableOutcome::new(RAILS_TABLE_AGENT_PROPOSALS);

            if !cx.rails_table_exists(RAILS_TABLE_AGENT_PROPOSALS).await? {
                return Ok(outcome);
            }

            let rows = sqlx::query(
                "SELECT id, api_key_id, verb, title, rationale, payload, preview, status, result,
                        reviewed_by_user_id,
                        reviewed_at::timestamptz AS reviewed_at,
                        executed_at::timestamptz AS executed_at,
                        created_at::timestamptz AS created_at,
                        updated_at::timestamptz AS updated_at
                 FROM books_agent_proposals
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
            let accounts_map = cx.load_id_map(RAILS_TABLE_ACCOUNTS).await?;
            let entries_map = cx.load_id_map(RAILS_TABLE_JOURNAL_ENTRIES).await?;
            let existing_map = cx.load_id_map(RAILS_TABLE_AGENT_PROPOSALS).await?;

            for row in &rows {
                let rails_id: i64 = row.get("id");
                let rails_api_key_id: Option<i64> = row.get("api_key_id");
                let raw_verb: String = row.get("verb");
                let raw_title: Option<String> = row.get("title");
                let raw_rationale: String = row.get("rationale");
                let raw_payload: Value = row.get::<Option<Value>, _>("payload").unwrap_or_else(|| json!({}));
                let preview: Value = row.get::<Option<Value>, _>("preview").unwrap_or_else(|| json!({}));
                let raw_status: i32 = row.get("status");
                let raw_result: Value = row.get::<Option<Value>, _>("result").unwrap_or_else(|| json!({}));
                let rails_reviewer_id: Option<i64> = row.get("reviewed_by_user_id");
                let reviewed_at: Option<DateTime<Utc>> = row.get("reviewed_at");
                let executed_at: Option<DateTime<Utc>> = row.get("executed_at");
                let created_at: DateTime<Utc> = row.get("created_at");
                let updated_at: DateTime<Utc> = row.get("updated_at");

                let status = match map_rails_status(raw_status) {
                    Ok(s) => s,
                    Err((code, msg)) => {
                        outcome.record_skipped();
                        outcome.flag(rails_id, code, format!("Rails agent_proposal {rails_id}: {msg}"));
                        continue;
                    }
                };

                let kind = raw_verb.trim();
                if !proposal::is_valid_kind_name(kind) {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "invalid_kind",
                        format!("Rails agent_proposal {rails_id} has invalid verb {raw_verb:?}; skipped"),
                    );
                    continue;
                }

                if !matches!(kind, "journal_entry" | "reversal") && status.is_pending() {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "unsupported_pending_kind",
                        format!(
                            "Rails pending agent_proposal {rails_id} has kind '{kind}' which is not supported for execution; skipped"
                        ),
                    );
                    continue;
                }

                let rationale = match proposal::validate_rationale(&raw_rationale) {
                    Ok(r) => r,
                    Err(e) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "invalid_rationale",
                            format!("Rails agent_proposal {rails_id} has invalid rationale ({e}); skipped"),
                        );
                        continue;
                    }
                };

                let title = proposal::normalize_title(raw_title.as_deref());

                let translated_res = match kind {
                    "journal_entry" => Some(translate_journal_entry_payload(&raw_payload, &accounts_map)),
                    "reversal" => Some(translate_reversal_payload(&raw_payload, &entries_map)),
                    _ => None,
                };
                let payload = match translated_res {
                    Some(Ok(translated)) => translated,
                    Some(Err((code, msg))) if status.is_pending() => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            code,
                            format!("Rails agent_proposal {rails_id}: {msg}; skipped"),
                        );
                        continue;
                    }
                    Some(Err((code, msg))) => {
                        // Decided historical proposal: keep audit record even if payload
                        // cannot be translated into an executable input.
                        outcome.flag(
                            rails_id,
                            code,
                            format!("Rails decided agent_proposal {rails_id}: {msg}; preserved raw payload as history"),
                        );
                        raw_payload
                    }
                    None => raw_payload,
                };

                let (result, result_flags) = remap_result(raw_result, &entries_map);
                for (code, msg) in result_flags {
                    outcome.flag(rails_id, code, format!("Rails agent_proposal {rails_id}: {msg}"));
                }

                let proposed_by = match rails_api_key_id {
                    Some(kid) => match agent_keys_map.get(&kid).copied() {
                        Some(key_uuid) => Some(key_uuid),
                        None => {
                            if has_api_keys_table {
                                outcome.flag(
                                    rails_id,
                                    "unmapped_agent_key",
                                    format!(
                                        "Rails agent_proposal {rails_id} references api_key {kid} \
                                         which is not in import_id_map; imported with proposed_by = null"
                                    ),
                                );
                            }
                            None
                        }
                    },
                    None => None,
                };

                let reviewed_by = match rails_reviewer_id {
                    Some(uid) => match users_map.get(&uid).copied() {
                        Some(pid) => Some(pid),
                        None => {
                            outcome.flag(
                                rails_id,
                                "unmapped_reviewer",
                                format!(
                                    "Rails agent_proposal {rails_id} references reviewer user {uid} \
                                     which is not in import_id_map; imported with reviewed_by = null"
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
                            "SELECT kind, title, rationale, payload, preview, status, result,
                                    proposed_by, reviewed_by, reviewed_at, executed_at
                             FROM agent_proposals
                             WHERE id = $1",
                        )
                        .bind(id)
                        .fetch_optional(&mut *sp)
                        .await?;

                        if let Some(cur) = current {
                            let cur_kind: String = cur.get("kind");
                            let cur_title: Option<String> = cur.get("title");
                            let cur_rationale: String = cur.get("rationale");
                            let cur_payload: Value = cur.get("payload");
                            let cur_preview: Value = cur.get("preview");
                            let cur_status: String = cur.get("status");
                            let cur_result: Value = cur.get("result");
                            let cur_proposed_by: Option<Uuid> = cur.get("proposed_by");
                            let cur_reviewed_by: Option<Uuid> = cur.get("reviewed_by");
                            let cur_reviewed_at: Option<DateTime<Utc>> = cur.get("reviewed_at");
                            let cur_executed_at: Option<DateTime<Utc>> = cur.get("executed_at");

                            if cur_kind == kind
                                && cur_title == title
                                && cur_rationale == rationale
                                && cur_payload == payload
                                && cur_preview == preview
                                && cur_status == status.as_str()
                                && cur_result == result
                                && cur_proposed_by == proposed_by
                                && cur_reviewed_by == reviewed_by
                                && cur_reviewed_at == reviewed_at
                                && cur_executed_at == executed_at
                            {
                                return Ok(UpsertOutcome::Unchanged);
                            }

                            sqlx::query(
                                "UPDATE agent_proposals
                                 SET kind = $2, title = $3, rationale = $4, payload = $5,
                                     preview = $6, status = $7, result = $8,
                                     proposed_by = $9, reviewed_by = $10, reviewed_at = $11,
                                     executed_at = $12, updated_at = $13
                                 WHERE id = $1",
                            )
                            .bind(id)
                            .bind(kind)
                            .bind(title.as_deref())
                            .bind(&rationale)
                            .bind(&payload)
                            .bind(&preview)
                            .bind(status.as_str())
                            .bind(&result)
                            .bind(proposed_by)
                            .bind(reviewed_by)
                            .bind(reviewed_at)
                            .bind(executed_at)
                            .bind(updated_at)
                            .execute(&mut *sp)
                            .await?;

                            return Ok(UpsertOutcome::Updated);
                        }
                    }

                    let id = existing_uuid.unwrap_or_else(new_id);
                    sqlx::query(
                        "INSERT INTO agent_proposals (
                             id, company_id, kind, title, rationale, payload, preview,
                             status, result, proposed_by, reviewed_by, reviewed_at, executed_at,
                             created_at, updated_at
                         ) VALUES (
                             $1, $2, $3, $4, $5, $6, $7,
                             $8, $9, $10, $11, $12, $13,
                             $14, $15
                         )",
                    )
                    .bind(id)
                    .bind(cx.company_id)
                    .bind(kind)
                    .bind(title.as_deref())
                    .bind(&rationale)
                    .bind(&payload)
                    .bind(&preview)
                    .bind(status.as_str())
                    .bind(&result)
                    .bind(proposed_by)
                    .bind(reviewed_by)
                    .bind(reviewed_at)
                    .bind(executed_at)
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
                    .bind(RAILS_TABLE_AGENT_PROPOSALS)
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
                            format!("failed to import Rails agent_proposal {rails_id}: {e}"),
                        );
                    }
                }
            }

            Ok(outcome)
        })
    }
}
