//! Imports Rails `books_adjustment_requests` into VisiBooks `adjustment_requests`.
//!
//! Runs after [`crate::importers::journal_entries::JournalEntriesImporter`] so
//! `journal_entry_id` resolves through `import_id_map`. Preserves tombstone rows
//! (`journal_entry_id IS NULL`) so deleted adjustment idempotency keys remain
//! locked against reuse after cutover. Bad rows are flagged and skipped without
//! aborting the company import.

use chrono::{DateTime, Utc};
use sqlx::{Acquire, Row};
use uuid::Uuid;
use visibooks_domain::ledger::validate_adjustment_idempotency_key;
use visibooks_store::import::UpsertOutcome;
use visibooks_store::new_id;

use crate::ImportContext;
use crate::importers::journal_entries::RAILS_TABLE_JOURNAL_ENTRIES;
use crate::importers::{BoxFuture, TableImporter};
use crate::report::TableOutcome;

pub const RAILS_TABLE_ADJUSTMENT_REQUESTS: &str = "books_adjustment_requests";

pub struct AdjustmentRequestsImporter;

impl TableImporter for AdjustmentRequestsImporter {
    fn table_name(&self) -> &'static str {
        RAILS_TABLE_ADJUSTMENT_REQUESTS
    }

    fn import<'a>(&'a self, cx: &'a mut ImportContext) -> BoxFuture<'a, anyhow::Result<TableOutcome>> {
        Box::pin(async move {
            let mut outcome = TableOutcome::new(RAILS_TABLE_ADJUSTMENT_REQUESTS);

            if !cx.rails_table_exists(RAILS_TABLE_ADJUSTMENT_REQUESTS).await? {
                return Ok(outcome);
            }

            let rows = sqlx::query(
                "SELECT id, key, request_digest, journal_entry_id,
                        created_at::timestamptz AS created_at,
                        updated_at::timestamptz AS updated_at
                 FROM books_adjustment_requests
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

            let entry_map = cx.load_id_map(RAILS_TABLE_JOURNAL_ENTRIES).await?;
            let existing_map = cx.load_id_map(RAILS_TABLE_ADJUSTMENT_REQUESTS).await?;

            for row in &rows {
                let rails_id: i64 = row.get("id");
                let key: String = row.get("key");
                let request_digest: String = row.get("request_digest");
                let rails_entry_id: Option<i64> = row.get("journal_entry_id");
                let created_at: DateTime<Utc> = row.get("created_at");
                let updated_at: DateTime<Utc> = row.get("updated_at");

                if validate_adjustment_idempotency_key(&key).is_err() {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "invalid_key",
                        format!("Rails adjustment_request {rails_id} has invalid key {key:?}; skipped"),
                    );
                    continue;
                }

                if request_digest.trim().is_empty() {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "blank_digest",
                        format!("Rails adjustment_request {rails_id} has blank request_digest; skipped"),
                    );
                    continue;
                }

                let journal_entry_id = match rails_entry_id {
                    Some(eid) => match entry_map.get(&eid).copied() {
                        Some(uuid) => Some(uuid),
                        None => {
                            outcome.flag(
                                rails_id,
                                "missing_journal_entry",
                                format!(
                                    "Rails adjustment_request {rails_id} references journal_entry {eid} \
                                     which was not imported; preserved as tombstone (journal_entry_id = null)"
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
                            "SELECT key, request_digest, journal_entry_id
                             FROM adjustment_requests
                             WHERE id = $1",
                        )
                        .bind(id)
                        .fetch_optional(&mut *sp)
                        .await?;

                        if let Some(cur) = current {
                            let cur_key: String = cur.get("key");
                            let cur_digest: String = cur.get("request_digest");
                            let cur_entry: Option<Uuid> = cur.get("journal_entry_id");

                            if cur_key == key && cur_digest == request_digest && cur_entry == journal_entry_id {
                                return Ok(UpsertOutcome::Unchanged);
                            }

                            sqlx::query(
                                "UPDATE adjustment_requests
                                 SET key = $2, request_digest = $3, journal_entry_id = $4, updated_at = $5
                                 WHERE id = $1",
                            )
                            .bind(id)
                            .bind(&key)
                            .bind(&request_digest)
                            .bind(journal_entry_id)
                            .bind(updated_at)
                            .execute(&mut *sp)
                            .await?;

                            return Ok(UpsertOutcome::Updated);
                        }
                    }

                    let id = existing_uuid.unwrap_or_else(new_id);
                    sqlx::query(
                        "INSERT INTO adjustment_requests (
                             id, company_id, key, request_digest, journal_entry_id, created_at, updated_at
                         ) VALUES ($1, $2, $3, $4, $5, $6, $7)",
                    )
                    .bind(id)
                    .bind(cx.company_id)
                    .bind(&key)
                    .bind(&request_digest)
                    .bind(journal_entry_id)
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
                    .bind(RAILS_TABLE_ADJUSTMENT_REQUESTS)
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
                            format!("failed to import Rails adjustment_request {rails_id}: {e}"),
                        );
                    }
                }
            }

            Ok(outcome)
        })
    }
}
