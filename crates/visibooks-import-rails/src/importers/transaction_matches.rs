//! Imports Rails `books_transaction_matches` (team-owned, transfer type) into
//! VisiBooks `transaction_matches`.
//!
//! - Runs after `imported_transactions` (and `journal_entries`).
//! - Maps `left_transaction_id` and `right_transaction_id` through
//!   `import_id_map` and re-canonicalizes UUID ordering (`left < right`) so the
//!   database CHECK constraint always holds regardless of UUID generation order.
//! - Resolves `journal_entry_id` for `confirmed` matches from the imported
//!   transactions' `journal_entry_id`.
//! - Flags bad, orphaned, or conflicting rows without aborting the import.

use chrono::{DateTime, Utc};
use sqlx::Row;
use visibooks_domain::transfer::{MatchStatus, MatchType, canonical_pair};
use visibooks_store::bank_transactions;
use visibooks_store::transfers::{self, ImportMatchRow, WriteError};

use crate::ImportContext;
use crate::importers::imported_transactions::RAILS_TABLE_IMPORTED_TRANSACTIONS;
use crate::importers::{BoxFuture, TableImporter};
use crate::report::TableOutcome;

pub const RAILS_TABLE_TRANSACTION_MATCHES: &str = "books_transaction_matches";

/// Translates Rails `Books::TransactionMatch.match_types`: `{ transfer: 0 }`.
fn translate_match_type(raw: i32) -> Option<MatchType> {
    match raw {
        0 => Some(MatchType::Transfer),
        _ => None,
    }
}

/// Translates Rails `Books::TransactionMatch.statuses`:
/// `{ suggested: 0, confirmed: 1, rejected: 2 }`.
fn translate_match_status(raw: i32) -> Option<MatchStatus> {
    Some(match raw {
        0 => MatchStatus::Suggested,
        1 => MatchStatus::Confirmed,
        2 => MatchStatus::Rejected,
        _ => return None,
    })
}

pub struct TransactionMatchesImporter;

impl TableImporter for TransactionMatchesImporter {
    fn table_name(&self) -> &'static str {
        RAILS_TABLE_TRANSACTION_MATCHES
    }

    fn import<'a>(&'a self, cx: &'a mut ImportContext) -> BoxFuture<'a, anyhow::Result<TableOutcome>> {
        Box::pin(async move {
            let mut outcome = TableOutcome::new(RAILS_TABLE_TRANSACTION_MATCHES);

            if !cx.rails_table_exists(RAILS_TABLE_TRANSACTION_MATCHES).await? {
                return Ok(outcome);
            }

            let rows = sqlx::query(
                "SELECT id,
                        left_transaction_id,
                        right_transaction_id,
                        match_type,
                        status,
                        matched_at::timestamptz AS matched_at,
                        created_at::timestamptz AS created_at,
                        updated_at::timestamptz AS updated_at
                 FROM books_transaction_matches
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

            let txn_map = cx.load_id_map(RAILS_TABLE_IMPORTED_TRANSACTIONS).await?;
            let existing_map = cx.load_id_map(RAILS_TABLE_TRANSACTION_MATCHES).await?;

            for row in &rows {
                let rails_id: i64 = row.get("id");
                let rails_left_id: i64 = row.get("left_transaction_id");
                let rails_right_id: i64 = row.get("right_transaction_id");
                let raw_match_type: i32 = row.get("match_type");
                let raw_status: i32 = row.get("status");
                let raw_matched_at: Option<DateTime<Utc>> = row.get("matched_at");
                let created_at: DateTime<Utc> = row.get("created_at");
                let updated_at: DateTime<Utc> = row.get("updated_at");

                let Some(match_type) = translate_match_type(raw_match_type) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "unknown_match_type",
                        format!(
                            "Rails transaction_match {rails_id} has unsupported match_type enum {raw_match_type}; skipped"
                        ),
                    );
                    continue;
                };

                let Some(status) = translate_match_status(raw_status) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "unknown_status",
                        format!("Rails transaction_match {rails_id} has unknown status enum {raw_status}; skipped"),
                    );
                    continue;
                };

                let Some(&mapped_left) = txn_map.get(&rails_left_id) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "imported_transaction_not_imported",
                        format!(
                            "Rails transaction_match {rails_id} references left_transaction {rails_left_id} which was not imported; skipped"
                        ),
                    );
                    continue;
                };

                let Some(&mapped_right) = txn_map.get(&rails_right_id) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "imported_transaction_not_imported",
                        format!(
                            "Rails transaction_match {rails_id} references right_transaction {rails_right_id} which was not imported; skipped"
                        ),
                    );
                    continue;
                };

                let Ok((left_transaction_id, right_transaction_id)) = canonical_pair(mapped_left, mapped_right) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "same_transaction",
                        format!("Rails transaction_match {rails_id} pairs a transaction with itself; skipped"),
                    );
                    continue;
                };

                let (journal_entry_id, matched_at) = match status {
                    MatchStatus::Suggested => {
                        if raw_matched_at.is_some() {
                            outcome.flag(
                                rails_id,
                                "suggested_matched_at_cleared",
                                format!("Rails suggested transaction_match {rails_id} had matched_at set; cleared"),
                            );
                        }
                        (None, None)
                    }
                    MatchStatus::Rejected => (None, raw_matched_at),
                    MatchStatus::Confirmed => {
                        let left_je = bank_transactions::get(&mut cx.target_tx, left_transaction_id)
                            .await?
                            .and_then(|t| t.journal_entry_id);
                        let right_je = bank_transactions::get(&mut cx.target_tx, right_transaction_id)
                            .await?
                            .and_then(|t| t.journal_entry_id);

                        let je_id = match (left_je, right_je) {
                            (Some(a), Some(b)) if a == b => Some(a),
                            (Some(a), Some(b)) => {
                                outcome.record_skipped();
                                outcome.flag(
                                    rails_id,
                                    "mismatched_journal_entry_links",
                                    format!(
                                        "Rails confirmed transaction_match {rails_id} transactions point to different journal entries ({a} vs {b}); skipped"
                                    ),
                                );
                                continue;
                            }
                            (Some(a), None) | (None, Some(a)) => {
                                outcome.flag(
                                    rails_id,
                                    "partial_journal_entry_link",
                                    format!(
                                        "Rails confirmed transaction_match {rails_id} had journal_entry_id on only one side; used {a}"
                                    ),
                                );
                                Some(a)
                            }
                            (None, None) => {
                                outcome.flag(
                                    rails_id,
                                    "missing_confirmed_journal_entry",
                                    format!(
                                        "Rails confirmed transaction_match {rails_id} has no journal_entry_id on either transaction; imported with journal_entry_id=NULL"
                                    ),
                                );
                                None
                            }
                        };

                        let ts = match raw_matched_at {
                            Some(t) => Some(t),
                            None => {
                                outcome.flag(
                                    rails_id,
                                    "missing_matched_at",
                                    format!(
                                        "Rails confirmed transaction_match {rails_id} had NULL matched_at; defaulted to updated_at"
                                    ),
                                );
                                Some(updated_at)
                            }
                        };
                        (je_id, ts)
                    }
                    MatchStatus::Ended => unreachable!("Rails enum has no ended variant"),
                };

                let existing_id = existing_map.get(&rails_id).copied();
                let imp = ImportMatchRow {
                    left_transaction_id,
                    right_transaction_id,
                    match_type,
                    status,
                    journal_entry_id,
                    matched_at,
                    created_at,
                    updated_at,
                };

                match transfers::upsert_transaction_match_for_import(
                    &mut cx.target_tx,
                    cx.company_id,
                    existing_id,
                    &imp,
                )
                .await
                {
                    Ok((new_id, upsert)) => {
                        cx.record_id(RAILS_TABLE_TRANSACTION_MATCHES, rails_id, new_id).await?;
                        outcome.record_upsert(upsert);
                    }
                    Err(WriteError::DuplicatePair) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "duplicate_pair",
                            format!(
                                "Rails transaction_match {rails_id} duplicates an existing (left, right, match_type) pair; skipped"
                            ),
                        );
                    }
                    Err(WriteError::TransactionAlreadyMatched) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "transaction_already_matched",
                            format!(
                                "Rails transaction_match {rails_id} violates one-active-match-per-transaction invariant; skipped"
                            ),
                        );
                    }
                    Err(WriteError::Db(e)) => return Err(e),
                    Err(other) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "import_constraint_error",
                            format!("Rails transaction_match {rails_id} failed constraint: {other}; skipped"),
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

    #[test]
    fn enum_translations_match_rails_transaction_match() {
        assert_eq!(translate_match_type(0), Some(MatchType::Transfer));
        assert_eq!(translate_match_type(1), None);

        assert_eq!(translate_match_status(0), Some(MatchStatus::Suggested));
        assert_eq!(translate_match_status(1), Some(MatchStatus::Confirmed));
        assert_eq!(translate_match_status(2), Some(MatchStatus::Rejected));
        assert_eq!(translate_match_status(3), None);
    }
}
