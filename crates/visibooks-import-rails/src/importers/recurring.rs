//! Imports Rails recurring journal entries, lines, immutable rule versions, and
//! scheduled entries into VisiBooks:
//!
//! - `books_recurring_journal_entries` + `books_recurring_entry_lines`
//!   -> `recurring_journal_entries` + `recurring_entry_lines`
//! - `books_rule_versions` (`rule_type = 'Books::RecurringJournalEntry'`)
//!   -> `recurring_rule_versions`
//! - `books_scheduled_entries` -> `scheduled_entries` (linking posted rows to
//!   imported `journal_entries` and `recurring_rule_versions`)
//!
//! All three importers are idempotent, map IDs through `import_id_map`, isolate
//! each row in a Postgres savepoint, and flag/skip bad rows without aborting
//! the company import.

use std::collections::HashMap;

use anyhow::bail;
use chrono::{DateTime, NaiveDate, Utc};
use serde_json::Value;
use sqlx::{Acquire, PgConnection, Row};
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::ledger::{EntryType, JournalLine, ManualEntryType, Side};
use visibooks_domain::recurring::{
    self as domain, Frequency, RecurringDefinition, RecurringLine, RecurringSource, RecurringStatus, ScheduledStatus,
};
use visibooks_store::import::UpsertOutcome;
use visibooks_store::new_id;

use crate::ImportContext;
use crate::importers::journal_entries::{RAILS_TABLE_ACCOUNTS, RAILS_TABLE_CONTACTS, RAILS_TABLE_JOURNAL_ENTRIES};
use crate::importers::people::RAILS_TABLE_USERS;
use crate::importers::{BoxFuture, TableImporter};
use crate::report::TableOutcome;

pub const RAILS_TABLE_RECURRING_ENTRIES: &str = "books_recurring_journal_entries";
pub const RAILS_TABLE_RECURRING_LINES: &str = "books_recurring_entry_lines";
pub const RAILS_TABLE_RULE_VERSIONS: &str = "books_rule_versions";
pub const RAILS_TABLE_SCHEDULED_ENTRIES: &str = "books_scheduled_entries";
pub const RAILS_RULE_TYPE_RECURRING: &str = "Books::RecurringJournalEntry";

fn translate_recurring_status(raw: i32) -> Option<RecurringStatus> {
    Some(match raw {
        0 => RecurringStatus::Active,
        1 => RecurringStatus::Paused,
        2 => RecurringStatus::Terminated,
        _ => return None,
    })
}

fn translate_frequency(raw: i32) -> Option<Frequency> {
    Some(match raw {
        0 => Frequency::Monthly,
        1 => Frequency::Quarterly,
        2 => Frequency::Annually,
        _ => return None,
    })
}

fn translate_entry_type(raw: &str) -> Option<ManualEntryType> {
    match EntryType::parse(raw) {
        Some(EntryType::Standard) => Some(ManualEntryType::Standard),
        Some(EntryType::Adjusting) => Some(ManualEntryType::Adjusting),
        _ => None,
    }
}

fn translate_source(raw: Option<&str>) -> Option<RecurringSource> {
    match raw.map(str::trim).filter(|s| !s.is_empty()) {
        None | Some("manual") => Some(RecurringSource::Manual),
        Some("fixed_asset") => Some(RecurringSource::FixedAsset),
        Some(_) => None,
    }
}

fn translate_scheduled_status(raw: i32) -> Option<ScheduledStatus> {
    Some(match raw {
        0 => ScheduledStatus::Pending,
        1 => ScheduledStatus::Posted,
        2 => ScheduledStatus::Skipped,
        _ => return None,
    })
}

fn normalize_sha256(raw: &str) -> Option<String> {
    let s = raw.trim().to_ascii_lowercase();
    if s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        Some(s)
    } else {
        None
    }
}

/// Rewrites Rails integer `account_id` and `contact_id` fields inside
/// `snapshot.lines` to their mapped VisiBooks UUIDs when present in
/// `import_id_map`.
fn remap_rule_snapshot_ids(
    mut snapshot: Value,
    account_map: &HashMap<i64, Uuid>,
    contact_map: &HashMap<i64, Uuid>,
) -> Value {
    if let Some(lines) = snapshot.get_mut("lines").and_then(Value::as_array_mut) {
        for line in lines {
            if let Some(obj) = line.as_object_mut() {
                if let Some(rails_aid) = obj.get("account_id").and_then(Value::as_i64)
                    && let Some(mapped) = account_map.get(&rails_aid)
                {
                    obj.insert("account_id".into(), Value::String(mapped.to_string()));
                }
                if let Some(rails_cid) = obj.get("contact_id").and_then(Value::as_i64)
                    && let Some(mapped) = contact_map.get(&rails_cid)
                {
                    obj.insert("contact_id".into(), Value::String(mapped.to_string()));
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

#[derive(Debug, Clone)]
struct PreparedRecurringLine {
    rails_id: i64,
    uuid: Uuid,
    account_id: Uuid,
    side: Side,
    amount: Cents,
    memo: Option<String>,
    contact_id: Option<Uuid>,
    position: i32,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ExistingLineSig {
    account_id: Uuid,
    side: Side,
    amount: Cents,
    memo: Option<String>,
    contact_id: Option<Uuid>,
    position: i32,
}

pub struct RecurringEntriesImporter;

impl TableImporter for RecurringEntriesImporter {
    fn table_name(&self) -> &'static str {
        RAILS_TABLE_RECURRING_ENTRIES
    }

    fn import<'a>(&'a self, cx: &'a mut ImportContext) -> BoxFuture<'a, anyhow::Result<TableOutcome>> {
        Box::pin(async move {
            let mut outcome = TableOutcome::new(RAILS_TABLE_RECURRING_ENTRIES);

            if !cx.rails_table_exists(RAILS_TABLE_RECURRING_ENTRIES).await?
                || !cx.rails_table_exists(RAILS_TABLE_RECURRING_LINES).await?
            {
                return Ok(outcome);
            }

            let entry_rows = sqlx::query(
                "SELECT id, name, memo, status, frequency, posting_day, start_date, end_date,
                        entry_type, schedule_horizon_months, source, created_by_user_id,
                        created_at::timestamptz AS created_at,
                        updated_at::timestamptz AS updated_at
                 FROM books_recurring_journal_entries
                 WHERE owner_type = $1 AND owner_id = $2
                 ORDER BY id ASC",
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
                "SELECT id, recurring_journal_entry_id, account_id, debit_minor, credit_minor,
                        memo, contact_id, position,
                        created_at::timestamptz AS created_at,
                        updated_at::timestamptz AS updated_at
                 FROM books_recurring_entry_lines
                 WHERE recurring_journal_entry_id = ANY($1)
                 ORDER BY recurring_journal_entry_id ASC, position ASC, id ASC",
            )
            .bind(&rails_entry_ids)
            .fetch_all(&mut *cx.rails_tx)
            .await?;

            let mut lines_by_entry: HashMap<i64, Vec<&sqlx::postgres::PgRow>> = HashMap::new();
            for row in &line_rows {
                let parent_id: i64 = row.get("recurring_journal_entry_id");
                lines_by_entry.entry(parent_id).or_default().push(row);
            }

            let user_map = cx.load_id_map(RAILS_TABLE_USERS).await?;
            let account_map = cx.load_id_map(RAILS_TABLE_ACCOUNTS).await?;
            let contact_map = cx.load_id_map(RAILS_TABLE_CONTACTS).await?;
            let mut recurring_map = cx.load_id_map(RAILS_TABLE_RECURRING_ENTRIES).await?;
            let mut line_map = cx.load_id_map(RAILS_TABLE_RECURRING_LINES).await?;

            for row in &entry_rows {
                let rails_id: i64 = row.get("id");
                let raw_name: String = row.get("name");
                let name = raw_name.trim().to_owned();
                let raw_memo: Option<String> = row.get("memo");
                let memo = raw_memo
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                let raw_status: i32 = row.get("status");
                let raw_freq: i32 = row.get("frequency");
                let raw_posting_day: i32 = row.get("posting_day");
                let start_date: NaiveDate = row.get("start_date");
                let end_date: Option<NaiveDate> = row.get("end_date");
                let raw_entry_type: String = row.get("entry_type");
                let raw_horizon: i32 = row.get("schedule_horizon_months");
                let raw_source: Option<String> = row.get("source");
                let rails_created_by: Option<i64> = row.get("created_by_user_id");
                let created_at: DateTime<Utc> = row.get("created_at");
                let updated_at: DateTime<Utc> = row.get("updated_at");

                let Some(status) = translate_recurring_status(raw_status) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "unknown_status",
                        format!("Rails recurring entry {rails_id} has unknown status {raw_status}; skipped"),
                    );
                    continue;
                };
                let Some(frequency) = translate_frequency(raw_freq) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "unknown_frequency",
                        format!("Rails recurring entry {rails_id} has unknown frequency {raw_freq}; skipped"),
                    );
                    continue;
                };
                let Some(entry_type) = translate_entry_type(&raw_entry_type) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "unknown_entry_type",
                        format!("Rails recurring entry {rails_id} has unknown entry_type {raw_entry_type:?}; skipped"),
                    );
                    continue;
                };
                let Some(source) = translate_source(raw_source.as_deref()) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "unknown_source",
                        format!("Rails recurring entry {rails_id} has unknown source {raw_source:?}; skipped"),
                    );
                    continue;
                };
                let Ok(posting_day) = u8::try_from(raw_posting_day) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "invalid_posting_day",
                        format!("Rails recurring entry {rails_id} has invalid posting_day {raw_posting_day}; skipped"),
                    );
                    continue;
                };
                let Ok(schedule_horizon_months) = u16::try_from(raw_horizon) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "invalid_schedule_horizon",
                        format!(
                            "Rails recurring entry {rails_id} has invalid schedule_horizon_months {raw_horizon}; skipped"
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
                                    "Rails recurring entry {rails_id} references created_by_user_id={uid} \
                                     which was not found in imported users; created_by set to null"
                                ),
                            );
                            None
                        }
                    },
                    None => None,
                };

                let raw_lines = lines_by_entry.get(&rails_id).map(Vec::as_slice).unwrap_or(&[]);
                let mut prepared_lines = Vec::with_capacity(raw_lines.len());
                let mut line_error: Option<(&'static str, String)> = None;

                for lrow in raw_lines {
                    let line_rails_id: i64 = lrow.get("id");
                    let rails_account_id: i64 = lrow.get("account_id");
                    let Some(account_id) = account_map.get(&rails_account_id).copied() else {
                        line_error = Some((
                            "missing_account",
                            format!(
                                "Rails recurring entry {rails_id} line {line_rails_id} references unmapped \
                                 account_id={rails_account_id}; skipped"
                            ),
                        ));
                        break;
                    };

                    let debit = Cents(lrow.get("debit_minor"));
                    let credit = Cents(lrow.get("credit_minor"));
                    let raw_line_memo: Option<String> = lrow.get("memo");
                    let line_memo = raw_line_memo
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned);
                    let jl = match JournalLine::from_amounts(account_id, debit, credit, line_memo.clone()) {
                        Ok(l) => l,
                        Err(e) => {
                            line_error = Some((
                                "invalid_line",
                                format!("Rails recurring entry {rails_id} line {line_rails_id} invalid: {e}; skipped"),
                            ));
                            break;
                        }
                    };

                    let rails_contact_id: Option<i64> = lrow.get("contact_id");
                    let contact_id = match rails_contact_id {
                        Some(cid) => match contact_map.get(&cid).copied() {
                            Some(mapped) => Some(mapped),
                            None => {
                                outcome.flag(
                                    rails_id,
                                    "unmapped_line_contact",
                                    format!(
                                        "Rails recurring entry {rails_id} line {line_rails_id} references \
                                         contact_id={cid} which is not mapped in import_id_map; contact_id set to null"
                                    ),
                                );
                                None
                            }
                        },
                        None => None,
                    };

                    let line_uuid = line_map.get(&line_rails_id).copied().unwrap_or_else(new_id);
                    prepared_lines.push(PreparedRecurringLine {
                        rails_id: line_rails_id,
                        uuid: line_uuid,
                        account_id,
                        side: jl.side,
                        amount: jl.amount,
                        memo: line_memo,
                        contact_id,
                        position: lrow.get("position"),
                        created_at: lrow.get("created_at"),
                        updated_at: lrow.get("updated_at"),
                    });
                }

                if let Some((code, msg)) = line_error {
                    outcome.record_skipped();
                    outcome.flag(rails_id, code, msg);
                    continue;
                }

                let def = RecurringDefinition {
                    name: name.clone(),
                    memo: memo.clone(),
                    frequency,
                    posting_day,
                    start_date,
                    end_date,
                    entry_type,
                    schedule_horizon_months,
                    source,
                    auto_post: false,
                    lines: prepared_lines
                        .iter()
                        .map(|l| RecurringLine {
                            account_id: l.account_id,
                            side: l.side,
                            amount: l.amount,
                            memo: l.memo.clone(),
                            contact_id: l.contact_id,
                            position: l.position,
                        })
                        .collect(),
                };
                if let Err(e) = domain::validate_definition(&def) {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        e.code(),
                        format!("Rails recurring entry {rails_id} failed validation: {e}; skipped"),
                    );
                    continue;
                }

                let entry_uuid = recurring_map.get(&rails_id).copied().unwrap_or_else(new_id);
                let mut sp = cx.target_tx.begin().await?;

                let existing = sqlx::query(
                    "SELECT name, memo, status, frequency, posting_day, start_date, end_date,
                            entry_type, schedule_horizon_months, source, created_by
                     FROM recurring_journal_entries
                     WHERE id = $1",
                )
                .bind(entry_uuid)
                .fetch_optional(&mut *sp)
                .await?;

                let upsert_res: anyhow::Result<UpsertOutcome> = async {
                    if let Some(ex) = existing {
                        let cur_name: String = ex.get("name");
                        let cur_memo: Option<String> = ex.get("memo");
                        let cur_status: String = ex.get("status");
                        let cur_freq: String = ex.get("frequency");
                        let cur_day: i16 = ex.get("posting_day");
                        let cur_start: NaiveDate = ex.get("start_date");
                        let cur_end: Option<NaiveDate> = ex.get("end_date");
                        let cur_type: String = ex.get("entry_type");
                        let cur_horizon: i16 = ex.get("schedule_horizon_months");
                        let cur_source: String = ex.get("source");
                        let cur_created_by: Option<Uuid> = ex.get("created_by");

                        let ex_line_rows = sqlx::query(
                            "SELECT account_id, side, amount_cents, memo, contact_id, position
                             FROM recurring_entry_lines
                             WHERE recurring_entry_id = $1
                             ORDER BY position ASC, id ASC",
                        )
                        .bind(entry_uuid)
                        .fetch_all(&mut *sp)
                        .await?;

                        let ex_sigs: Vec<ExistingLineSig> = ex_line_rows
                            .iter()
                            .map(|r| {
                                let raw_s: &str = r.get("side");
                                Ok(ExistingLineSig {
                                    account_id: r.get("account_id"),
                                    side: Side::parse(raw_s).ok_or_else(|| anyhow::anyhow!("bad side {raw_s}"))?,
                                    amount: Cents(r.get("amount_cents")),
                                    memo: r.get("memo"),
                                    contact_id: r.get("contact_id"),
                                    position: r.get("position"),
                                })
                            })
                            .collect::<anyhow::Result<_>>()?;

                        let new_sigs: Vec<ExistingLineSig> = prepared_lines
                            .iter()
                            .map(|l| ExistingLineSig {
                                account_id: l.account_id,
                                side: l.side,
                                amount: l.amount,
                                memo: l.memo.clone(),
                                contact_id: l.contact_id,
                                position: l.position,
                            })
                            .collect();

                        let changed = cur_name != name
                            || cur_memo != memo
                            || cur_status != status.as_str()
                            || cur_freq != frequency.as_str()
                            || cur_day != i16::from(posting_day)
                            || cur_start != start_date
                            || cur_end != end_date
                            || cur_type != EntryType::from(entry_type).as_str()
                            || cur_horizon != i16::try_from(schedule_horizon_months)?
                            || cur_source != source.as_str()
                            || cur_created_by != created_by
                            || ex_sigs != new_sigs;

                        if !changed {
                            for l in &prepared_lines {
                                record_id_on_conn(
                                    &mut sp,
                                    cx.company_id,
                                    RAILS_TABLE_RECURRING_LINES,
                                    l.rails_id,
                                    l.uuid,
                                    cx.now,
                                )
                                .await?;
                            }
                            return Ok(UpsertOutcome::Unchanged);
                        }

                        sqlx::query(
                            "UPDATE recurring_journal_entries
                             SET name = $2, memo = $3, status = $4, frequency = $5,
                                 posting_day = $6, start_date = $7, end_date = $8,
                                 entry_type = $9, schedule_horizon_months = $10,
                                 source = $11, created_by = $12, updated_at = $13
                             WHERE id = $1",
                        )
                        .bind(entry_uuid)
                        .bind(&name)
                        .bind(memo.as_deref())
                        .bind(status.as_str())
                        .bind(frequency.as_str())
                        .bind(i16::from(posting_day))
                        .bind(start_date)
                        .bind(end_date)
                        .bind(EntryType::from(entry_type).as_str())
                        .bind(i16::try_from(schedule_horizon_months)?)
                        .bind(source.as_str())
                        .bind(created_by)
                        .bind(updated_at)
                        .execute(&mut *sp)
                        .await?;

                        if ex_sigs != new_sigs {
                            sqlx::query("DELETE FROM recurring_entry_lines WHERE recurring_entry_id = $1")
                                .bind(entry_uuid)
                                .execute(&mut *sp)
                                .await?;
                            insert_imported_lines(&mut sp, cx.company_id, entry_uuid, &prepared_lines, cx.now).await?;
                        }

                        Ok(UpsertOutcome::Updated)
                    } else {
                        sqlx::query(
                            "INSERT INTO recurring_journal_entries (
                                 id, company_id, name, memo, status, frequency, posting_day,
                                 start_date, end_date, entry_type, schedule_horizon_months,
                                 source, created_by, created_at, updated_at
                             ) VALUES (
                                 $1, $2, $3, $4, $5, $6, $7,
                                 $8, $9, $10, $11,
                                 $12, $13, $14, $15
                             )",
                        )
                        .bind(entry_uuid)
                        .bind(cx.company_id)
                        .bind(&name)
                        .bind(memo.as_deref())
                        .bind(status.as_str())
                        .bind(frequency.as_str())
                        .bind(i16::from(posting_day))
                        .bind(start_date)
                        .bind(end_date)
                        .bind(EntryType::from(entry_type).as_str())
                        .bind(i16::try_from(schedule_horizon_months)?)
                        .bind(source.as_str())
                        .bind(created_by)
                        .bind(created_at)
                        .bind(updated_at)
                        .execute(&mut *sp)
                        .await?;

                        insert_imported_lines(&mut sp, cx.company_id, entry_uuid, &prepared_lines, cx.now).await?;

                        record_id_on_conn(
                            &mut sp,
                            cx.company_id,
                            RAILS_TABLE_RECURRING_ENTRIES,
                            rails_id,
                            entry_uuid,
                            cx.now,
                        )
                        .await?;

                        Ok(UpsertOutcome::Inserted)
                    }
                }
                .await;

                match upsert_res {
                    Ok(u) => {
                        sp.commit().await?;
                        recurring_map.insert(rails_id, entry_uuid);
                        for l in &prepared_lines {
                            line_map.insert(l.rails_id, l.uuid);
                        }
                        outcome.record_upsert(u);
                    }
                    Err(e) => {
                        sp.rollback().await?;
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "upsert_failed",
                            format!("failed to import Rails recurring entry {rails_id}: {e}"),
                        );
                    }
                }
            }

            Ok(outcome)
        })
    }
}

async fn insert_imported_lines(
    conn: &mut PgConnection,
    company_id: Uuid,
    recurring_entry_id: Uuid,
    lines: &[PreparedRecurringLine],
    at: DateTime<Utc>,
) -> anyhow::Result<()> {
    for l in lines {
        sqlx::query(
            "INSERT INTO recurring_entry_lines (
                 id, company_id, recurring_entry_id, account_id,
                 side, amount_cents, memo, contact_id, position, created_at, updated_at
             ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)",
        )
        .bind(l.uuid)
        .bind(company_id)
        .bind(recurring_entry_id)
        .bind(l.account_id)
        .bind(l.side.as_str())
        .bind(l.amount.0)
        .bind(l.memo.as_deref())
        .bind(l.contact_id)
        .bind(l.position)
        .bind(l.created_at)
        .bind(l.updated_at)
        .execute(&mut *conn)
        .await?;

        record_id_on_conn(conn, company_id, RAILS_TABLE_RECURRING_LINES, l.rails_id, l.uuid, at).await?;
    }
    Ok(())
}

pub struct RuleVersionsImporter;

impl TableImporter for RuleVersionsImporter {
    fn table_name(&self) -> &'static str {
        RAILS_TABLE_RULE_VERSIONS
    }

    fn import<'a>(&'a self, cx: &'a mut ImportContext) -> BoxFuture<'a, anyhow::Result<TableOutcome>> {
        Box::pin(async move {
            let mut outcome = TableOutcome::new(RAILS_TABLE_RULE_VERSIONS);

            if !cx.rails_table_exists(RAILS_TABLE_RULE_VERSIONS).await? {
                return Ok(outcome);
            }

            let rows = sqlx::query(
                "SELECT id, rule_id, version_number, definition_sha256, snapshot, evidence,
                        source, created_by_user_id,
                        created_at::timestamptz AS created_at
                 FROM books_rule_versions
                 WHERE owner_type = $1
                   AND owner_id = $2
                   AND rule_type = $3
                 ORDER BY rule_id ASC, version_number ASC, id ASC",
            )
            .bind(cx.rails_owner_type)
            .bind(cx.rails_company_id)
            .bind(RAILS_RULE_TYPE_RECURRING)
            .fetch_all(&mut *cx.rails_tx)
            .await?;

            if rows.is_empty() {
                return Ok(outcome);
            }

            let user_map = cx.load_id_map(RAILS_TABLE_USERS).await?;
            let account_map = cx.load_id_map(RAILS_TABLE_ACCOUNTS).await?;
            let contact_map = cx.load_id_map(RAILS_TABLE_CONTACTS).await?;
            let recurring_map = cx.load_id_map(RAILS_TABLE_RECURRING_ENTRIES).await?;
            let mut version_map = cx.load_id_map(RAILS_TABLE_RULE_VERSIONS).await?;

            // Track highest version_number per recurring_entry_id so we set current_rule_version_id.
            let mut latest_by_recurring: HashMap<Uuid, (i32, Uuid)> = HashMap::new();

            for row in &rows {
                let rails_id: i64 = row.get("id");
                let rails_rule_id: i64 = row.get("rule_id");
                let version_number: i32 = row.get("version_number");
                let raw_sha: String = row.get("definition_sha256");
                let raw_snapshot: Value = row.get("snapshot");
                let evidence: Value = row.get("evidence");
                let source: String = row.get("source");
                let rails_created_by: Option<i64> = row.get("created_by_user_id");
                let created_at: DateTime<Utc> = row.get("created_at");

                let Some(recurring_entry_id) = recurring_map.get(&rails_rule_id).copied() else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "missing_recurring_entry",
                        format!(
                            "Rails rule_version {rails_id} references unmapped recurring entry rule_id={rails_rule_id}; skipped"
                        ),
                    );
                    continue;
                };

                if version_number < 1 {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "invalid_version_number",
                        format!("Rails rule_version {rails_id} has invalid version_number {version_number}; skipped"),
                    );
                    continue;
                }

                let Some(definition_sha256) = normalize_sha256(&raw_sha) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "invalid_definition_sha256",
                        format!("Rails rule_version {rails_id} has invalid definition_sha256 {raw_sha:?}; skipped"),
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
                                    "Rails rule_version {rails_id} references created_by_user_id={uid} \
                                     which was not found in imported users; created_by set to null"
                                ),
                            );
                            None
                        }
                    },
                    None => None,
                };

                let snapshot = remap_rule_snapshot_ids(raw_snapshot, &account_map, &contact_map);
                let version_uuid = version_map.get(&rails_id).copied().unwrap_or_else(new_id);

                let mut sp = cx.target_tx.begin().await?;
                let existing = sqlx::query(
                    "SELECT recurring_entry_id, version_number, definition_sha256, snapshot, evidence, source, created_by
                     FROM recurring_rule_versions
                     WHERE id = $1",
                )
                .bind(version_uuid)
                .fetch_optional(&mut *sp)
                .await?;

                if let Some(ex) = existing {
                    let cur_rec: Uuid = ex.get("recurring_entry_id");
                    let cur_num: i32 = ex.get("version_number");
                    let cur_sha: String = ex.get("definition_sha256");
                    let cur_snap: Value = ex.get("snapshot");
                    let cur_ev: Value = ex.get("evidence");
                    let cur_src: String = ex.get("source");
                    let cur_by: Option<Uuid> = ex.get("created_by");

                    if cur_rec != recurring_entry_id
                        || cur_num != version_number
                        || cur_sha != definition_sha256
                        || cur_snap != snapshot
                        || cur_ev != evidence
                        || cur_src != source
                        || cur_by != created_by
                    {
                        outcome.flag(
                            rails_id,
                            "version_diverged",
                            format!(
                                "Rails rule_version {rails_id} differs from already-imported version {version_uuid}; \
                                 immutability preserved"
                            ),
                        );
                    }
                    sp.commit().await?;
                    version_map.insert(rails_id, version_uuid);
                    latest_by_recurring
                        .entry(recurring_entry_id)
                        .and_modify(|e| {
                            if cur_num >= e.0 {
                                *e = (cur_num, version_uuid);
                            }
                        })
                        .or_insert((cur_num, version_uuid));
                    outcome.record_upsert(UpsertOutcome::Unchanged);
                    continue;
                }

                let inserted: anyhow::Result<()> = async {
                    sqlx::query(
                        "INSERT INTO recurring_rule_versions (
                             id, company_id, recurring_entry_id, version_number,
                             definition_sha256, snapshot, evidence, source, created_by, created_at
                         ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)",
                    )
                    .bind(version_uuid)
                    .bind(cx.company_id)
                    .bind(recurring_entry_id)
                    .bind(version_number)
                    .bind(&definition_sha256)
                    .bind(&snapshot)
                    .bind(&evidence)
                    .bind(&source)
                    .bind(created_by)
                    .bind(created_at)
                    .execute(&mut *sp)
                    .await?;

                    record_id_on_conn(
                        &mut sp,
                        cx.company_id,
                        RAILS_TABLE_RULE_VERSIONS,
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
                        latest_by_recurring
                            .entry(recurring_entry_id)
                            .and_modify(|e| {
                                if version_number >= e.0 {
                                    *e = (version_number, version_uuid);
                                }
                            })
                            .or_insert((version_number, version_uuid));
                        outcome.record_upsert(UpsertOutcome::Inserted);
                    }
                    Err(e) => {
                        sp.rollback().await?;
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "insert_failed",
                            format!("failed to insert Rails rule_version {rails_id}: {e}"),
                        );
                    }
                }
            }

            // Ensure each recurring entry's current_rule_version_id points to the latest imported version.
            for (recurring_entry_id, (_, latest_vid)) in latest_by_recurring {
                sqlx::query(
                    "UPDATE recurring_journal_entries
                     SET current_rule_version_id = $2
                     WHERE id = $1
                       AND current_rule_version_id IS DISTINCT FROM $2",
                )
                .bind(recurring_entry_id)
                .bind(latest_vid)
                .execute(&mut *cx.target_tx)
                .await?;
            }

            Ok(outcome)
        })
    }
}

pub struct ScheduledEntriesImporter;

impl TableImporter for ScheduledEntriesImporter {
    fn table_name(&self) -> &'static str {
        RAILS_TABLE_SCHEDULED_ENTRIES
    }

    fn import<'a>(&'a self, cx: &'a mut ImportContext) -> BoxFuture<'a, anyhow::Result<TableOutcome>> {
        Box::pin(async move {
            let mut outcome = TableOutcome::new(RAILS_TABLE_SCHEDULED_ENTRIES);

            if !cx.rails_table_exists(RAILS_TABLE_SCHEDULED_ENTRIES).await?
                || !cx.rails_table_exists(RAILS_TABLE_RECURRING_ENTRIES).await?
            {
                return Ok(outcome);
            }

            let rows = sqlx::query(
                "SELECT s.id, s.recurring_journal_entry_id, s.scheduled_date, s.status,
                        s.journal_entry_id, s.rule_version_id,
                        s.created_at::timestamptz AS created_at,
                        s.updated_at::timestamptz AS updated_at
                 FROM books_scheduled_entries s
                 JOIN books_recurring_journal_entries r ON r.id = s.recurring_journal_entry_id
                 WHERE r.owner_type = $1 AND r.owner_id = $2
                 ORDER BY s.recurring_journal_entry_id ASC, s.scheduled_date ASC, s.id ASC",
            )
            .bind(cx.rails_owner_type)
            .bind(cx.rails_company_id)
            .fetch_all(&mut *cx.rails_tx)
            .await?;

            if rows.is_empty() {
                return Ok(outcome);
            }

            let recurring_map = cx.load_id_map(RAILS_TABLE_RECURRING_ENTRIES).await?;
            let journal_map = cx.load_id_map(RAILS_TABLE_JOURNAL_ENTRIES).await?;
            let version_map = cx.load_id_map(RAILS_TABLE_RULE_VERSIONS).await?;
            let mut scheduled_map = cx.load_id_map(RAILS_TABLE_SCHEDULED_ENTRIES).await?;

            for row in &rows {
                let rails_id: i64 = row.get("id");
                let rails_rec_id: i64 = row.get("recurring_journal_entry_id");
                let scheduled_date: NaiveDate = row.get("scheduled_date");
                let raw_status: i32 = row.get("status");
                let rails_je_id: Option<i64> = row.get("journal_entry_id");
                let rails_rv_id: Option<i64> = row.get("rule_version_id");
                let created_at: DateTime<Utc> = row.get("created_at");
                let updated_at: DateTime<Utc> = row.get("updated_at");

                let Some(recurring_entry_id) = recurring_map.get(&rails_rec_id).copied() else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "missing_recurring_entry",
                        format!(
                            "Rails scheduled_entry {rails_id} references unmapped recurring_journal_entry_id={rails_rec_id}; skipped"
                        ),
                    );
                    continue;
                };

                let Some(status) = translate_scheduled_status(raw_status) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "unknown_status",
                        format!("Rails scheduled_entry {rails_id} has unknown status {raw_status}; skipped"),
                    );
                    continue;
                };

                let journal_entry_id = match status {
                    ScheduledStatus::Posted => match rails_je_id {
                        Some(je_rid) => match journal_map.get(&je_rid).copied() {
                            Some(mapped) => Some(mapped),
                            None => {
                                outcome.record_skipped();
                                outcome.flag(
                                    rails_id,
                                    "missing_journal_entry",
                                    format!(
                                        "Rails posted scheduled_entry {rails_id} references unmapped \
                                         journal_entry_id={je_rid}; skipped"
                                    ),
                                );
                                continue;
                            }
                        },
                        None => {
                            outcome.record_skipped();
                            outcome.flag(
                                rails_id,
                                "missing_journal_entry",
                                format!("Rails posted scheduled_entry {rails_id} has null journal_entry_id; skipped"),
                            );
                            continue;
                        }
                    },
                    ScheduledStatus::Pending | ScheduledStatus::Skipped => {
                        if let Some(je_rid) = rails_je_id {
                            outcome.flag(
                                rails_id,
                                "non_posted_has_journal_entry",
                                format!(
                                    "Rails {} scheduled_entry {rails_id} had journal_entry_id={je_rid}; cleared",
                                    status.as_str()
                                ),
                            );
                        }
                        None
                    }
                };

                let rule_version_id = match rails_rv_id {
                    Some(rv_rid) => match version_map.get(&rv_rid).copied() {
                        Some(mapped) => Some(mapped),
                        None => {
                            outcome.flag(
                                rails_id,
                                "missing_rule_version",
                                format!(
                                    "Rails scheduled_entry {rails_id} references unmapped rule_version_id={rv_rid}; \
                                     rule_version_id set to null"
                                ),
                            );
                            None
                        }
                    },
                    None => None,
                };

                let se_uuid = scheduled_map.get(&rails_id).copied().unwrap_or_else(new_id);
                let mut sp = cx.target_tx.begin().await?;

                let existing = sqlx::query(
                    "SELECT status, scheduled_date, journal_entry_id, rule_version_id
                     FROM scheduled_entries
                     WHERE id = $1",
                )
                .bind(se_uuid)
                .fetch_optional(&mut *sp)
                .await?;

                let upsert_res: anyhow::Result<UpsertOutcome> = async {
                    if let Some(ex) = existing {
                        let cur_status: String = ex.get("status");
                        let cur_date: NaiveDate = ex.get("scheduled_date");
                        let cur_je: Option<Uuid> = ex.get("journal_entry_id");
                        let cur_rv: Option<Uuid> = ex.get("rule_version_id");

                        if cur_status == status.as_str()
                            && cur_date == scheduled_date
                            && cur_je == journal_entry_id
                            && cur_rv == rule_version_id
                        {
                            return Ok(UpsertOutcome::Unchanged);
                        }

                        sqlx::query(
                            "UPDATE scheduled_entries
                             SET status = $2,
                                 scheduled_date = $3,
                                 journal_entry_id = $4,
                                 rule_version_id = $5,
                                 updated_at = $6
                             WHERE id = $1",
                        )
                        .bind(se_uuid)
                        .bind(status.as_str())
                        .bind(scheduled_date)
                        .bind(journal_entry_id)
                        .bind(rule_version_id)
                        .bind(updated_at)
                        .execute(&mut *sp)
                        .await?;
                        Ok(UpsertOutcome::Updated)
                    } else {
                        sqlx::query(
                            "INSERT INTO scheduled_entries (
                                 id, company_id, recurring_entry_id, scheduled_date,
                                 status, journal_entry_id, rule_version_id, created_at, updated_at
                             ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
                        )
                        .bind(se_uuid)
                        .bind(cx.company_id)
                        .bind(recurring_entry_id)
                        .bind(scheduled_date)
                        .bind(status.as_str())
                        .bind(journal_entry_id)
                        .bind(rule_version_id)
                        .bind(created_at)
                        .bind(updated_at)
                        .execute(&mut *sp)
                        .await?;

                        record_id_on_conn(
                            &mut sp,
                            cx.company_id,
                            RAILS_TABLE_SCHEDULED_ENTRIES,
                            rails_id,
                            se_uuid,
                            cx.now,
                        )
                        .await?;
                        Ok(UpsertOutcome::Inserted)
                    }
                }
                .await;

                match upsert_res {
                    Ok(u) => {
                        sp.commit().await?;
                        scheduled_map.insert(rails_id, se_uuid);
                        outcome.record_upsert(u);
                    }
                    Err(e) => {
                        sp.rollback().await?;
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "upsert_failed",
                            format!("failed to import Rails scheduled_entry {rails_id}: {e}"),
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
    fn remaps_rule_snapshot_account_and_contact_ids() {
        let acct_uuid = Uuid::from_u128(0x1111);
        let contact_uuid = Uuid::from_u128(0x2222);
        let mut account_map = HashMap::new();
        account_map.insert(10, acct_uuid);
        let mut contact_map = HashMap::new();
        contact_map.insert(20, contact_uuid);

        let raw = json!({
            "name": "Monthly Rent",
            "lines": [
                { "account_id": 10, "contact_id": 20, "debit_minor": 50_000, "credit_minor": 0, "position": 1 },
                { "account_id": 999, "contact_id": null, "debit_minor": 0, "credit_minor": 50_000, "position": 2 }
            ]
        });
        let mapped = remap_rule_snapshot_ids(raw, &account_map, &contact_map);
        assert_eq!(mapped["lines"][0]["account_id"], acct_uuid.to_string());
        assert_eq!(mapped["lines"][0]["contact_id"], contact_uuid.to_string());
        assert_eq!(mapped["lines"][1]["account_id"], 999);
        assert!(mapped["lines"][1]["contact_id"].is_null());
    }
}
