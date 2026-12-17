//! Imports Rails `books_feed_overlap_decisions` into VisiBooks
//! `feed_overlap_decisions`.
//!
//! - Runs after `imported_transactions` and `people`.
//! - Scopes to the company by joining `books_imported_transactions` on
//!   `incoming_transaction_id` (`owner_type` / `owner_id`), since Rails
//!   `books_feed_overlap_decisions` does not duplicate owner columns.
//! - Maps `incoming_transaction_id`, `original_transaction_id`, and `actor_id`
//!   through `import_id_map`.
//! - Flags bad, orphaned, or conflicting rows without aborting the company
//!   import, and is idempotent on re-run.

use chrono::{DateTime, Utc};
use sqlx::Row;
use visibooks_domain::feed_overlap::{self as domain, OverlapDecisionKind};
use visibooks_store::feed_overlaps::{self, ImportDecisionRow, WriteError};

use crate::ImportContext;
use crate::importers::imported_transactions::RAILS_TABLE_IMPORTED_TRANSACTIONS;
use crate::importers::people::RAILS_TABLE_USERS;
use crate::importers::{BoxFuture, TableImporter};
use crate::report::TableOutcome;

pub const RAILS_TABLE_FEED_OVERLAP_DECISIONS: &str = "books_feed_overlap_decisions";

pub struct FeedOverlapDecisionsImporter;

impl TableImporter for FeedOverlapDecisionsImporter {
    fn table_name(&self) -> &'static str {
        RAILS_TABLE_FEED_OVERLAP_DECISIONS
    }

    fn import<'a>(&'a self, cx: &'a mut ImportContext) -> BoxFuture<'a, anyhow::Result<TableOutcome>> {
        Box::pin(async move {
            let mut outcome = TableOutcome::new(RAILS_TABLE_FEED_OVERLAP_DECISIONS);

            if !cx.rails_table_exists(RAILS_TABLE_FEED_OVERLAP_DECISIONS).await? {
                return Ok(outcome);
            }
            if !cx.rails_table_exists(RAILS_TABLE_IMPORTED_TRANSACTIONS).await? {
                return Ok(outcome);
            }

            let rows = sqlx::query(
                "SELECT d.id,
                        d.incoming_transaction_id,
                        d.original_transaction_id,
                        d.actor_id,
                        d.decision,
                        d.snapshot_digest,
                        d.created_at::timestamptz AS created_at,
                        d.updated_at::timestamptz AS updated_at
                 FROM books_feed_overlap_decisions d
                 JOIN books_imported_transactions t
                   ON t.id = d.incoming_transaction_id
                 WHERE t.owner_type = $1 AND t.owner_id = $2
                 ORDER BY d.id",
            )
            .bind(cx.rails_owner_type)
            .bind(cx.rails_company_id)
            .fetch_all(&mut *cx.rails_tx)
            .await?;

            if rows.is_empty() {
                return Ok(outcome);
            }

            let txn_map = cx.load_id_map(RAILS_TABLE_IMPORTED_TRANSACTIONS).await?;
            let users_map = cx.load_id_map(RAILS_TABLE_USERS).await?;
            let existing_map = cx.load_id_map(RAILS_TABLE_FEED_OVERLAP_DECISIONS).await?;

            for row in &rows {
                let rails_id: i64 = row.get("id");
                let rails_incoming_id: i64 = row.get("incoming_transaction_id");
                let rails_original_id: Option<i64> = row.get("original_transaction_id");
                let rails_actor_id: Option<i64> = row.get("actor_id");
                let raw_decision: String = row.get("decision");
                let raw_digest: String = row.get("snapshot_digest");
                let created_at: DateTime<Utc> = row.get("created_at");
                let updated_at: DateTime<Utc> = row.get("updated_at");

                let Some(decision) = OverlapDecisionKind::parse(raw_decision.trim()) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "unknown_decision",
                        format!(
                            "Rails feed_overlap_decision {rails_id} has unknown decision '{raw_decision}'; skipped"
                        ),
                    );
                    continue;
                };

                let normalized_digest = raw_digest.trim().to_ascii_lowercase();
                if !domain::is_valid_digest_hex(&normalized_digest) {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "invalid_snapshot_digest",
                        format!("Rails feed_overlap_decision {rails_id} has invalid snapshot_digest; skipped"),
                    );
                    continue;
                }

                let Some(&incoming_transaction_id) = txn_map.get(&rails_incoming_id) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "incoming_transaction_not_imported",
                        format!(
                            "Rails feed_overlap_decision {rails_id} references incoming_transaction {rails_incoming_id} which was not imported; skipped"
                        ),
                    );
                    continue;
                };

                let original_transaction_id = match rails_original_id {
                    None => None,
                    Some(oid) => match txn_map.get(&oid).copied() {
                        Some(mapped) => Some(mapped),
                        None => {
                            outcome.flag(
                                rails_id,
                                "original_transaction_not_imported",
                                format!(
                                    "Rails feed_overlap_decision {rails_id} references original_transaction {oid} which was not imported; cleared to NULL"
                                ),
                            );
                            None
                        }
                    },
                };

                if decision == OverlapDecisionKind::Keep && original_transaction_id.is_some() {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "keep_with_original",
                        format!(
                            "Rails feed_overlap_decision {rails_id} has decision 'keep' with non-null original_transaction_id; skipped"
                        ),
                    );
                    continue;
                }

                if decision == OverlapDecisionKind::Exclude && original_transaction_id == Some(incoming_transaction_id)
                {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "self_reference",
                        format!(
                            "Rails feed_overlap_decision {rails_id} has original_transaction_id == incoming_transaction_id; skipped"
                        ),
                    );
                    continue;
                }

                let actor_id = match rails_actor_id {
                    None => None,
                    Some(uid) => match users_map.get(&uid).copied() {
                        Some(mapped) => Some(mapped),
                        None => {
                            outcome.flag(
                                rails_id,
                                "actor_not_imported",
                                format!(
                                    "Rails feed_overlap_decision {rails_id} references actor user {uid} which was not imported; cleared to NULL"
                                ),
                            );
                            None
                        }
                    },
                };

                let imp = ImportDecisionRow {
                    incoming_transaction_id,
                    original_transaction_id,
                    actor_id,
                    decision,
                    snapshot_digest: &normalized_digest,
                    created_at,
                    updated_at,
                };

                let existing_id = existing_map.get(&rails_id).copied();
                match feed_overlaps::upsert_decision_for_import(&mut cx.target_tx, cx.company_id, existing_id, &imp)
                    .await
                {
                    Ok((new_id, upsert)) => {
                        cx.record_id(RAILS_TABLE_FEED_OVERLAP_DECISIONS, rails_id, new_id)
                            .await?;
                        outcome.record_upsert(upsert);
                    }
                    Err(WriteError::DuplicateIncomingDecision) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "duplicate_incoming_decision",
                            format!(
                                "Rails feed_overlap_decision {rails_id} duplicates incoming_transaction {rails_incoming_id}; skipped"
                            ),
                        );
                    }
                    Err(WriteError::OriginalAlreadyExcluded) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "duplicate_original_exclusion",
                            format!(
                                "Rails feed_overlap_decision {rails_id} claims original_transaction {:?} already excluded by another row; skipped",
                                rails_original_id
                            ),
                        );
                    }
                    Err(WriteError::Db(e)) => return Err(e),
                    Err(other) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "import_constraint_error",
                            format!("Rails feed_overlap_decision {rails_id} failed constraint: {other}; skipped"),
                        );
                    }
                }
            }

            Ok(outcome)
        })
    }
}
