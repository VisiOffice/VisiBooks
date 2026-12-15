//! Imports Rails `books_opening_balance_versions` into VisiBooks
//! `opening_balance_versions`.
//!
//! Together with `SettingsImporter` (`books_settings.ledger_start_date`) and
//! `JournalEntriesImporter` (`books_journal_entries` with `kind = 'opening'`),
//! this covers all opening-balance state from Rails. Bad rows are skipped and
//! flagged without aborting the company import.

use std::collections::HashMap;

use anyhow::bail;
use chrono::{DateTime, NaiveDate, Utc};
use serde_json::Value;
use sqlx::{Acquire, PgConnection, Row};
use uuid::Uuid;
use visibooks_domain::opening_balance::{
    END_REASON_REPLACED, END_REASON_RESET, OpeningBalanceSource, VersionLifecycleStatus,
};
use visibooks_store::import::UpsertOutcome;
use visibooks_store::new_id;

use crate::ImportContext;
use crate::importers::journal_entries::{RAILS_TABLE_ACCOUNTS, RAILS_TABLE_JOURNAL_ENTRIES, RAILS_TABLE_JOURNAL_LINES};
use crate::importers::people::RAILS_TABLE_USERS;
use crate::importers::{BoxFuture, TableImporter};
use crate::report::TableOutcome;

pub const RAILS_TABLE_OPENING_BALANCE_VERSIONS: &str = "books_opening_balance_versions";

fn translate_lifecycle_status(raw: i32) -> Option<VersionLifecycleStatus> {
    Some(match raw {
        0 => VersionLifecycleStatus::Active,
        1 => VersionLifecycleStatus::Superseded,
        2 => VersionLifecycleStatus::Reset,
        _ => return None,
    })
}

/// Rewrites Rails integer `account_id` and `journal_line_reference_id` entries
/// inside `snapshot.lines` to their mapped VisiBooks UUIDs when present in
/// `import_id_map`.
fn remap_snapshot_ids(mut snapshot: Value, account_map: &HashMap<i64, Uuid>, line_map: &HashMap<i64, Uuid>) -> Value {
    if let Some(lines) = snapshot.get_mut("lines").and_then(Value::as_array_mut) {
        for line in lines {
            if let Some(obj) = line.as_object_mut() {
                if let Some(rails_aid) = obj.get("account_id").and_then(Value::as_i64)
                    && let Some(mapped) = account_map.get(&rails_aid)
                {
                    obj.insert("account_id".into(), Value::String(mapped.to_string()));
                }
                if let Some(rails_lid) = obj.get("journal_line_reference_id").and_then(Value::as_i64)
                    && let Some(mapped) = line_map.get(&rails_lid)
                {
                    obj.insert("journal_line_reference_id".into(), Value::String(mapped.to_string()));
                }
            }
        }
    }
    snapshot
}

async fn record_id_on_conn(
    conn: &mut PgConnection,
    company_id: Uuid,
    rails_table: &str,
    rails_id: i64,
    mapped_id: Uuid,
    at: DateTime<Utc>,
) -> anyhow::Result<()> {
    let res = sqlx::query(
        "INSERT INTO import_id_map (company_id, rails_table, rails_id, new_id, imported_at)
         VALUES ($1, $2, $3, $4, $5)
         ON CONFLICT (company_id, rails_table, rails_id) DO NOTHING",
    )
    .bind(company_id)
    .bind(rails_table)
    .bind(rails_id)
    .bind(mapped_id)
    .bind(at)
    .execute(&mut *conn)
    .await?;

    if res.rows_affected() == 0 {
        let existing: Option<Uuid> = sqlx::query_scalar(
            "SELECT new_id FROM import_id_map
             WHERE company_id = $1 AND rails_table = $2 AND rails_id = $3",
        )
        .bind(company_id)
        .bind(rails_table)
        .bind(rails_id)
        .fetch_optional(&mut *conn)
        .await?;
        if let Some(existing) = existing
            && existing != mapped_id
        {
            bail!(
                "import_id_map conflict for ({rails_table}, {rails_id}) in company {company_id}: \
                 existing {existing}, attempted {mapped_id}"
            );
        }
    }
    Ok(())
}

pub struct OpeningBalanceVersionsImporter;

impl TableImporter for OpeningBalanceVersionsImporter {
    fn table_name(&self) -> &'static str {
        RAILS_TABLE_OPENING_BALANCE_VERSIONS
    }

    fn import<'a>(&'a self, cx: &'a mut ImportContext) -> BoxFuture<'a, anyhow::Result<TableOutcome>> {
        Box::pin(async move {
            let mut outcome = TableOutcome::new(RAILS_TABLE_OPENING_BALANCE_VERSIONS);

            if !cx.rails_table_exists(RAILS_TABLE_OPENING_BALANCE_VERSIONS).await? {
                return Ok(outcome);
            }

            let rows = sqlx::query(
                "SELECT id,
                        version_number,
                        ledger_start_date,
                        journal_entry_reference_id,
                        source,
                        lifecycle_status,
                        created_by_user_id,
                        ended_by_user_id,
                        ended_at::timestamptz AS ended_at,
                        end_reason,
                        supersedes_id,
                        snapshot,
                        evidence,
                        created_at::timestamptz AS created_at
                 FROM books_opening_balance_versions
                 WHERE owner_type = $1 AND owner_id = $2
                 ORDER BY version_number ASC, id ASC",
            )
            .bind(cx.rails_owner_type)
            .bind(cx.rails_company_id)
            .fetch_all(&mut *cx.rails_tx)
            .await?;

            if rows.is_empty() {
                return Ok(outcome);
            }

            let user_map = cx.load_id_map(RAILS_TABLE_USERS).await?;
            let entry_map = cx.load_id_map(RAILS_TABLE_JOURNAL_ENTRIES).await?;
            let line_map = cx.load_id_map(RAILS_TABLE_JOURNAL_LINES).await?;
            let account_map = cx.load_id_map(RAILS_TABLE_ACCOUNTS).await?;
            let mut version_map = cx.load_id_map(RAILS_TABLE_OPENING_BALANCE_VERSIONS).await?;

            for row in &rows {
                let rails_id: i64 = row.get("id");
                let version_number: i32 = row.get("version_number");
                let ledger_start_date: NaiveDate = row.get("ledger_start_date");
                let rails_entry_ref_id: Option<i64> = row.get("journal_entry_reference_id");
                let raw_source: String = row.get("source");
                let raw_lifecycle: i32 = row.get("lifecycle_status");
                let rails_created_by: Option<i64> = row.get("created_by_user_id");
                let rails_ended_by: Option<i64> = row.get("ended_by_user_id");
                let raw_ended_at: Option<DateTime<Utc>> = row.get("ended_at");
                let raw_end_reason: Option<String> = row.get("end_reason");
                let rails_supersedes_id: Option<i64> = row.get("supersedes_id");
                let raw_snapshot: Value = row.get("snapshot");
                let evidence: Value = row.get("evidence");
                let created_at: DateTime<Utc> = row.get("created_at");

                if version_number < 1 {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "invalid_version_number",
                        format!(
                            "Rails opening_balance_version {rails_id} has invalid version_number {version_number}; skipped"
                        ),
                    );
                    continue;
                }

                let Some(source) = OpeningBalanceSource::parse(&raw_source) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "unknown_source",
                        format!("Rails opening_balance_version {rails_id} has unknown source {raw_source:?}; skipped"),
                    );
                    continue;
                };

                let Some(lifecycle_status) = translate_lifecycle_status(raw_lifecycle) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "unknown_lifecycle_status",
                        format!(
                            "Rails opening_balance_version {rails_id} has unknown lifecycle_status {raw_lifecycle}; skipped"
                        ),
                    );
                    continue;
                };

                let created_by = match rails_created_by {
                    Some(uid) => match user_map.get(&uid).copied() {
                        Some(pid) => Some(pid),
                        None => {
                            outcome.flag(
                                rails_id,
                                "missing_created_by",
                                format!(
                                    "Rails opening_balance_version {rails_id} references created_by_user_id={uid} \
                                     which was not found in imported users; created_by set to null"
                                ),
                            );
                            None
                        }
                    },
                    None => None,
                };

                let journal_entry_reference_id = match rails_entry_ref_id {
                    Some(eid) => match entry_map.get(&eid).copied() {
                        Some(mapped) => Some(mapped),
                        None => {
                            outcome.flag(
                                rails_id,
                                "unmapped_journal_entry_reference",
                                format!(
                                    "Rails opening_balance_version {rails_id} references journal_entry_reference_id={eid} \
                                     which was not found in imported journal entries; cleared"
                                ),
                            );
                            None
                        }
                    },
                    None => None,
                };

                let supersedes_id = match rails_supersedes_id {
                    Some(sid) if sid == rails_id => {
                        outcome.flag(
                            rails_id,
                            "self_supersedes",
                            format!("Rails opening_balance_version {rails_id} supersedes itself; cleared"),
                        );
                        None
                    }
                    Some(sid) => match version_map.get(&sid).copied() {
                        Some(mapped) => Some(mapped),
                        None => {
                            outcome.flag(
                                rails_id,
                                "missing_supersedes",
                                format!(
                                    "Rails opening_balance_version {rails_id} references supersedes_id={sid} \
                                     which was not imported; cleared"
                                ),
                            );
                            None
                        }
                    },
                    None => None,
                };

                let (ended_at, ended_by, end_reason) = match lifecycle_status {
                    VersionLifecycleStatus::Active => {
                        if raw_ended_at.is_some() || rails_ended_by.is_some() || raw_end_reason.is_some() {
                            outcome.flag(
                                rails_id,
                                "active_version_has_end_fields",
                                format!(
                                    "Rails active opening_balance_version {rails_id} had terminal end fields; cleared"
                                ),
                            );
                        }
                        (None, None, None)
                    }
                    VersionLifecycleStatus::Superseded | VersionLifecycleStatus::Reset => {
                        let ended_at = match raw_ended_at {
                            Some(ts) => ts,
                            None => {
                                outcome.flag(
                                    rails_id,
                                    "missing_ended_at",
                                    format!(
                                        "Rails {} opening_balance_version {rails_id} had null ended_at; \
                                         defaulted to created_at",
                                        lifecycle_status.as_str()
                                    ),
                                );
                                created_at
                            }
                        };
                        let ended_by = match rails_ended_by {
                            Some(uid) => match user_map.get(&uid).copied() {
                                Some(pid) => Some(pid),
                                None => {
                                    outcome.flag(
                                        rails_id,
                                        "missing_ended_by",
                                        format!(
                                            "Rails opening_balance_version {rails_id} references ended_by_user_id={uid} \
                                             which was not found in imported users; ended_by set to null"
                                        ),
                                    );
                                    None
                                }
                            },
                            None => None,
                        };
                        let default_reason = match lifecycle_status {
                            VersionLifecycleStatus::Superseded => END_REASON_REPLACED,
                            VersionLifecycleStatus::Reset => END_REASON_RESET,
                            VersionLifecycleStatus::Active => unreachable!(),
                        };
                        let end_reason = match raw_end_reason.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                            Some(r) => r.to_owned(),
                            None => {
                                outcome.flag(
                                    rails_id,
                                    "missing_end_reason",
                                    format!(
                                        "Rails {} opening_balance_version {rails_id} had blank end_reason; \
                                         defaulted to {default_reason:?}",
                                        lifecycle_status.as_str()
                                    ),
                                );
                                default_reason.to_owned()
                            }
                        };
                        (Some(ended_at), ended_by, Some(end_reason))
                    }
                };

                let snapshot = remap_snapshot_ids(raw_snapshot, &account_map, &line_map);
                let version_uuid = version_map.get(&rails_id).copied().unwrap_or_else(new_id);

                let mut sp = cx.target_tx.begin().await?;
                let existing = sqlx::query(
                    "SELECT version_number, ledger_start_date, journal_entry_reference_id,
                            source, lifecycle_status, created_by, supersedes_id, snapshot, evidence
                     FROM opening_balance_versions
                     WHERE id = $1",
                )
                .bind(version_uuid)
                .fetch_optional(&mut *sp)
                .await?;

                if let Some(ex) = existing {
                    let cur_num: i32 = ex.get("version_number");
                    let cur_date: NaiveDate = ex.get("ledger_start_date");
                    let cur_entry_ref: Option<Uuid> = ex.get("journal_entry_reference_id");
                    let cur_source: String = ex.get("source");
                    let raw_cur_status: &str = ex.get("lifecycle_status");
                    let cur_status = VersionLifecycleStatus::parse(raw_cur_status)
                        .ok_or_else(|| anyhow::anyhow!("invalid lifecycle_status in db: {raw_cur_status:?}"))?;
                    let cur_created_by: Option<Uuid> = ex.get("created_by");
                    let cur_supersedes: Option<Uuid> = ex.get("supersedes_id");
                    let cur_snapshot: Value = ex.get("snapshot");
                    let cur_evidence: Value = ex.get("evidence");

                    let content_diverged = cur_num != version_number
                        || cur_date != ledger_start_date
                        || cur_entry_ref != journal_entry_reference_id
                        || cur_source != source.as_str()
                        || cur_created_by != created_by
                        || cur_supersedes != supersedes_id
                        || cur_snapshot != snapshot
                        || cur_evidence != evidence;

                    if content_diverged {
                        outcome.flag(
                            rails_id,
                            "version_diverged",
                            format!(
                                "Rails opening_balance_version {rails_id} differs from already-imported version {version_uuid}; \
                                 immutability preserved"
                            ),
                        );
                    }

                    if cur_status.is_active() && lifecycle_status.is_terminal() {
                        let upd = sqlx::query(
                            "UPDATE opening_balance_versions
                             SET lifecycle_status = $2,
                                 ended_at = $3,
                                 ended_by = $4,
                                 end_reason = $5
                             WHERE id = $1 AND lifecycle_status = 'active'",
                        )
                        .bind(version_uuid)
                        .bind(lifecycle_status.as_str())
                        .bind(ended_at)
                        .bind(ended_by)
                        .bind(end_reason.as_deref())
                        .execute(&mut *sp)
                        .await;

                        match upd {
                            Ok(_) => {
                                sp.commit().await?;
                                version_map.insert(rails_id, version_uuid);
                                outcome.record_upsert(UpsertOutcome::Updated);
                            }
                            Err(e) => {
                                sp.rollback().await?;
                                outcome.record_skipped();
                                outcome.flag(
                                    rails_id,
                                    "update_failed",
                                    format!(
                                        "failed to transition Rails opening_balance_version {rails_id} to {}: {e}",
                                        lifecycle_status.as_str()
                                    ),
                                );
                            }
                        }
                    } else {
                        if cur_status.is_terminal() && lifecycle_status.is_active() {
                            outcome.flag(
                                rails_id,
                                "terminal_version_cannot_reactivate",
                                format!(
                                    "Rails opening_balance_version {rails_id} is active in Rails but already {} in VisiBooks; preserved",
                                    cur_status.as_str()
                                ),
                            );
                        }
                        sp.commit().await?;
                        version_map.insert(rails_id, version_uuid);
                        outcome.record_upsert(UpsertOutcome::Unchanged);
                    }
                    continue;
                }

                let inserted: anyhow::Result<()> = async {
                    sqlx::query(
                        "INSERT INTO opening_balance_versions (
                             id, company_id, version_number, ledger_start_date,
                             journal_entry_reference_id, source, lifecycle_status,
                             created_by, ended_by, ended_at, end_reason,
                             supersedes_id, snapshot, evidence, created_at
                         ) VALUES (
                             $1, $2, $3, $4,
                             $5, $6, $7,
                             $8, $9, $10, $11,
                             $12, $13, $14, $15
                         )",
                    )
                    .bind(version_uuid)
                    .bind(cx.company_id)
                    .bind(version_number)
                    .bind(ledger_start_date)
                    .bind(journal_entry_reference_id)
                    .bind(source.as_str())
                    .bind(lifecycle_status.as_str())
                    .bind(created_by)
                    .bind(ended_by)
                    .bind(ended_at)
                    .bind(end_reason.as_deref())
                    .bind(supersedes_id)
                    .bind(&snapshot)
                    .bind(&evidence)
                    .bind(created_at)
                    .execute(&mut *sp)
                    .await?;

                    record_id_on_conn(
                        &mut sp,
                        cx.company_id,
                        RAILS_TABLE_OPENING_BALANCE_VERSIONS,
                        rails_id,
                        version_uuid,
                        cx.now,
                    )
                    .await?;

                    Ok(())
                }
                .await;

                match inserted {
                    Ok(()) => {
                        sp.commit().await?;
                        version_map.insert(rails_id, version_uuid);
                        outcome.record_upsert(UpsertOutcome::Inserted);
                    }
                    Err(e) => {
                        sp.rollback().await?;
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "insert_failed",
                            format!("failed to insert Rails opening_balance_version {rails_id}: {e}"),
                        );
                    }
                }
            }

            Ok(outcome)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn remaps_snapshot_account_and_line_ids() {
        let acct_uuid = Uuid::from_u128(0x1111);
        let line_uuid = Uuid::from_u128(0x2222);
        let mut account_map = HashMap::new();
        account_map.insert(42, acct_uuid);
        let mut line_map = HashMap::new();
        line_map.insert(99, line_uuid);

        let raw = json!({
            "lines": [
                {
                    "journal_line_reference_id": 99,
                    "account_id": 42,
                    "account_name": "Cash",
                    "account_number": "1010",
                    "debit_amount_minor": 50_000,
                    "credit_amount_minor": 0,
                    "position": 1
                },
                {
                    "journal_line_reference_id": 777,
                    "account_id": 888,
                    "account_name": "Unmapped",
                    "account_number": "1020",
                    "debit_amount_minor": 0,
                    "credit_amount_minor": 50_000,
                    "position": 2
                }
            ]
        });

        let mapped = remap_snapshot_ids(raw, &account_map, &line_map);
        let lines = mapped["lines"].as_array().unwrap();
        assert_eq!(lines[0]["account_id"], acct_uuid.to_string());
        assert_eq!(lines[0]["journal_line_reference_id"], line_uuid.to_string());
        assert_eq!(lines[0]["account_name"], "Cash");
        assert_eq!(lines[1]["account_id"], 888);
        assert_eq!(lines[1]["journal_line_reference_id"], 777);
    }
}
