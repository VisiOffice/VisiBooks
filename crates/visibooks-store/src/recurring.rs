//! Recurring journal entries, immutable content-addressed rule versions, and
//! scheduled entries storage. Every query runs inside a company-scoped
//! transaction from [`crate::Store::begin`], where forced RLS isolates by
//! `company_id`.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, NaiveDate, Utc};
use serde::Serialize;
use serde_json::Value;
use sqlx::Row;
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::ledger::{EntryType, ManualEntryType, Side};
use visibooks_domain::recurring::{Frequency, RecurringSource, RecurringStatus, ScheduledStatus};

use crate::{Tx, new_id};

const RECURRING_COLS: &str = "id, name, memo, status, frequency, posting_day, start_date, end_date, \
    entry_type, schedule_horizon_months, source, auto_post, current_rule_version_id, created_by, created_at, updated_at";

const VERSION_COLS: &str = "id, recurring_entry_id, version_number, definition_sha256, snapshot, \
    evidence, source, created_by, created_at";

const SCHEDULED_COLS: &str = "id, recurring_entry_id, scheduled_date, status, journal_entry_id, \
    rule_version_id, created_at, updated_at";

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RecurringEntryRow {
    pub id: Uuid,
    pub name: String,
    pub memo: Option<String>,
    pub status: RecurringStatus,
    pub frequency: Frequency,
    pub posting_day: u8,
    pub start_date: NaiveDate,
    pub end_date: Option<NaiveDate>,
    pub entry_type: ManualEntryType,
    pub schedule_horizon_months: u16,
    pub source: RecurringSource,
    pub auto_post: bool,
    pub current_rule_version_id: Option<Uuid>,
    pub created_by: Option<Uuid>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RecurringLineRow {
    pub id: Uuid,
    pub recurring_entry_id: Uuid,
    pub account_id: Uuid,
    pub account_number: String,
    pub account_name: String,
    pub side: Side,
    pub amount: Cents,
    pub memo: Option<String>,
    pub contact_id: Option<Uuid>,
    pub position: i32,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RuleVersionRow {
    pub id: Uuid,
    pub recurring_entry_id: Uuid,
    pub version_number: i32,
    pub definition_sha256: String,
    pub snapshot: Value,
    pub evidence: Value,
    pub source: String,
    pub created_by: Option<Uuid>,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RuleVersionSummary {
    pub id: Uuid,
    pub version_number: i32,
    pub definition_sha256: String,
    pub source: String,
    pub created_by: Option<Uuid>,
    pub created_at: DateTime<Utc>,
}

impl From<&RuleVersionRow> for RuleVersionSummary {
    fn from(v: &RuleVersionRow) -> Self {
        Self {
            id: v.id,
            version_number: v.version_number,
            definition_sha256: v.definition_sha256.clone(),
            source: v.source.clone(),
            created_by: v.created_by,
            created_at: v.created_at,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ScheduledEntryRow {
    pub id: Uuid,
    pub recurring_entry_id: Uuid,
    pub scheduled_date: NaiveDate,
    pub status: ScheduledStatus,
    pub journal_entry_id: Option<Uuid>,
    pub rule_version_id: Option<Uuid>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecurringListItem {
    pub entry: RecurringEntryRow,
    pub total_debits: Cents,
    pub total_credits: Cents,
    pub line_count: usize,
    pub next_due_date: Option<NaiveDate>,
    pub current_version: Option<RuleVersionSummary>,
}

pub struct NewRecurringEntry<'a> {
    pub name: &'a str,
    pub memo: Option<&'a str>,
    pub frequency: Frequency,
    pub posting_day: u8,
    pub start_date: NaiveDate,
    pub end_date: Option<NaiveDate>,
    pub entry_type: ManualEntryType,
    pub schedule_horizon_months: u16,
    pub source: RecurringSource,
    pub auto_post: bool,
    pub created_by: Option<Uuid>,
}

pub struct UpdateRecurringEntry<'a> {
    pub name: &'a str,
    pub memo: Option<&'a str>,
    pub frequency: Frequency,
    pub posting_day: u8,
    pub start_date: NaiveDate,
    pub end_date: Option<NaiveDate>,
    pub entry_type: ManualEntryType,
    pub schedule_horizon_months: u16,
    pub source: RecurringSource,
    pub auto_post: bool,
}

pub struct NewRecurringLine<'a> {
    pub account_id: Uuid,
    pub side: Side,
    pub amount: Cents,
    pub memo: Option<&'a str>,
    pub contact_id: Option<Uuid>,
    pub position: i32,
}

pub struct NewRuleVersion<'a> {
    pub recurring_entry_id: Uuid,
    pub definition_sha256: &'a str,
    pub snapshot: &'a Value,
    pub evidence: &'a Value,
    pub source: &'a str,
    pub created_by: Option<Uuid>,
}

#[derive(Debug, Default, Clone, Copy)]
pub struct ScheduledFilter {
    pub recurring_entry_id: Option<Uuid>,
    pub status: Option<ScheduledStatus>,
    pub due_as_of: Option<NaiveDate>,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct SyncScheduleResult {
    pub generated_count: usize,
    pub repointed_count: usize,
    pub removed_count: usize,
}

fn parse_manual_entry_type(raw: &str) -> anyhow::Result<ManualEntryType> {
    match EntryType::parse(raw) {
        Some(EntryType::Standard) => Ok(ManualEntryType::Standard),
        Some(EntryType::Adjusting) => Ok(ManualEntryType::Adjusting),
        _ => anyhow::bail!("invalid recurring entry_type in db: {raw}"),
    }
}

fn entry_from_row(r: &sqlx::postgres::PgRow) -> anyhow::Result<RecurringEntryRow> {
    let raw_status: &str = r.get("status");
    let status = RecurringStatus::parse(raw_status)
        .ok_or_else(|| anyhow::anyhow!("invalid recurring status in db: {raw_status}"))?;
    let raw_freq: &str = r.get("frequency");
    let frequency =
        Frequency::parse(raw_freq).ok_or_else(|| anyhow::anyhow!("invalid recurring frequency in db: {raw_freq}"))?;
    let raw_type: &str = r.get("entry_type");
    let entry_type = parse_manual_entry_type(raw_type)?;
    let raw_source: &str = r.get("source");
    let source = RecurringSource::parse(raw_source)
        .ok_or_else(|| anyhow::anyhow!("invalid recurring source in db: {raw_source}"))?;
    let posting_day_i16: i16 = r.get("posting_day");
    let posting_day =
        u8::try_from(posting_day_i16).map_err(|_| anyhow::anyhow!("invalid posting_day in db: {posting_day_i16}"))?;
    let horizon_i16: i16 = r.get("schedule_horizon_months");
    let schedule_horizon_months = u16::try_from(horizon_i16)
        .map_err(|_| anyhow::anyhow!("invalid schedule_horizon_months in db: {horizon_i16}"))?;

    Ok(RecurringEntryRow {
        id: r.get("id"),
        name: r.get("name"),
        memo: r.get("memo"),
        status,
        frequency,
        posting_day,
        start_date: r.get("start_date"),
        end_date: r.get("end_date"),
        entry_type,
        schedule_horizon_months,
        source,
        auto_post: r.get("auto_post"),
        current_rule_version_id: r.get("current_rule_version_id"),
        created_by: r.get("created_by"),
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
    })
}

fn line_from_row(r: &sqlx::postgres::PgRow) -> anyhow::Result<RecurringLineRow> {
    let raw_side: &str = r.get("side");
    let side = Side::parse(raw_side).ok_or_else(|| anyhow::anyhow!("invalid recurring line side in db: {raw_side}"))?;
    Ok(RecurringLineRow {
        id: r.get("id"),
        recurring_entry_id: r.get("recurring_entry_id"),
        account_id: r.get("account_id"),
        account_number: r.get("account_number"),
        account_name: r.get("account_name"),
        side,
        amount: Cents(r.get("amount_cents")),
        memo: r.get("memo"),
        contact_id: r.get("contact_id"),
        position: r.get("position"),
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
    })
}

fn version_from_row(r: &sqlx::postgres::PgRow) -> RuleVersionRow {
    RuleVersionRow {
        id: r.get("id"),
        recurring_entry_id: r.get("recurring_entry_id"),
        version_number: r.get("version_number"),
        definition_sha256: r.get("definition_sha256"),
        snapshot: r.get("snapshot"),
        evidence: r.get("evidence"),
        source: r.get("source"),
        created_by: r.get("created_by"),
        created_at: r.get("created_at"),
    }
}

fn scheduled_from_row(r: &sqlx::postgres::PgRow) -> anyhow::Result<ScheduledEntryRow> {
    let raw_status: &str = r.get("status");
    let status = ScheduledStatus::parse(raw_status)
        .ok_or_else(|| anyhow::anyhow!("invalid scheduled entry status in db: {raw_status}"))?;
    Ok(ScheduledEntryRow {
        id: r.get("id"),
        recurring_entry_id: r.get("recurring_entry_id"),
        scheduled_date: r.get("scheduled_date"),
        status,
        journal_entry_id: r.get("journal_entry_id"),
        rule_version_id: r.get("rule_version_id"),
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
    })
}

/// Lists recurring journal entries newest first, hydrated with totals, line
/// counts, next due pending date, and current rule version summary.
pub async fn list(tx: &mut Tx, status: Option<RecurringStatus>) -> anyhow::Result<Vec<RecurringListItem>> {
    let sql = format!(
        "SELECT {RECURRING_COLS}
         FROM recurring_journal_entries
         WHERE ($1::text IS NULL OR status = $1)
         ORDER BY created_at DESC, id DESC"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(status.map(RecurringStatus::as_str))
        .fetch_all(&mut **tx)
        .await?;

    let entries: Vec<RecurringEntryRow> = rows.iter().map(entry_from_row).collect::<anyhow::Result<_>>()?;
    if entries.is_empty() {
        return Ok(Vec::new());
    }

    let ids: Vec<Uuid> = entries.iter().map(|e| e.id).collect();

    let line_rows = sqlx::query(
        "SELECT recurring_entry_id, side, amount_cents
         FROM recurring_entry_lines
         WHERE recurring_entry_id = ANY($1)",
    )
    .bind(&ids)
    .fetch_all(&mut **tx)
    .await?;

    let mut totals_by_entry: HashMap<Uuid, (Cents, Cents, usize)> = HashMap::new();
    for r in line_rows {
        let entry_id: Uuid = r.get("recurring_entry_id");
        let raw_side: &str = r.get("side");
        let side = Side::parse(raw_side).ok_or_else(|| anyhow::anyhow!("invalid side in db: {raw_side}"))?;
        let amount = Cents(r.get("amount_cents"));
        let agg = totals_by_entry.entry(entry_id).or_insert((Cents::ZERO, Cents::ZERO, 0));
        match side {
            Side::Debit => agg.0 += amount,
            Side::Credit => agg.1 += amount,
        }
        agg.2 += 1;
    }

    let due_rows = sqlx::query(
        "SELECT recurring_entry_id, MIN(scheduled_date) AS next_due_date
         FROM scheduled_entries
         WHERE recurring_entry_id = ANY($1) AND status = 'pending'
         GROUP BY recurring_entry_id",
    )
    .bind(&ids)
    .fetch_all(&mut **tx)
    .await?;
    let mut next_due_by_entry: HashMap<Uuid, NaiveDate> = HashMap::new();
    for r in due_rows {
        let entry_id: Uuid = r.get("recurring_entry_id");
        let dt: Option<NaiveDate> = r.get("next_due_date");
        if let Some(d) = dt {
            next_due_by_entry.insert(entry_id, d);
        }
    }

    let version_ids: Vec<Uuid> = entries.iter().filter_map(|e| e.current_rule_version_id).collect();
    let mut versions_by_id: HashMap<Uuid, RuleVersionSummary> = HashMap::new();
    if !version_ids.is_empty() {
        let v_rows = sqlx::query(
            "SELECT id, version_number, definition_sha256, source, created_by, created_at
             FROM recurring_rule_versions
             WHERE id = ANY($1)",
        )
        .bind(&version_ids)
        .fetch_all(&mut **tx)
        .await?;
        for r in v_rows {
            let id: Uuid = r.get("id");
            versions_by_id.insert(
                id,
                RuleVersionSummary {
                    id,
                    version_number: r.get("version_number"),
                    definition_sha256: r.get("definition_sha256"),
                    source: r.get("source"),
                    created_by: r.get("created_by"),
                    created_at: r.get("created_at"),
                },
            );
        }
    }

    Ok(entries
        .into_iter()
        .map(|entry| {
            let (total_debits, total_credits, line_count) =
                totals_by_entry
                    .get(&entry.id)
                    .copied()
                    .unwrap_or((Cents::ZERO, Cents::ZERO, 0));
            let next_due_date = next_due_by_entry.get(&entry.id).copied();
            let current_version = entry
                .current_rule_version_id
                .and_then(|vid| versions_by_id.get(&vid).cloned());
            RecurringListItem {
                entry,
                total_debits,
                total_credits,
                line_count,
                next_due_date,
                current_version,
            }
        })
        .collect())
}

pub async fn get(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<RecurringEntryRow>> {
    let sql = format!("SELECT {RECURRING_COLS} FROM recurring_journal_entries WHERE id = $1");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(entry_from_row).transpose()
}

pub async fn get_for_update(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<RecurringEntryRow>> {
    let sql = format!("SELECT {RECURRING_COLS} FROM recurring_journal_entries WHERE id = $1 FOR UPDATE");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(entry_from_row).transpose()
}

pub async fn list_lines(tx: &mut Tx, recurring_entry_id: Uuid) -> anyhow::Result<Vec<RecurringLineRow>> {
    let rows = sqlx::query(
        "SELECT rl.id, rl.recurring_entry_id, rl.account_id,
                a.number AS account_number, a.name AS account_name,
                rl.side, rl.amount_cents, rl.memo, rl.contact_id, rl.position,
                rl.created_at, rl.updated_at
         FROM recurring_entry_lines rl
         JOIN accounts a ON a.id = rl.account_id
         WHERE rl.recurring_entry_id = $1
         ORDER BY rl.position ASC, rl.id ASC",
    )
    .bind(recurring_entry_id)
    .fetch_all(&mut **tx)
    .await?;
    rows.iter().map(line_from_row).collect()
}

pub async fn create(
    tx: &mut Tx,
    company_id: Uuid,
    new: NewRecurringEntry<'_>,
    lines: &[NewRecurringLine<'_>],
    now: DateTime<Utc>,
) -> anyhow::Result<RecurringEntryRow> {
    let id = new_id();
    let entry_type = EntryType::from(new.entry_type);
    sqlx::query(
        "INSERT INTO recurring_journal_entries (
             id, company_id, name, memo, status, frequency, posting_day,
             start_date, end_date, entry_type, schedule_horizon_months, source,
             auto_post, created_by, created_at, updated_at
         ) VALUES ($1, $2, $3, $4, 'active', $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $14)",
    )
    .bind(id)
    .bind(company_id)
    .bind(new.name)
    .bind(new.memo)
    .bind(new.frequency.as_str())
    .bind(i16::from(new.posting_day))
    .bind(new.start_date)
    .bind(new.end_date)
    .bind(entry_type.as_str())
    .bind(i16::try_from(new.schedule_horizon_months)?)
    .bind(new.source.as_str())
    .bind(new.auto_post)
    .bind(new.created_by)
    .bind(now)
    .execute(&mut **tx)
    .await?;

    insert_lines(tx, company_id, id, lines, now).await?;

    get(tx, id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("newly created recurring entry {id} vanished"))
}

pub async fn update(
    tx: &mut Tx,
    company_id: Uuid,
    id: Uuid,
    patch: UpdateRecurringEntry<'_>,
    replace_lines: Option<&[NewRecurringLine<'_>]>,
    now: DateTime<Utc>,
) -> anyhow::Result<Option<RecurringEntryRow>> {
    let entry_type = EntryType::from(patch.entry_type);
    let updated = sqlx::query(
        "UPDATE recurring_journal_entries
         SET name = $2,
             memo = $3,
             frequency = $4,
             posting_day = $5,
             start_date = $6,
             end_date = $7,
             entry_type = $8,
             schedule_horizon_months = $9,
             source = $10,
             auto_post = $11,
             updated_at = $12
         WHERE id = $1",
    )
    .bind(id)
    .bind(patch.name)
    .bind(patch.memo)
    .bind(patch.frequency.as_str())
    .bind(i16::from(patch.posting_day))
    .bind(patch.start_date)
    .bind(patch.end_date)
    .bind(entry_type.as_str())
    .bind(i16::try_from(patch.schedule_horizon_months)?)
    .bind(patch.source.as_str())
    .bind(patch.auto_post)
    .bind(now)
    .execute(&mut **tx)
    .await?;

    if updated.rows_affected() == 0 {
        return Ok(None);
    }

    if let Some(lines) = replace_lines {
        sqlx::query("DELETE FROM recurring_entry_lines WHERE recurring_entry_id = $1")
            .bind(id)
            .execute(&mut **tx)
            .await?;
        insert_lines(tx, company_id, id, lines, now).await?;
    }

    get(tx, id).await
}

pub async fn set_status(
    tx: &mut Tx,
    id: Uuid,
    status: RecurringStatus,
    now: DateTime<Utc>,
) -> anyhow::Result<Option<RecurringEntryRow>> {
    let sql = format!(
        "UPDATE recurring_journal_entries
         SET status = $2, updated_at = $3
         WHERE id = $1
         RETURNING {RECURRING_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(status.as_str())
        .bind(now)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(entry_from_row).transpose()
}

async fn insert_lines(
    tx: &mut Tx,
    company_id: Uuid,
    recurring_entry_id: Uuid,
    lines: &[NewRecurringLine<'_>],
    now: DateTime<Utc>,
) -> anyhow::Result<()> {
    for line in lines {
        let line_id = new_id();
        sqlx::query(
            "INSERT INTO recurring_entry_lines (
                 id, company_id, recurring_entry_id, account_id,
                 side, amount_cents, memo, contact_id, position, created_at, updated_at
             ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $10)",
        )
        .bind(line_id)
        .bind(company_id)
        .bind(recurring_entry_id)
        .bind(line.account_id)
        .bind(line.side.as_str())
        .bind(line.amount.0)
        .bind(line.memo)
        .bind(line.contact_id)
        .bind(line.position)
        .bind(now)
        .execute(&mut **tx)
        .await?;
    }
    Ok(())
}

/// Content-addressed capture of an immutable rule version.
///
/// Locks the parent `recurring_journal_entries` row; if a version with the same
/// `definition_sha256` already exists for this recurring entry, reuses it
/// (avoiding duplicate content rows on pause -> resume or reverted edits).
/// Otherwise inserts the next monotonic `version_number`. Always updates
/// `recurring_journal_entries.current_rule_version_id`.
pub async fn capture_rule_version(
    tx: &mut Tx,
    company_id: Uuid,
    new: NewRuleVersion<'_>,
    now: DateTime<Utc>,
) -> anyhow::Result<RuleVersionRow> {
    sqlx::query("SELECT id FROM recurring_journal_entries WHERE id = $1 FOR UPDATE")
        .bind(new.recurring_entry_id)
        .fetch_one(&mut **tx)
        .await?;

    let existing_sql = format!(
        "SELECT {VERSION_COLS}
         FROM recurring_rule_versions
         WHERE recurring_entry_id = $1 AND definition_sha256 = $2"
    );
    if let Some(row) = sqlx::query(sqlx::AssertSqlSafe(existing_sql))
        .bind(new.recurring_entry_id)
        .bind(new.definition_sha256)
        .fetch_optional(&mut **tx)
        .await?
    {
        let existing = version_from_row(&row);
        sqlx::query(
            "UPDATE recurring_journal_entries
             SET current_rule_version_id = $2
             WHERE id = $1",
        )
        .bind(new.recurring_entry_id)
        .bind(existing.id)
        .execute(&mut **tx)
        .await?;
        return Ok(existing);
    }

    let next_version: i32 = sqlx::query_scalar(
        "SELECT COALESCE(MAX(version_number), 0) + 1
         FROM recurring_rule_versions
         WHERE recurring_entry_id = $1",
    )
    .bind(new.recurring_entry_id)
    .fetch_one(&mut **tx)
    .await?;

    let id = new_id();
    let insert_sql = format!(
        "INSERT INTO recurring_rule_versions (
             id, company_id, recurring_entry_id, version_number,
             definition_sha256, snapshot, evidence, source, created_by, created_at
         ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)
         RETURNING {VERSION_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(insert_sql))
        .bind(id)
        .bind(company_id)
        .bind(new.recurring_entry_id)
        .bind(next_version)
        .bind(new.definition_sha256)
        .bind(new.snapshot)
        .bind(new.evidence)
        .bind(new.source)
        .bind(new.created_by)
        .bind(now)
        .fetch_one(&mut **tx)
        .await?;
    let version = version_from_row(&row);

    sqlx::query(
        "UPDATE recurring_journal_entries
         SET current_rule_version_id = $2
         WHERE id = $1",
    )
    .bind(new.recurring_entry_id)
    .bind(version.id)
    .execute(&mut **tx)
    .await?;

    Ok(version)
}

pub async fn list_rule_versions(tx: &mut Tx, recurring_entry_id: Uuid) -> anyhow::Result<Vec<RuleVersionRow>> {
    let sql = format!(
        "SELECT {VERSION_COLS}
         FROM recurring_rule_versions
         WHERE recurring_entry_id = $1
         ORDER BY version_number DESC, id DESC"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(recurring_entry_id)
        .fetch_all(&mut **tx)
        .await?;
    Ok(rows.iter().map(version_from_row).collect())
}

pub async fn get_rule_version(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<RuleVersionRow>> {
    let sql = format!("SELECT {VERSION_COLS} FROM recurring_rule_versions WHERE id = $1");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    Ok(row.as_ref().map(version_from_row))
}

pub async fn list_scheduled(tx: &mut Tx, filter: ScheduledFilter) -> anyhow::Result<Vec<ScheduledEntryRow>> {
    let sql = format!(
        "SELECT {SCHEDULED_COLS}
         FROM scheduled_entries
         WHERE ($1::uuid IS NULL OR recurring_entry_id = $1)
           AND ($2::text IS NULL OR status = $2)
           AND ($3::date IS NULL OR scheduled_date <= $3)
         ORDER BY scheduled_date ASC, id ASC"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(filter.recurring_entry_id)
        .bind(filter.status.map(ScheduledStatus::as_str))
        .bind(filter.due_as_of)
        .fetch_all(&mut **tx)
        .await?;
    rows.iter().map(scheduled_from_row).collect()
}

pub async fn list_due_pending_ids(tx: &mut Tx, as_of: NaiveDate) -> anyhow::Result<Vec<Uuid>> {
    let ids: Vec<Uuid> = sqlx::query_scalar(
        "SELECT s.id
         FROM scheduled_entries s
         JOIN recurring_journal_entries r ON r.id = s.recurring_entry_id
         WHERE r.status = 'active'
           AND s.status = 'pending'
           AND s.scheduled_date <= $1
         ORDER BY s.scheduled_date ASC, s.id ASC",
    )
    .bind(as_of)
    .fetch_all(&mut **tx)
    .await?;
    Ok(ids)
}

/// Summary of an overdue pending scheduled entry for close-readiness evidence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OverdueScheduledSummary {
    pub id: Uuid,
    pub recurring_entry_id: Uuid,
    pub recurring_entry_name: String,
    pub scheduled_date: NaiveDate,
}

/// Counts and samples (up to `limit`) pending scheduled entries belonging to
/// active recurring templates whose `scheduled_date <= as_of`.
pub async fn overdue_scheduled_as_of(
    tx: &mut Tx,
    as_of: NaiveDate,
    limit: i64,
) -> anyhow::Result<(i64, Vec<OverdueScheduledSummary>)> {
    let count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*)
         FROM scheduled_entries s
         JOIN recurring_journal_entries r ON r.id = s.recurring_entry_id
         WHERE r.status = 'active'
           AND s.status = 'pending'
           AND s.scheduled_date <= $1",
    )
    .bind(as_of)
    .fetch_one(&mut **tx)
    .await?;

    if count == 0 {
        return Ok((0, Vec::new()));
    }

    let rows = sqlx::query(
        "SELECT s.id, s.recurring_entry_id, r.name AS recurring_entry_name, s.scheduled_date
         FROM scheduled_entries s
         JOIN recurring_journal_entries r ON r.id = s.recurring_entry_id
         WHERE r.status = 'active'
           AND s.status = 'pending'
           AND s.scheduled_date <= $1
         ORDER BY s.scheduled_date ASC, s.id ASC
         LIMIT $2",
    )
    .bind(as_of)
    .bind(limit)
    .fetch_all(&mut **tx)
    .await?;

    let sample = rows
        .into_iter()
        .map(|r| OverdueScheduledSummary {
            id: r.get("id"),
            recurring_entry_id: r.get("recurring_entry_id"),
            recurring_entry_name: r.get("recurring_entry_name"),
            scheduled_date: r.get("scheduled_date"),
        })
        .collect();

    Ok((count, sample))
}

pub async fn get_scheduled(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<ScheduledEntryRow>> {
    let sql = format!("SELECT {SCHEDULED_COLS} FROM scheduled_entries WHERE id = $1");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(scheduled_from_row).transpose()
}

pub async fn get_scheduled_for_update(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<ScheduledEntryRow>> {
    let sql = format!("SELECT {SCHEDULED_COLS} FROM scheduled_entries WHERE id = $1 FOR UPDATE");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(scheduled_from_row).transpose()
}

/// Synchronizes scheduled entries for `recurring_entry_id` against `dates`:
///
/// - When `remove_stale_pending` is `true`, removes `pending` scheduled entries
///   whose `scheduled_date` is not in `dates` (never touches `posted` or
///   `skipped` entries).
/// - Inserts missing `dates` as `pending` pointing at `rule_version_id`.
/// - Repoints existing `pending` entries in `dates` whose `rule_version_id`
///   differs from `rule_version_id`.
pub async fn sync_schedule(
    tx: &mut Tx,
    company_id: Uuid,
    recurring_entry_id: Uuid,
    rule_version_id: Uuid,
    dates: &[NaiveDate],
    remove_stale_pending: bool,
    now: DateTime<Utc>,
) -> anyhow::Result<SyncScheduleResult> {
    let existing = list_scheduled(
        tx,
        ScheduledFilter {
            recurring_entry_id: Some(recurring_entry_id),
            status: None,
            due_as_of: None,
        },
    )
    .await?;

    let mut result = SyncScheduleResult::default();
    let expected_set: HashSet<NaiveDate> = dates.iter().copied().collect();
    let mut existing_by_date: HashMap<NaiveDate, ScheduledEntryRow> = HashMap::with_capacity(existing.len());

    for row in existing {
        if remove_stale_pending && row.status == ScheduledStatus::Pending && !expected_set.contains(&row.scheduled_date)
        {
            sqlx::query("DELETE FROM scheduled_entries WHERE id = $1 AND status = 'pending'")
                .bind(row.id)
                .execute(&mut **tx)
                .await?;
            result.removed_count += 1;
            continue;
        }
        existing_by_date.insert(row.scheduled_date, row);
    }

    for &date in dates {
        match existing_by_date.get(&date) {
            None => {
                let id = new_id();
                sqlx::query(
                    "INSERT INTO scheduled_entries (
                         id, company_id, recurring_entry_id, scheduled_date,
                         status, journal_entry_id, rule_version_id, created_at, updated_at
                     ) VALUES ($1, $2, $3, $4, 'pending', NULL, $5, $6, $6)",
                )
                .bind(id)
                .bind(company_id)
                .bind(recurring_entry_id)
                .bind(date)
                .bind(rule_version_id)
                .bind(now)
                .execute(&mut **tx)
                .await?;
                result.generated_count += 1;
            }
            Some(row) if row.status == ScheduledStatus::Pending && row.rule_version_id != Some(rule_version_id) => {
                sqlx::query(
                    "UPDATE scheduled_entries
                     SET rule_version_id = $2, updated_at = $3
                     WHERE id = $1 AND status = 'pending'",
                )
                .bind(row.id)
                .bind(rule_version_id)
                .bind(now)
                .execute(&mut **tx)
                .await?;
                result.repointed_count += 1;
            }
            Some(_) => {}
        }
    }

    Ok(result)
}

/// Repoints all `pending` scheduled entries of `recurring_entry_id` to
/// `rule_version_id`, returning how many rows were updated.
pub async fn repoint_pending_to_version(
    tx: &mut Tx,
    recurring_entry_id: Uuid,
    rule_version_id: Uuid,
    now: DateTime<Utc>,
) -> anyhow::Result<usize> {
    let res = sqlx::query(
        "UPDATE scheduled_entries
         SET rule_version_id = $2, updated_at = $3
         WHERE recurring_entry_id = $1
           AND status = 'pending'
           AND rule_version_id IS DISTINCT FROM $2",
    )
    .bind(recurring_entry_id)
    .bind(rule_version_id)
    .bind(now)
    .execute(&mut **tx)
    .await?;
    Ok(res.rows_affected() as usize)
}

pub async fn mark_scheduled_posted(
    tx: &mut Tx,
    id: Uuid,
    journal_entry_id: Uuid,
    rule_version_id: Uuid,
    now: DateTime<Utc>,
) -> anyhow::Result<Option<ScheduledEntryRow>> {
    let sql = format!(
        "UPDATE scheduled_entries
         SET status = 'posted',
             journal_entry_id = $2,
             rule_version_id = $3,
             updated_at = $4
         WHERE id = $1 AND status = 'pending'
         RETURNING {SCHEDULED_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(journal_entry_id)
        .bind(rule_version_id)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(scheduled_from_row).transpose()
}

pub async fn mark_scheduled_skipped(
    tx: &mut Tx,
    id: Uuid,
    now: DateTime<Utc>,
) -> anyhow::Result<Option<ScheduledEntryRow>> {
    let sql = format!(
        "UPDATE scheduled_entries
         SET status = 'skipped', updated_at = $2
         WHERE id = $1 AND status = 'pending'
         RETURNING {SCHEDULED_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(scheduled_from_row).transpose()
}

/// Lists pending scheduled entry IDs due on or before `as_of` for active
/// recurring journal entries whose own `auto_post` setting is `true`.
pub async fn list_due_pending_auto_post_ids(tx: &mut Tx, as_of: NaiveDate) -> anyhow::Result<Vec<Uuid>> {
    let ids: Vec<Uuid> = sqlx::query_scalar(
        "SELECT s.id
         FROM scheduled_entries s
         JOIN recurring_journal_entries r ON r.id = s.recurring_entry_id
         WHERE r.status = 'active'
           AND r.auto_post = true
           AND s.status = 'pending'
           AND s.scheduled_date <= $1
         ORDER BY s.scheduled_date ASC, s.id ASC",
    )
    .bind(as_of)
    .fetch_all(&mut **tx)
    .await?;
    Ok(ids)
}
