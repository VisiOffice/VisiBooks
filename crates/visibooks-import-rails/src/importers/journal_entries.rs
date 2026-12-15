//! Imports Rails `books_journal_entries` and `books_journal_lines` into
//! VisiBooks `journal_entries` and `journal_lines`.
//!
//! Entries and lines are imported together so posted/reversed entries are
//! populated as drafts, validated against double-entry invariants, and
//! transitioned to `posted` / `reversed` while respecting all database
//! immutability and deferred balance triggers. Bad rows are skipped and
//! flagged without aborting the company import.
//!
//! Seam for issue #12 (segments): every imported line records its mapping in
//! `import_id_map` under `"books_journal_lines"` so a follow-up line-segments
//! importer can look up line UUIDs directly.

use std::collections::{HashMap, HashSet};

use anyhow::bail;
use chrono::{DateTime, NaiveDate, Utc};
use sqlx::{Acquire, PgConnection, Row};
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::ledger::{self, EntryKind, EntrySource, EntryStatus, EntryType, JournalEntry, JournalLine, Side};
use visibooks_store::import::UpsertOutcome;
use visibooks_store::new_id;

use crate::ImportContext;
use crate::importers::csv_uploads::RAILS_TABLE_CSV_UPLOADS;
use crate::importers::people::RAILS_TABLE_USERS;
use crate::importers::{BoxFuture, TableImporter};
use crate::report::TableOutcome;

pub use crate::importers::accounts::RAILS_TABLE_ACCOUNTS;
pub use crate::importers::periods::RAILS_TABLE_PERIODS;

pub const RAILS_TABLE_JOURNAL_ENTRIES: &str = "books_journal_entries";
pub const RAILS_TABLE_JOURNAL_LINES: &str = "books_journal_lines";
pub const RAILS_TABLE_CONTACTS: &str = "books_contacts";

fn translate_status(raw: i32) -> Option<EntryStatus> {
    Some(match raw {
        0 => EntryStatus::Draft,
        1 => EntryStatus::Posted,
        2 => EntryStatus::Reversed,
        _ => return None,
    })
}

fn translate_entry_type(raw: i32) -> Option<EntryType> {
    Some(match raw {
        0 => EntryType::Standard,
        1 => EntryType::Adjusting,
        2 => EntryType::Closing,
        3 => EntryType::Reversing,
        _ => return None,
    })
}

fn translate_source(raw: i32) -> Option<EntrySource> {
    Some(match raw {
        0 => EntrySource::Manual,
        1 => EntrySource::Import,
        2 => EntrySource::Rule,
        3 => EntrySource::OwnerAllocation,
        _ => return None,
    })
}

#[derive(Debug, Clone)]
struct PreparedLine {
    rails_id: i64,
    uuid: Uuid,
    account_id: Uuid,
    side: Side,
    amount: Cents,
    memo: Option<String>,
    position: i32,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone)]
struct PreparedEntry {
    rails_id: i64,
    uuid: Uuid,
    period_id: Uuid,
    entry_date: NaiveDate,
    memo: Option<String>,
    target_status: EntryStatus,
    entry_type: EntryType,
    source: EntrySource,
    kind: EntryKind,
    contact_id: Option<Uuid>,
    csv_upload_id: Option<Uuid>,
    created_by: Option<Uuid>,
    posted_at: Option<DateTime<Utc>>,
    rails_reversal_of_id: Option<i64>,
    rails_reversed_by_id: Option<i64>,
    rails_adjusts_entry_id: Option<i64>,
    adjustment_reason: Option<String>,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
    lines: Vec<PreparedLine>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ExistingLineSig {
    account_id: Uuid,
    side: Side,
    amount: Cents,
    memo: Option<String>,
    position: i32,
}

pub struct JournalEntriesImporter;

impl TableImporter for JournalEntriesImporter {
    fn table_name(&self) -> &'static str {
        RAILS_TABLE_JOURNAL_ENTRIES
    }

    fn import<'a>(&'a self, cx: &'a mut ImportContext) -> BoxFuture<'a, anyhow::Result<TableOutcome>> {
        Box::pin(async move {
            let mut outcome = TableOutcome::new(RAILS_TABLE_JOURNAL_ENTRIES);

            if !cx.rails_table_exists(RAILS_TABLE_JOURNAL_ENTRIES).await?
                || !cx.rails_table_exists(RAILS_TABLE_JOURNAL_LINES).await?
            {
                return Ok(outcome);
            }

            let entry_rows = sqlx::query(
                "SELECT id, period_id, entry_date, memo, status, entry_type, source, kind,
                        contact_id, created_by_user_id,
                        posted_at::timestamptz AS posted_at,
                        reversal_of_id, reversed_by_id, adjusts_entry_id, adjustment_reason,
                        created_at::timestamptz AS created_at,
                        updated_at::timestamptz AS updated_at
                 FROM books_journal_entries
                 WHERE owner_type = $1 AND owner_id = $2
                 ORDER BY id",
            )
            .bind(cx.rails_owner_type)
            .bind(cx.rails_company_id)
            .fetch_all(&mut *cx.rails_tx)
            .await?;

            if entry_rows.is_empty() {
                return Ok(outcome);
            }

            let rails_entry_ids: Vec<i64> = entry_rows.iter().map(|r| r.get("id")).collect();
            let line_rows = sqlx::query(
                "SELECT id, journal_entry_id, account_id, debit_amount_minor, credit_amount_minor,
                        memo, position,
                        created_at::timestamptz AS created_at,
                        updated_at::timestamptz AS updated_at
                 FROM books_journal_lines
                 WHERE journal_entry_id = ANY($1)
                 ORDER BY journal_entry_id ASC, position ASC NULLS LAST, id ASC",
            )
            .bind(&rails_entry_ids)
            .fetch_all(&mut *cx.rails_tx)
            .await?;

            let mut lines_by_rails_entry: HashMap<i64, Vec<&sqlx::postgres::PgRow>> = HashMap::new();
            for row in &line_rows {
                let je_id: i64 = row.get("journal_entry_id");
                lines_by_rails_entry.entry(je_id).or_default().push(row);
            }

            let period_map = cx.load_id_map(RAILS_TABLE_PERIODS).await?;
            let account_map = cx.load_id_map(RAILS_TABLE_ACCOUNTS).await?;
            let user_map = cx.load_id_map(RAILS_TABLE_USERS).await?;
            let contact_map = cx.load_id_map(RAILS_TABLE_CONTACTS).await?;
            let csv_upload_map = cx.load_id_map(RAILS_TABLE_CSV_UPLOADS).await?;
            let existing_entry_map = cx.load_id_map(RAILS_TABLE_JOURNAL_ENTRIES).await?;
            let existing_line_map = cx.load_id_map(RAILS_TABLE_JOURNAL_LINES).await?;

            // Load optional csv_upload_id links only if the column exists on the
            // Rails schema (keeps older minimal test schemas working).
            let has_csv_upload_col: bool = sqlx::query_scalar(
                "SELECT EXISTS (
                     SELECT 1 FROM pg_attribute
                     WHERE attrelid = to_regclass('books_journal_entries')
                       AND attname = 'csv_upload_id'
                       AND NOT attisdropped
                 )",
            )
            .fetch_one(&mut *cx.rails_tx)
            .await?;
            let mut rails_csv_upload_by_entry: HashMap<i64, i64> = HashMap::new();
            if has_csv_upload_col {
                let link_rows = sqlx::query(
                    "SELECT id, csv_upload_id
                     FROM books_journal_entries
                     WHERE owner_type = $1 AND owner_id = $2 AND csv_upload_id IS NOT NULL",
                )
                .bind(cx.rails_owner_type)
                .bind(cx.rails_company_id)
                .fetch_all(&mut *cx.rails_tx)
                .await?;
                for lr in link_rows {
                    rails_csv_upload_by_entry.insert(lr.get("id"), lr.get("csv_upload_id"));
                }
            }

            let mut prepared: Vec<PreparedEntry> = Vec::with_capacity(entry_rows.len());

            for row in &entry_rows {
                let rails_id: i64 = row.get("id");
                let rails_period_id: i64 = row.get("period_id");
                let entry_date: NaiveDate = row.get("entry_date");
                let memo: Option<String> = row.get("memo");
                let raw_status: i32 = row.get("status");
                let raw_entry_type: i32 = row.get("entry_type");
                let raw_source: i32 = row.get("source");
                let raw_kind: String = row.get("kind");
                let rails_contact_id: Option<i64> = row.get("contact_id");
                let rails_creator_id: Option<i64> = row.get("created_by_user_id");
                let raw_posted_at: Option<DateTime<Utc>> = row.get("posted_at");
                let rails_reversal_of_id: Option<i64> = row.get("reversal_of_id");
                let rails_reversed_by_id: Option<i64> = row.get("reversed_by_id");
                let rails_adjusts_entry_id: Option<i64> = row.get("adjusts_entry_id");
                let adjustment_reason: Option<String> = row.get("adjustment_reason");
                let created_at: DateTime<Utc> = row.get("created_at");
                let updated_at: DateTime<Utc> = row.get("updated_at");

                let Some(target_status) = translate_status(raw_status) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "unknown_status",
                        format!("Rails journal entry {rails_id} has unknown status {raw_status}; skipped"),
                    );
                    continue;
                };
                let Some(entry_type) = translate_entry_type(raw_entry_type) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "unknown_entry_type",
                        format!("Rails journal entry {rails_id} has unknown entry_type {raw_entry_type}; skipped"),
                    );
                    continue;
                };
                let Some(source) = translate_source(raw_source) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "unknown_source",
                        format!("Rails journal entry {rails_id} has unknown source {raw_source}; skipped"),
                    );
                    continue;
                };
                let Some(kind) = EntryKind::parse(&raw_kind) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "unknown_kind",
                        format!("Rails journal entry {rails_id} has unknown kind {raw_kind:?}; skipped"),
                    );
                    continue;
                };

                let Some(&period_id) = period_map.get(&rails_period_id) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "missing_period",
                        format!(
                            "Rails journal entry {rails_id} references period {rails_period_id} \
                             which was not found in imported periods; skipped"
                        ),
                    );
                    continue;
                };

                let created_by = match rails_creator_id {
                    Some(uid) => match user_map.get(&uid).copied() {
                        Some(pid) => Some(pid),
                        None => {
                            outcome.flag(
                                rails_id,
                                "missing_creator",
                                format!(
                                    "Rails journal entry {rails_id} references user {uid} \
                                     which was not found in imported users; created_by set to null"
                                ),
                            );
                            None
                        }
                    },
                    None => None,
                };

                let contact_id = match rails_contact_id {
                    Some(cid) => match contact_map.get(&cid).copied() {
                        Some(mapped) => Some(mapped),
                        None => {
                            outcome.flag(
                                rails_id,
                                "unmapped_contact",
                                format!(
                                    "Rails journal entry {rails_id} references contact {cid} \
                                     which is not mapped in import_id_map; contact_id set to null"
                                ),
                            );
                            None
                        }
                    },
                    None => None,
                };

                let csv_upload_id = match rails_csv_upload_by_entry.get(&rails_id).copied() {
                    Some(uid) => match csv_upload_map.get(&uid).copied() {
                        Some(mapped) => Some(mapped),
                        None => {
                            outcome.flag(
                                rails_id,
                                "missing_csv_upload",
                                format!(
                                    "Rails journal entry {rails_id} references csv_upload {uid} \
                                     which was not found in imported csv_uploads; csv_upload_id set to null"
                                ),
                            );
                            None
                        }
                    },
                    None => None,
                };

                let raw_lines = lines_by_rails_entry.get(&rails_id).map(Vec::as_slice).unwrap_or(&[]);
                let mut prep_lines = Vec::with_capacity(raw_lines.len());
                let mut domain_lines = Vec::with_capacity(raw_lines.len());
                let mut line_error = false;

                for (idx, lr) in raw_lines.iter().enumerate() {
                    let line_rails_id: i64 = lr.get("id");
                    let rails_account_id: i64 = lr.get("account_id");
                    let debit: i64 = lr.get("debit_amount_minor");
                    let credit: i64 = lr.get("credit_amount_minor");
                    let line_memo: Option<String> = lr.get("memo");
                    let position: i32 = lr.get::<Option<i32>, _>("position").unwrap_or((idx as i32) + 1);
                    let l_created_at: DateTime<Utc> = lr.get("created_at");
                    let l_updated_at: DateTime<Utc> = lr.get("updated_at");

                    let Some(&account_id) = account_map.get(&rails_account_id) else {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "missing_account",
                            format!(
                                "Rails journal entry {rails_id} line {line_rails_id} references account \
                                 {rails_account_id} which was not found in imported accounts; entry skipped"
                            ),
                        );
                        line_error = true;
                        break;
                    };

                    let domain_line =
                        match JournalLine::from_amounts(account_id, Cents(debit), Cents(credit), line_memo.clone()) {
                            Ok(dl) => dl,
                            Err(e) => {
                                outcome.record_skipped();
                                outcome.flag(
                                    rails_id,
                                    "invalid_line_amount",
                                    format!(
                                        "Rails journal entry {rails_id} line {line_rails_id} has invalid amounts \
                                         (debit={debit}, credit={credit}): {e}; entry skipped"
                                    ),
                                );
                                line_error = true;
                                break;
                            }
                        };

                    let line_uuid = existing_line_map.get(&line_rails_id).copied().unwrap_or_else(new_id);
                    prep_lines.push(PreparedLine {
                        rails_id: line_rails_id,
                        uuid: line_uuid,
                        account_id,
                        side: domain_line.side,
                        amount: domain_line.amount,
                        memo: line_memo,
                        position,
                        created_at: l_created_at,
                        updated_at: l_updated_at,
                    });
                    domain_lines.push(domain_line);
                }

                if line_error {
                    continue;
                }

                if target_status != EntryStatus::Draft {
                    let domain_entry = JournalEntry::new(entry_date, memo.clone(), domain_lines);
                    if let Err(e) = ledger::validate_entry(&domain_entry) {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            e.code(),
                            format!(
                                "Rails {} journal entry {rails_id} failed double-entry validation: {e}; skipped",
                                target_status.as_str()
                            ),
                        );
                        continue;
                    }
                }

                let posted_at = match target_status {
                    EntryStatus::Draft => None,
                    EntryStatus::Posted | EntryStatus::Reversed => match raw_posted_at {
                        Some(ts) => Some(ts),
                        None => {
                            outcome.flag(
                                rails_id,
                                "missing_posted_at",
                                format!(
                                    "Rails {} journal entry {rails_id} had null posted_at; \
                                     defaulted to updated_at",
                                    target_status.as_str()
                                ),
                            );
                            Some(updated_at)
                        }
                    },
                };

                let entry_uuid = existing_entry_map.get(&rails_id).copied().unwrap_or_else(new_id);
                prepared.push(PreparedEntry {
                    rails_id,
                    uuid: entry_uuid,
                    period_id,
                    entry_date,
                    memo,
                    target_status,
                    entry_type,
                    source,
                    kind,
                    contact_id,
                    csv_upload_id,
                    created_by,
                    posted_at,
                    rails_reversal_of_id,
                    rails_reversed_by_id,
                    rails_adjusts_entry_id,
                    adjustment_reason,
                    created_at,
                    updated_at,
                    lines: prep_lines,
                });
            }

            // Phase 1: insert new entries as `draft` (with self-links initially NULL)
            // plus their lines, or reconcile already-imported entries.
            let mut present_entries: HashMap<i64, Uuid> = existing_entry_map.clone();
            let mut current_statuses: HashMap<i64, EntryStatus> = HashMap::new();
            let mut phase_outcomes: HashMap<i64, UpsertOutcome> = HashMap::new();
            let mut failed_ids: HashSet<i64> = HashSet::new();

            for entry in &prepared {
                let mut sp = cx.target_tx.begin().await?;
                let existing = sqlx::query(
                    "SELECT status, period_id, entry_date, memo, entry_type, source, kind,
                            contact_id, csv_upload_id, created_by
                     FROM journal_entries WHERE id = $1",
                )
                .bind(entry.uuid)
                .fetch_optional(&mut *sp)
                .await?;

                if let Some(ex) = existing {
                    let raw_st: &str = ex.get("status");
                    let cur_status =
                        EntryStatus::parse(raw_st).ok_or_else(|| anyhow::anyhow!("invalid status in db: {raw_st}"))?;
                    let cur_period: Uuid = ex.get("period_id");
                    let cur_date: NaiveDate = ex.get("entry_date");
                    let cur_memo: Option<String> = ex.get("memo");
                    let cur_type: String = ex.get("entry_type");
                    let cur_source: String = ex.get("source");
                    let cur_kind: String = ex.get("kind");
                    let cur_contact: Option<Uuid> = ex.get("contact_id");
                    let cur_csv_upload: Option<Uuid> = ex.get("csv_upload_id");
                    let cur_creator: Option<Uuid> = ex.get("created_by");

                    match cur_status {
                        EntryStatus::Draft => {
                            let existing_lines = fetch_line_sigs(&mut sp, entry.uuid).await?;
                            let desired_lines: Vec<ExistingLineSig> = entry
                                .lines
                                .iter()
                                .map(|l| ExistingLineSig {
                                    account_id: l.account_id,
                                    side: l.side,
                                    amount: l.amount,
                                    memo: l.memo.clone(),
                                    position: l.position,
                                })
                                .collect();
                            let header_changed = cur_period != entry.period_id
                                || cur_date != entry.entry_date
                                || cur_memo != entry.memo
                                || cur_type != entry.entry_type.as_str()
                                || cur_source != entry.source.as_str()
                                || cur_kind != entry.kind.as_str()
                                || cur_contact != entry.contact_id
                                || cur_csv_upload != entry.csv_upload_id
                                || cur_creator != entry.created_by;
                            let lines_changed = existing_lines != desired_lines;

                            if header_changed || lines_changed {
                                let res = update_draft_entry(&mut sp, cx.company_id, entry, cx.now).await;
                                if let Err(e) = res {
                                    sp.rollback().await?;
                                    failed_ids.insert(entry.rails_id);
                                    outcome.record_skipped();
                                    outcome.flag(
                                        entry.rails_id,
                                        "update_failed",
                                        format!("failed to update draft entry {}: {e}", entry.rails_id),
                                    );
                                    continue;
                                }
                                phase_outcomes.insert(entry.rails_id, UpsertOutcome::Updated);
                            } else {
                                phase_outcomes.insert(entry.rails_id, UpsertOutcome::Unchanged);
                            }
                            sp.commit().await?;
                            present_entries.insert(entry.rails_id, entry.uuid);
                            current_statuses.insert(entry.rails_id, EntryStatus::Draft);
                        }
                        EntryStatus::Posted | EntryStatus::Reversed => {
                            let core_diverged = cur_period != entry.period_id
                                || cur_date != entry.entry_date
                                || cur_memo != entry.memo
                                || cur_type != entry.entry_type.as_str()
                                || cur_source != entry.source.as_str()
                                || cur_kind != entry.kind.as_str()
                                || cur_csv_upload != entry.csv_upload_id;
                            if core_diverged {
                                outcome.flag(
                                    entry.rails_id,
                                    "posted_entry_diverged",
                                    format!(
                                        "Rails entry {} differs from already-imported {} entry {}; \
                                         immutability preserved",
                                        entry.rails_id,
                                        cur_status.as_str(),
                                        entry.uuid
                                    ),
                                );
                            }
                            if cur_contact != entry.contact_id {
                                sqlx::query(
                                    "UPDATE journal_entries SET contact_id = $2, updated_at = $3 WHERE id = $1",
                                )
                                .bind(entry.uuid)
                                .bind(entry.contact_id)
                                .bind(entry.updated_at)
                                .execute(&mut *sp)
                                .await?;
                                phase_outcomes.insert(entry.rails_id, UpsertOutcome::Updated);
                            } else {
                                phase_outcomes.insert(entry.rails_id, UpsertOutcome::Unchanged);
                            }
                            sp.commit().await?;
                            present_entries.insert(entry.rails_id, entry.uuid);
                            current_statuses.insert(entry.rails_id, cur_status);
                        }
                    }
                } else {
                    match insert_draft_entry(&mut sp, cx.company_id, entry, cx.now).await {
                        Ok(()) => {
                            sp.commit().await?;
                            present_entries.insert(entry.rails_id, entry.uuid);
                            current_statuses.insert(entry.rails_id, EntryStatus::Draft);
                            phase_outcomes.insert(entry.rails_id, UpsertOutcome::Inserted);
                        }
                        Err(e) => {
                            sp.rollback().await?;
                            failed_ids.insert(entry.rails_id);
                            outcome.record_skipped();
                            outcome.flag(
                                entry.rails_id,
                                "insert_failed",
                                format!("failed to insert Rails journal entry {}: {e}", entry.rails_id),
                            );
                        }
                    }
                }
            }

            // Phase 2: attach reversal_of_id / adjusts_entry_id on still-draft
            // entries and transition target Posted/Reversed entries to `posted`.
            for entry in &prepared {
                if failed_ids.contains(&entry.rails_id) {
                    continue;
                }
                if current_statuses.get(&entry.rails_id) != Some(&EntryStatus::Draft) {
                    continue;
                }

                let reversal_of_uuid = resolve_link(
                    entry.rails_id,
                    entry.rails_reversal_of_id,
                    &present_entries,
                    &mut outcome,
                    "missing_reversal_of",
                    "reversal_of_id",
                );
                let adjusts_entry_uuid = resolve_link(
                    entry.rails_id,
                    entry.rails_adjusts_entry_id,
                    &present_entries,
                    &mut outcome,
                    "missing_adjusts_entry",
                    "adjusts_entry_id",
                );
                let adjustment_reason = adjusts_entry_uuid.and(entry.adjustment_reason.as_deref());

                let needs_link_update = reversal_of_uuid.is_some() || adjusts_entry_uuid.is_some();
                let needs_post = entry.target_status != EntryStatus::Draft;

                if !needs_link_update && !needs_post {
                    continue;
                }

                let mut sp = cx.target_tx.begin().await?;
                let res: anyhow::Result<()> = async {
                    if needs_link_update {
                        sqlx::query(
                            "UPDATE journal_entries
                             SET reversal_of_id = $2, adjusts_entry_id = $3,
                                 adjustment_reason = $4, updated_at = $5
                             WHERE id = $1 AND status = 'draft'",
                        )
                        .bind(entry.uuid)
                        .bind(reversal_of_uuid)
                        .bind(adjusts_entry_uuid)
                        .bind(adjustment_reason)
                        .bind(entry.updated_at)
                        .execute(&mut *sp)
                        .await?;
                    }
                    if needs_post {
                        sqlx::query(
                            "UPDATE journal_entries
                             SET status = 'posted', posted_at = $2, updated_at = $3
                             WHERE id = $1 AND status = 'draft'",
                        )
                        .bind(entry.uuid)
                        .bind(entry.posted_at)
                        .bind(entry.updated_at)
                        .execute(&mut *sp)
                        .await?;
                    }
                    Ok(())
                }
                .await;

                match res {
                    Ok(()) => {
                        sp.commit().await?;
                        if needs_post {
                            current_statuses.insert(entry.rails_id, EntryStatus::Posted);
                        }
                        if phase_outcomes.get(&entry.rails_id) == Some(&UpsertOutcome::Unchanged) {
                            phase_outcomes.insert(entry.rails_id, UpsertOutcome::Updated);
                        }
                    }
                    Err(e) => {
                        sp.rollback().await?;
                        outcome.flag(
                            entry.rails_id,
                            "post_transition_failed",
                            format!(
                                "Rails journal entry {} could not transition to posted: {e}",
                                entry.rails_id
                            ),
                        );
                    }
                }
            }

            // Phase 3: transition Posted -> Reversed with reversed_by_id once
            // every reversal target exists.
            for entry in &prepared {
                if failed_ids.contains(&entry.rails_id) {
                    continue;
                }
                if entry.target_status != EntryStatus::Reversed {
                    continue;
                }
                if current_statuses.get(&entry.rails_id) != Some(&EntryStatus::Posted) {
                    continue;
                }

                let Some(reversed_by_uuid) = resolve_link(
                    entry.rails_id,
                    entry.rails_reversed_by_id,
                    &present_entries,
                    &mut outcome,
                    "missing_reversed_by",
                    "reversed_by_id",
                ) else {
                    if entry.rails_reversed_by_id.is_none() {
                        outcome.flag(
                            entry.rails_id,
                            "missing_reversed_by",
                            format!(
                                "Rails reversed journal entry {} has null reversed_by_id; left as posted",
                                entry.rails_id
                            ),
                        );
                    }
                    continue;
                };

                let mut sp = cx.target_tx.begin().await?;
                let res = sqlx::query(
                    "UPDATE journal_entries
                     SET status = 'reversed', reversed_by_id = $2, updated_at = $3
                     WHERE id = $1 AND status = 'posted'",
                )
                .bind(entry.uuid)
                .bind(reversed_by_uuid)
                .bind(entry.updated_at)
                .execute(&mut *sp)
                .await;

                match res {
                    Ok(_) => {
                        sp.commit().await?;
                        current_statuses.insert(entry.rails_id, EntryStatus::Reversed);
                        if phase_outcomes.get(&entry.rails_id) == Some(&UpsertOutcome::Unchanged) {
                            phase_outcomes.insert(entry.rails_id, UpsertOutcome::Updated);
                        }
                    }
                    Err(e) => {
                        sp.rollback().await?;
                        outcome.flag(
                            entry.rails_id,
                            "reverse_transition_failed",
                            format!(
                                "Rails journal entry {} could not transition to reversed: {e}",
                                entry.rails_id
                            ),
                        );
                    }
                }
            }

            for entry in &prepared {
                if let Some(u) = phase_outcomes.get(&entry.rails_id).copied() {
                    outcome.record_upsert(u);
                }
            }

            Ok(outcome)
        })
    }
}

fn resolve_link(
    rails_id: i64,
    target_rails_id: Option<i64>,
    present: &HashMap<i64, Uuid>,
    outcome: &mut TableOutcome,
    flag_code: &'static str,
    column: &str,
) -> Option<Uuid> {
    let tid = target_rails_id?;
    if tid == rails_id {
        outcome.flag(
            rails_id,
            flag_code,
            format!("Rails journal entry {rails_id} has self-referencing {column}; cleared"),
        );
        return None;
    }
    match present.get(&tid).copied() {
        Some(uuid) => Some(uuid),
        None => {
            outcome.flag(
                rails_id,
                flag_code,
                format!(
                    "Rails journal entry {rails_id} references {column}={tid} \
                     which was not imported; link cleared"
                ),
            );
            None
        }
    }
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

async fn fetch_line_sigs(conn: &mut PgConnection, entry_id: Uuid) -> anyhow::Result<Vec<ExistingLineSig>> {
    let rows = sqlx::query(
        "SELECT account_id, side, amount_cents, memo, position
         FROM journal_lines
         WHERE journal_entry_id = $1
         ORDER BY position ASC, id ASC",
    )
    .bind(entry_id)
    .fetch_all(&mut *conn)
    .await?;

    rows.iter()
        .map(|r| {
            let raw_side: &str = r.get("side");
            let side = Side::parse(raw_side).ok_or_else(|| anyhow::anyhow!("invalid side in db: {raw_side}"))?;
            Ok(ExistingLineSig {
                account_id: r.get("account_id"),
                side,
                amount: Cents(r.get("amount_cents")),
                memo: r.get("memo"),
                position: r.get("position"),
            })
        })
        .collect()
}

async fn insert_draft_entry(
    conn: &mut PgConnection,
    company_id: Uuid,
    entry: &PreparedEntry,
    at: DateTime<Utc>,
) -> anyhow::Result<()> {
    sqlx::query(
        "INSERT INTO journal_entries (
             id, company_id, period_id, entry_date, memo,
             status, entry_type, source, kind, contact_id, csv_upload_id, created_by,
             edit_revision, created_at, updated_at
         ) VALUES ($1, $2, $3, $4, $5, 'draft', $6, $7, $8, $9, $10, $11, 0, $12, $13)",
    )
    .bind(entry.uuid)
    .bind(company_id)
    .bind(entry.period_id)
    .bind(entry.entry_date)
    .bind(&entry.memo)
    .bind(entry.entry_type.as_str())
    .bind(entry.source.as_str())
    .bind(entry.kind.as_str())
    .bind(entry.contact_id)
    .bind(entry.csv_upload_id)
    .bind(entry.created_by)
    .bind(entry.created_at)
    .bind(entry.updated_at)
    .execute(&mut *conn)
    .await?;

    insert_prepared_lines(conn, company_id, entry.uuid, &entry.lines, at).await?;
    record_id_on_conn(
        conn,
        company_id,
        RAILS_TABLE_JOURNAL_ENTRIES,
        entry.rails_id,
        entry.uuid,
        at,
    )
    .await?;
    Ok(())
}

async fn update_draft_entry(
    conn: &mut PgConnection,
    company_id: Uuid,
    entry: &PreparedEntry,
    at: DateTime<Utc>,
) -> anyhow::Result<()> {
    sqlx::query(
        "UPDATE journal_entries
         SET period_id = $2, entry_date = $3, memo = $4, entry_type = $5,
             source = $6, kind = $7, contact_id = $8, csv_upload_id = $9,
             created_by = $10, updated_at = $11
         WHERE id = $1 AND status = 'draft'",
    )
    .bind(entry.uuid)
    .bind(entry.period_id)
    .bind(entry.entry_date)
    .bind(&entry.memo)
    .bind(entry.entry_type.as_str())
    .bind(entry.source.as_str())
    .bind(entry.kind.as_str())
    .bind(entry.contact_id)
    .bind(entry.csv_upload_id)
    .bind(entry.created_by)
    .bind(entry.updated_at)
    .execute(&mut *conn)
    .await?;

    sqlx::query("DELETE FROM journal_lines WHERE journal_entry_id = $1")
        .bind(entry.uuid)
        .execute(&mut *conn)
        .await?;
    insert_prepared_lines(conn, company_id, entry.uuid, &entry.lines, at).await?;
    Ok(())
}

async fn insert_prepared_lines(
    conn: &mut PgConnection,
    company_id: Uuid,
    entry_id: Uuid,
    lines: &[PreparedLine],
    at: DateTime<Utc>,
) -> anyhow::Result<()> {
    for line in lines {
        sqlx::query(
            "INSERT INTO journal_lines (
                 id, company_id, journal_entry_id, account_id,
                 side, amount_cents, memo, position, created_at, updated_at
             ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)",
        )
        .bind(line.uuid)
        .bind(company_id)
        .bind(entry_id)
        .bind(line.account_id)
        .bind(line.side.as_str())
        .bind(line.amount.0)
        .bind(&line.memo)
        .bind(line.position)
        .bind(line.created_at)
        .bind(line.updated_at)
        .execute(&mut *conn)
        .await?;

        record_id_on_conn(
            conn,
            company_id,
            RAILS_TABLE_JOURNAL_LINES,
            line.rails_id,
            line.uuid,
            at,
        )
        .await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn translates_rails_enums() {
        assert_eq!(translate_status(0), Some(EntryStatus::Draft));
        assert_eq!(translate_status(1), Some(EntryStatus::Posted));
        assert_eq!(translate_status(2), Some(EntryStatus::Reversed));
        assert_eq!(translate_status(9), None);

        assert_eq!(translate_entry_type(0), Some(EntryType::Standard));
        assert_eq!(translate_entry_type(1), Some(EntryType::Adjusting));
        assert_eq!(translate_entry_type(2), Some(EntryType::Closing));
        assert_eq!(translate_entry_type(3), Some(EntryType::Reversing));
        assert_eq!(translate_entry_type(4), None);

        assert_eq!(translate_source(0), Some(EntrySource::Manual));
        assert_eq!(translate_source(1), Some(EntrySource::Import));
        assert_eq!(translate_source(2), Some(EntrySource::Rule));
        assert_eq!(translate_source(3), Some(EntrySource::OwnerAllocation));
        assert_eq!(translate_source(7), None);
    }
}
