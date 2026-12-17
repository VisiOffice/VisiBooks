//! Imports Rails `books_reconciliations` and `books_reconciliation_items` into
//! VisiBooks `reconciliations` and `reconciliation_items`, recording mappings in
//! `import_id_map`.
//!
//! Runs after `users`, `books_accounts`, `books_periods`, and
//! `books_journal_entries` (and `books_journal_lines`). Bad or unmapped rows
//! are flagged and skipped without aborting the company import.

use std::collections::HashMap;

use chrono::{DateTime, NaiveDate, Utc};
use serde_json::{Value, json};
use sqlx::Row;
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::reconciliation::{
    InvalidationReason, ReconciliationItemLifecycle, ReconciliationSourceKind, ReconciliationStatus, StaleReason,
};
use visibooks_store::events::ActorKind;
use visibooks_store::periods;
use visibooks_store::reconciliations::{self, ImportReconciliation, ImportReconciliationItem, WriteError};

use crate::ImportContext;
use crate::importers::accounts::RAILS_TABLE_ACCOUNTS;
use crate::importers::journal_entries::RAILS_TABLE_JOURNAL_LINES;
use crate::importers::people::RAILS_TABLE_USERS;
use crate::importers::periods::RAILS_TABLE_PERIODS;
use crate::importers::{BoxFuture, TableImporter};
use crate::report::TableOutcome;

pub const RAILS_TABLE_RECONCILIATIONS: &str = "books_reconciliations";
pub const RAILS_TABLE_RECONCILIATION_ITEMS: &str = "books_reconciliation_items";
const RAILS_TABLE_MUTATION_DECISIONS: &str = "books_mutation_decisions";

/// Translates Rails `Books::Reconciliation.statuses`:
/// `{ draft: 0, completed: 1, voided: 2, invalidated: 3 }`.
fn translate_status(raw: i32) -> Option<ReconciliationStatus> {
    Some(match raw {
        0 => ReconciliationStatus::Draft,
        1 => ReconciliationStatus::Completed,
        2 => ReconciliationStatus::Voided,
        3 => ReconciliationStatus::Invalidated,
        _ => return None,
    })
}

/// Translates Rails `Books::Reconciliation.source_kinds`:
/// `{ manual: 0, pdf_statement: 1, feed_balance_snapshot: 2 }`.
fn translate_source_kind(raw: i32) -> Option<ReconciliationSourceKind> {
    Some(match raw {
        0 => ReconciliationSourceKind::Manual,
        1 => ReconciliationSourceKind::PdfStatement,
        2 => ReconciliationSourceKind::FeedBalanceSnapshot,
        _ => return None,
    })
}

/// Translates Rails `Books::ReconciliationItem.lifecycle_statuses`:
/// `{ active: 0, reversed: 1, voided: 2 }`.
fn translate_item_lifecycle(raw: i32) -> Option<ReconciliationItemLifecycle> {
    Some(match raw {
        0 => ReconciliationItemLifecycle::Active,
        1 => ReconciliationItemLifecycle::Reversed,
        2 => ReconciliationItemLifecycle::Voided,
        _ => return None,
    })
}

fn trim_non_empty(s: Option<String>) -> Option<String> {
    s.map(|v| v.trim().to_owned()).filter(|v| !v.is_empty())
}

pub struct ReconciliationsImporter;

impl TableImporter for ReconciliationsImporter {
    fn table_name(&self) -> &'static str {
        RAILS_TABLE_RECONCILIATIONS
    }

    fn import<'a>(&'a self, cx: &'a mut ImportContext) -> BoxFuture<'a, anyhow::Result<TableOutcome>> {
        Box::pin(async move {
            let mut outcome = TableOutcome::new(RAILS_TABLE_RECONCILIATIONS);
            if !cx.rails_table_exists(RAILS_TABLE_RECONCILIATIONS).await? {
                return Ok(outcome);
            }

            let rows = sqlx::query(
                "SELECT id, account_id, period_id, end_date, ending_balance_minor,
                        status, source_kind, stale_reason,
                        snapshot_at::timestamptz AS snapshot_at,
                        snapshot_balance_minor,
                        statement_document_id,
                        completed_at::timestamptz AS completed_at,
                        completed_by_user_id,
                        created_at::timestamptz AS created_at,
                        updated_at::timestamptz AS updated_at
                 FROM books_reconciliations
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

            let existing_map = cx.load_id_map(RAILS_TABLE_RECONCILIATIONS).await?;
            let account_map = cx.load_id_map(RAILS_TABLE_ACCOUNTS).await?;
            let period_map = cx.load_id_map(RAILS_TABLE_PERIODS).await?;
            let users_map = cx.load_id_map(RAILS_TABLE_USERS).await?;

            let period_starts: HashMap<Uuid, NaiveDate> = periods::list(&mut cx.target_tx, None)
                .await?
                .into_iter()
                .map(|p| (p.id, p.start_date))
                .collect();

            for row in rows {
                let rails_id: i64 = row.get("id");
                let rails_account_id: i64 = row.get("account_id");
                let rails_period_id: i64 = row.get("period_id");
                let end_date: NaiveDate = row.get("end_date");
                let ending_balance_minor: i64 = row.get("ending_balance_minor");
                let raw_status: i32 = row.get("status");
                let raw_source_kind: i32 = row.get("source_kind");
                let raw_stale_reason: Option<String> = row.get("stale_reason");
                let snapshot_at: Option<DateTime<Utc>> = row.get("snapshot_at");
                let snapshot_balance_minor: Option<i64> = row.get("snapshot_balance_minor");
                let statement_document_id: Option<i64> = row.get("statement_document_id");
                let raw_completed_at: Option<DateTime<Utc>> = row.get("completed_at");
                let rails_completed_by: Option<i64> = row.get("completed_by_user_id");
                let created_at: DateTime<Utc> = row.get("created_at");
                let updated_at: DateTime<Utc> = row.get("updated_at");

                let Some(&account_id) = account_map.get(&rails_account_id) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "unmapped_account",
                        format!("Rails reconciliation {rails_id} references unmapped account_id {rails_account_id}"),
                    );
                    continue;
                };

                let Some(&period_id) = period_map.get(&rails_period_id) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "unmapped_period",
                        format!("Rails reconciliation {rails_id} references unmapped period_id {rails_period_id}"),
                    );
                    continue;
                };

                let Some(status) = translate_status(raw_status) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "unknown_status",
                        format!("Rails reconciliation {rails_id} has unknown status {raw_status}"),
                    );
                    continue;
                };

                let Some(source_kind) = translate_source_kind(raw_source_kind) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "unknown_source_kind",
                        format!("Rails reconciliation {rails_id} has unknown source_kind {raw_source_kind}"),
                    );
                    continue;
                };

                let start_date = period_starts
                    .get(&period_id)
                    .copied()
                    .map(|ps| ps.min(end_date))
                    .unwrap_or(end_date);

                let completed_at = if status == ReconciliationStatus::Completed && raw_completed_at.is_none() {
                    outcome.flag(
                        rails_id,
                        "missing_completed_at",
                        format!(
                            "Rails completed reconciliation {rails_id} had NULL completed_at; defaulted to updated_at"
                        ),
                    );
                    Some(updated_at)
                } else {
                    raw_completed_at
                };

                let completed_by = match rails_completed_by {
                    None => None,
                    Some(uid) => match users_map.get(&uid).copied() {
                        Some(pid) => Some(pid),
                        None => {
                            outcome.flag(
                                rails_id,
                                "unmapped_completed_by",
                                format!("Rails reconciliation {rails_id} references unmapped completed_by_user_id {uid}; cleared"),
                            );
                            None
                        }
                    },
                };

                if let Some(doc_id) = statement_document_id {
                    outcome.flag(
                        rails_id,
                        "statement_document_unmapped",
                        format!(
                            "Rails reconciliation {rails_id} references statement_document_id {doc_id}; \
                             statement documents are not imported yet"
                        ),
                    );
                }

                let (stale_reason, invalidation_reasons) = if status == ReconciliationStatus::Invalidated {
                    let parsed = raw_stale_reason.as_deref().and_then(StaleReason::parse);
                    let code = match parsed {
                        Some(r) => r,
                        None => {
                            outcome.flag(
                                rails_id,
                                "missing_stale_reason",
                                format!(
                                    "Rails invalidated reconciliation {rails_id} had invalid/missing stale_reason {:?}; \
                                     defaulted to lines_changed",
                                    raw_stale_reason
                                ),
                            );
                            StaleReason::LinesChanged
                        }
                    };
                    let reasons = vec![InvalidationReason {
                        code,
                        detail: format!("Imported invalidated reconciliation from Rails (reason: {code})"),
                        recorded_at: updated_at,
                        journal_entry_id: None,
                        period_id: if code == StaleReason::PeriodReopened {
                            Some(period_id)
                        } else {
                            None
                        },
                    }];
                    (Some(code), serde_json::to_value(&reasons)?)
                } else {
                    (None, json!([]))
                };

                let existing_id = existing_map.get(&rails_id).copied();
                let imp = ImportReconciliation {
                    account_id,
                    period_id,
                    start_date,
                    end_date,
                    ending_balance_cents: Cents(ending_balance_minor),
                    status,
                    source_kind,
                    stale_reason,
                    invalidation_reasons: &invalidation_reasons,
                    snapshot_at,
                    snapshot_balance_cents: snapshot_balance_minor.map(Cents),
                    completed_at,
                    completed_by,
                    created_at,
                    updated_at,
                };

                match reconciliations::upsert_reconciliation_for_import(
                    &mut cx.target_tx,
                    cx.company_id,
                    existing_id,
                    imp,
                )
                .await
                {
                    Ok(id) => {
                        if existing_id.is_some() {
                            outcome.record_updated();
                        } else {
                            cx.record_id(RAILS_TABLE_RECONCILIATIONS, rails_id, id).await?;
                            outcome.record_imported();
                        }
                    }
                    Err(WriteError::DuplicateForAccountPeriod) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "duplicate_account_period",
                            format!(
                                "Rails reconciliation {rails_id} conflicts with an existing non-voided \
                                 reconciliation for account {account_id} and period {period_id}; skipped"
                            ),
                        );
                    }
                    Err(err) => return Err(err.into()),
                }
            }

            Ok(outcome)
        })
    }
}

pub struct ReconciliationItemsImporter;

impl TableImporter for ReconciliationItemsImporter {
    fn table_name(&self) -> &'static str {
        RAILS_TABLE_RECONCILIATION_ITEMS
    }

    fn import<'a>(&'a self, cx: &'a mut ImportContext) -> BoxFuture<'a, anyhow::Result<TableOutcome>> {
        Box::pin(async move {
            let mut outcome = TableOutcome::new(RAILS_TABLE_RECONCILIATION_ITEMS);
            if !cx.rails_table_exists(RAILS_TABLE_RECONCILIATION_ITEMS).await?
                || !cx.rails_table_exists(RAILS_TABLE_RECONCILIATIONS).await?
            {
                return Ok(outcome);
            }

            // Import completed & invalidated reconciliations' items before drafts so
            // any stale draft holding a line claimed by a completed reconciliation
            // yields cleanly instead of stealing ownership.
            let rows = sqlx::query(
                "SELECT i.id, i.reconciliation_id, i.journal_line_id,
                        i.journal_line_reference_id, i.journal_line_snapshot,
                        i.cleared_on, i.lifecycle_status,
                        i.created_by_user_id, i.ended_by_user_id,
                        i.ended_at::timestamptz AS ended_at,
                        i.end_reason, i.mutation_decision_id, i.evidence,
                        i.created_at::timestamptz AS created_at,
                        i.updated_at::timestamptz AS updated_at,
                        r.status AS recon_status
                 FROM books_reconciliation_items i
                 JOIN books_reconciliations r ON r.id = i.reconciliation_id
                 WHERE r.owner_type = $1 AND r.owner_id = $2
                 ORDER BY CASE r.status WHEN 1 THEN 0 WHEN 3 THEN 1 WHEN 0 THEN 2 ELSE 3 END,
                          r.end_date ASC, i.id ASC",
            )
            .bind(cx.rails_owner_type)
            .bind(cx.rails_company_id)
            .fetch_all(&mut *cx.rails_tx)
            .await?;

            if rows.is_empty() {
                return Ok(outcome);
            }

            let existing_map = cx.load_id_map(RAILS_TABLE_RECONCILIATION_ITEMS).await?;
            let recon_map = cx.load_id_map(RAILS_TABLE_RECONCILIATIONS).await?;
            let line_map = cx.load_id_map(RAILS_TABLE_JOURNAL_LINES).await?;
            let users_map = cx.load_id_map(RAILS_TABLE_USERS).await?;
            let decision_map = cx.load_id_map(RAILS_TABLE_MUTATION_DECISIONS).await?;

            for row in rows {
                let rails_id: i64 = row.get("id");
                let rails_recon_id: i64 = row.get("reconciliation_id");
                let rails_line_id: Option<i64> = row.get("journal_line_id");
                let rails_line_ref_id: Option<i64> = row.get("journal_line_reference_id");
                let raw_snapshot: Option<Value> = row.get("journal_line_snapshot");
                let cleared_on: Option<NaiveDate> = row.get("cleared_on");
                let raw_lifecycle: i32 = row.get("lifecycle_status");
                let rails_created_by: Option<i64> = row.get("created_by_user_id");
                let rails_ended_by: Option<i64> = row.get("ended_by_user_id");
                let raw_ended_at: Option<DateTime<Utc>> = row.get("ended_at");
                let raw_end_reason: Option<String> = row.get("end_reason");
                let rails_decision_id: Option<i64> = row.get("mutation_decision_id");
                let raw_evidence: Option<Value> = row.get("evidence");
                let created_at: DateTime<Utc> = row.get("created_at");
                let updated_at: DateTime<Utc> = row.get("updated_at");
                let raw_recon_status: i32 = row.get("recon_status");

                let Some(&reconciliation_id) = recon_map.get(&rails_recon_id) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "unmapped_reconciliation",
                        format!("Rails reconciliation item {rails_id} references unmapped reconciliation_id {rails_recon_id}"),
                    );
                    continue;
                };

                let Some(lifecycle_status) = translate_item_lifecycle(raw_lifecycle) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "unknown_lifecycle_status",
                        format!("Rails reconciliation item {rails_id} has unknown lifecycle_status {raw_lifecycle}"),
                    );
                    continue;
                };

                let mapped_line_id = rails_line_id.and_then(|lid| line_map.get(&lid).copied());
                let mapped_ref_id = rails_line_ref_id
                    .and_then(|lid| line_map.get(&lid).copied())
                    .or(mapped_line_id);

                if lifecycle_status == ReconciliationItemLifecycle::Active && mapped_line_id.is_none() {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "unmapped_journal_line",
                        format!(
                            "Rails active reconciliation item {rails_id} references missing/unmapped \
                             journal_line_id {:?}; skipped",
                            rails_line_id
                        ),
                    );
                    continue;
                }

                let (created_by_kind, created_by_id) = match rails_created_by.and_then(|u| users_map.get(&u).copied()) {
                    Some(pid) => (Some(ActorKind::Person), Some(pid)),
                    None => (None, None),
                };

                let (ended_by_kind, ended_by_id, ended_at, end_reason) =
                    if lifecycle_status == ReconciliationItemLifecycle::Active {
                        (None, None, None, None)
                    } else {
                        let (ek, eid) = match rails_ended_by.and_then(|u| users_map.get(&u).copied()) {
                            Some(pid) => (Some(ActorKind::Person), Some(pid)),
                            None => (None, None),
                        };
                        let ea = raw_ended_at.unwrap_or_else(|| {
                            outcome.flag(
                            rails_id,
                            "missing_ended_at",
                            format!(
                                "Ended Rails reconciliation item {rails_id} had NULL ended_at; defaulted to updated_at"
                            ),
                        );
                            updated_at
                        });
                        let er = trim_non_empty(raw_end_reason).unwrap_or_else(|| {
                            outcome.flag(
                                rails_id,
                                "missing_end_reason",
                                format!("Ended Rails reconciliation item {rails_id} had blank end_reason; defaulted"),
                            );
                            "rails_import_unknown".to_owned()
                        });
                        (ek, eid, Some(ea), Some(er))
                    };

                let mutation_decision_id = rails_decision_id.and_then(|id| decision_map.get(&id).copied());
                let snapshot = raw_snapshot.unwrap_or_else(|| json!({}));
                let evidence = raw_evidence.unwrap_or_else(|| json!({}));
                let existing_id = existing_map.get(&rails_id).copied();

                let imp = ImportReconciliationItem {
                    reconciliation_id,
                    journal_line_id: mapped_line_id,
                    journal_line_reference_id: mapped_ref_id,
                    journal_line_snapshot: &snapshot,
                    cleared_on,
                    lifecycle_status,
                    created_by_kind,
                    created_by_id,
                    ended_by_kind,
                    ended_by_id,
                    ended_at,
                    end_reason: end_reason.as_deref(),
                    mutation_decision_id,
                    evidence: &evidence,
                    created_at,
                    updated_at,
                };

                match reconciliations::upsert_item_for_import(&mut cx.target_tx, cx.company_id, existing_id, imp).await
                {
                    Ok(id) => {
                        if existing_id.is_some() {
                            outcome.record_updated();
                        } else {
                            cx.record_id(RAILS_TABLE_RECONCILIATION_ITEMS, rails_id, id).await?;
                            outcome.record_imported();
                        }
                    }
                    Err(WriteError::LineAlreadyClaimed) if raw_recon_status == 0 => {
                        // A draft reconciliation held a line already claimed by a completed
                        // or invalidated reconciliation; preserve it as a reversed history row.
                        outcome.flag(
                            rails_id,
                            "draft_line_already_claimed",
                            format!(
                                "Rails draft reconciliation item {rails_id} referenced a journal line already \
                                 claimed by another reconciliation; imported as reversed history"
                            ),
                        );
                        let fallback = ImportReconciliationItem {
                            reconciliation_id,
                            journal_line_id: mapped_line_id,
                            journal_line_reference_id: mapped_ref_id,
                            journal_line_snapshot: &snapshot,
                            cleared_on,
                            lifecycle_status: ReconciliationItemLifecycle::Reversed,
                            created_by_kind,
                            created_by_id,
                            ended_by_kind: Some(ActorKind::System),
                            ended_by_id: None,
                            ended_at: Some(updated_at),
                            end_reason: Some("claimed_by_completed_reconciliation"),
                            mutation_decision_id,
                            evidence: &evidence,
                            created_at,
                            updated_at,
                        };
                        let id = reconciliations::upsert_item_for_import(
                            &mut cx.target_tx,
                            cx.company_id,
                            existing_id,
                            fallback,
                        )
                        .await?;
                        if existing_id.is_some() {
                            outcome.record_updated();
                        } else {
                            cx.record_id(RAILS_TABLE_RECONCILIATION_ITEMS, rails_id, id).await?;
                            outcome.record_imported();
                        }
                    }
                    Err(WriteError::LineAlreadyClaimed) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "line_already_claimed",
                            format!(
                                "Rails reconciliation item {rails_id} conflicts with an active item already \
                                 claiming journal_line {:?}; skipped",
                                mapped_line_id
                            ),
                        );
                    }
                    Err(err) => return Err(err.into()),
                }
            }

            Ok(outcome)
        })
    }
}
