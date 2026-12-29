//! Journal entries and lines storage. Every query runs inside a company-scoped
//! transaction from [`crate::Store::begin`], where forced RLS isolates by
//! `company_id`.

use std::collections::{BTreeMap, HashMap};

use chrono::{DateTime, NaiveDate, Utc};
use serde::Serialize;
use sqlx::Row;
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::account::AccountSubType;
use visibooks_domain::attachment::RecordType;
use visibooks_domain::ledger::{
    AccountTotals, AdjustmentLineAccount, EntryKind, EntrySource, EntryStatus, EntryType, JOURNAL_LIST_DEFAULT_LIMIT,
    JOURNAL_LIST_MAX_LIMIT, JournalListCursor, Side, format_edit_version,
};

use crate::events::Event;
use crate::{Tx, new_id};

const ENTRY_COLS: &str = "id, period_id, entry_date, memo, status, entry_type, source, kind, \
    contact_id, csv_upload_id, created_by, posted_at, reversal_of_id, reversed_by_id, \
    adjusts_entry_id, adjustment_reason, edit_revision, created_at, updated_at, \
    closing_close_date, closing_pl_nets_sha256";

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JournalEntryRow {
    pub id: Uuid,
    pub period_id: Uuid,
    pub entry_date: NaiveDate,
    pub memo: Option<String>,
    pub status: EntryStatus,
    pub entry_type: EntryType,
    pub source: EntrySource,
    pub kind: EntryKind,
    pub contact_id: Option<Uuid>,
    pub csv_upload_id: Option<Uuid>,
    pub created_by: Option<Uuid>,
    pub posted_at: Option<DateTime<Utc>>,
    pub reversal_of_id: Option<Uuid>,
    pub reversed_by_id: Option<Uuid>,
    pub adjusts_entry_id: Option<Uuid>,
    pub adjustment_reason: Option<String>,
    pub edit_revision: i64,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub closing_close_date: Option<NaiveDate>,
    pub closing_pl_nets_sha256: Option<String>,
}

impl JournalEntryRow {
    pub fn edit_version(&self) -> String {
        format_edit_version(self.id, self.edit_revision)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JournalLineRow {
    pub id: Uuid,
    pub journal_entry_id: Uuid,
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
pub struct AccountSummary {
    pub id: Uuid,
    pub number: String,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JournalEntryListItem {
    pub entry: JournalEntryRow,
    pub total_debits: Cents,
    pub total_credits: Cents,
    pub account_summaries: Vec<AccountSummary>,
    pub attachment_count: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RecentAccountLine {
    pub id: Uuid,
    pub journal_entry_id: Uuid,
    pub entry_date: NaiveDate,
    pub entry_memo: Option<String>,
    pub line_memo: Option<String>,
    pub side: Side,
    pub amount: Cents,
    pub status: EntryStatus,
    pub posted_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Default, Clone, Copy)]
pub struct ListFilter {
    pub status: Option<EntryStatus>,
    pub from: Option<NaiveDate>,
    pub to: Option<NaiveDate>,
    pub account_id: Option<Uuid>,
    pub cursor: Option<JournalListCursor>,
    pub limit: Option<usize>,
}

/// One page of journal entries returned by [`list_page`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JournalEntryPage {
    pub entries: Vec<JournalEntryListItem>,
    pub has_more: bool,
    pub next_cursor: Option<JournalListCursor>,
}

pub struct NewJournalEntry<'a> {
    pub period_id: Uuid,
    pub entry_date: NaiveDate,
    pub memo: Option<&'a str>,
    pub entry_type: EntryType,
    pub source: EntrySource,
    pub kind: EntryKind,
    pub contact_id: Option<Uuid>,
    pub csv_upload_id: Option<Uuid>,
    pub created_by: Option<Uuid>,
}

pub struct NewJournalLine<'a> {
    pub account_id: Uuid,
    pub side: Side,
    pub amount: Cents,
    pub memo: Option<&'a str>,
    pub contact_id: Option<Uuid>,
    pub position: i32,
}

pub struct UpdateJournalEntry<'a> {
    pub period_id: Uuid,
    pub entry_date: NaiveDate,
    pub memo: Option<&'a str>,
    pub entry_type: EntryType,
}

pub struct NewReversalEntry<'a> {
    pub period_id: Uuid,
    pub entry_date: NaiveDate,
    pub memo: Option<&'a str>,
    pub source: EntrySource,
    pub created_by: Option<Uuid>,
    pub reversal_of_id: Uuid,
}

pub struct NewAdjustmentDraft<'a> {
    pub period_id: Uuid,
    pub entry_date: NaiveDate,
    pub memo: &'a str,
    pub adjusts_entry_id: Uuid,
    pub adjustment_reason: &'a str,
    pub created_by: Option<Uuid>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AdjustmentRequestRow {
    pub id: Uuid,
    pub key: String,
    pub request_digest: String,
    pub journal_entry_id: Option<Uuid>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

fn entry_from_row(r: &sqlx::postgres::PgRow) -> anyhow::Result<JournalEntryRow> {
    let raw_status: &str = r.get("status");
    let status = EntryStatus::parse(raw_status)
        .ok_or_else(|| anyhow::anyhow!("invalid journal entry status in db: {raw_status}"))?;
    let raw_type: &str = r.get("entry_type");
    let entry_type =
        EntryType::parse(raw_type).ok_or_else(|| anyhow::anyhow!("invalid journal entry_type in db: {raw_type}"))?;
    let raw_source: &str = r.get("source");
    let source =
        EntrySource::parse(raw_source).ok_or_else(|| anyhow::anyhow!("invalid journal source in db: {raw_source}"))?;
    let raw_kind: &str = r.get("kind");
    let kind = EntryKind::parse(raw_kind).ok_or_else(|| anyhow::anyhow!("invalid journal kind in db: {raw_kind}"))?;

    Ok(JournalEntryRow {
        id: r.get("id"),
        period_id: r.get("period_id"),
        entry_date: r.get("entry_date"),
        memo: r.get("memo"),
        status,
        entry_type,
        source,
        kind,
        contact_id: r.get("contact_id"),
        csv_upload_id: r.get("csv_upload_id"),
        created_by: r.get("created_by"),
        posted_at: r.get("posted_at"),
        reversal_of_id: r.get("reversal_of_id"),
        reversed_by_id: r.get("reversed_by_id"),
        adjusts_entry_id: r.get("adjusts_entry_id"),
        adjustment_reason: r.get("adjustment_reason"),
        edit_revision: r.get("edit_revision"),
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
        closing_close_date: r.get("closing_close_date"),
        closing_pl_nets_sha256: r.get("closing_pl_nets_sha256"),
    })
}

fn line_from_row(r: &sqlx::postgres::PgRow) -> anyhow::Result<JournalLineRow> {
    let raw_side: &str = r.get("side");
    let side = Side::parse(raw_side).ok_or_else(|| anyhow::anyhow!("invalid journal line side in db: {raw_side}"))?;
    Ok(JournalLineRow {
        id: r.get("id"),
        journal_entry_id: r.get("journal_entry_id"),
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

/// Lists one keyset-paginated page of journal entries newest first
/// (`ORDER BY entry_date DESC, created_at DESC, id DESC`), with per-entry
/// totals, unique account summaries, and attachment counts hydrated only for
/// the returned page.
pub async fn list_page(tx: &mut Tx, filter: ListFilter) -> anyhow::Result<JournalEntryPage> {
    let limit = filter
        .limit
        .unwrap_or(JOURNAL_LIST_DEFAULT_LIMIT)
        .clamp(1, JOURNAL_LIST_MAX_LIMIT);
    let fetch_limit = (limit as i64).saturating_add(1);
    let sql = format!(
        "SELECT {ENTRY_COLS}
         FROM journal_entries je
         WHERE ($1::text IS NULL OR je.status = $1)
           AND ($2::date IS NULL OR je.entry_date >= $2)
           AND ($3::date IS NULL OR je.entry_date <= $3)
           AND ($4::uuid IS NULL OR EXISTS (
               SELECT 1 FROM journal_lines jl
               WHERE jl.journal_entry_id = je.id AND jl.account_id = $4
           ))
           AND (
               $5::date IS NULL
               OR (je.entry_date, je.created_at, je.id) < ($5, $6, $7)
           )
         ORDER BY je.entry_date DESC, je.created_at DESC, je.id DESC
         LIMIT $8"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(filter.status.map(EntryStatus::as_str))
        .bind(filter.from)
        .bind(filter.to)
        .bind(filter.account_id)
        .bind(filter.cursor.map(|c| c.entry_date))
        .bind(filter.cursor.map(|c| c.created_at))
        .bind(filter.cursor.map(|c| c.id))
        .bind(fetch_limit)
        .fetch_all(&mut **tx)
        .await?;

    let mut entries: Vec<JournalEntryRow> = rows.iter().map(entry_from_row).collect::<anyhow::Result<_>>()?;
    let has_more = entries.len() > limit;
    if has_more {
        entries.truncate(limit);
    }
    let next_cursor = has_more
        .then(|| {
            entries.last().map(|last| JournalListCursor {
                entry_date: last.entry_date,
                created_at: last.created_at,
                id: last.id,
            })
        })
        .flatten();

    let hydrated = hydrate_list_items(tx, entries).await?;
    Ok(JournalEntryPage {
        entries: hydrated,
        has_more,
        next_cursor,
    })
}

/// Lists journal entries newest first (bounded by [`ListFilter::limit`],
/// defaulting to [`JOURNAL_LIST_DEFAULT_LIMIT`]), with per-entry totals and
/// unique account summaries.
pub async fn list(tx: &mut Tx, filter: ListFilter) -> anyhow::Result<Vec<JournalEntryListItem>> {
    Ok(list_page(tx, filter).await?.entries)
}

/// Lists all journal entries originating from a given CSV upload in creation order.
pub async fn list_by_csv_upload(tx: &mut Tx, csv_upload_id: Uuid) -> anyhow::Result<Vec<JournalEntryListItem>> {
    let sql = format!(
        "SELECT {ENTRY_COLS}
         FROM journal_entries
         WHERE csv_upload_id = $1
         ORDER BY created_at ASC, id ASC"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(csv_upload_id)
        .fetch_all(&mut **tx)
        .await?;
    let entries: Vec<JournalEntryRow> = rows.iter().map(entry_from_row).collect::<anyhow::Result<_>>()?;
    hydrate_list_items(tx, entries).await
}

async fn hydrate_list_items(tx: &mut Tx, entries: Vec<JournalEntryRow>) -> anyhow::Result<Vec<JournalEntryListItem>> {
    if entries.is_empty() {
        return Ok(Vec::new());
    }

    let entry_ids: Vec<Uuid> = entries.iter().map(|e| e.id).collect();
    let line_rows = sqlx::query(
        "SELECT jl.journal_entry_id, jl.account_id, jl.side, jl.amount_cents,
                a.number AS account_number, a.name AS account_name
         FROM journal_lines jl
         JOIN accounts a ON a.id = jl.account_id
         WHERE jl.journal_entry_id = ANY($1)
         ORDER BY jl.position ASC, jl.id ASC",
    )
    .bind(&entry_ids)
    .fetch_all(&mut **tx)
    .await?;

    let mut totals_by_entry: HashMap<Uuid, (Cents, Cents)> = HashMap::new();
    let mut accounts_by_entry: HashMap<Uuid, Vec<AccountSummary>> = HashMap::new();

    for r in line_rows {
        let entry_id: Uuid = r.get("journal_entry_id");
        let account_id: Uuid = r.get("account_id");
        let raw_side: &str = r.get("side");
        let side = Side::parse(raw_side).ok_or_else(|| anyhow::anyhow!("invalid side in db: {raw_side}"))?;
        let amount = Cents(r.get("amount_cents"));

        let totals = totals_by_entry.entry(entry_id).or_insert((Cents::ZERO, Cents::ZERO));
        match side {
            Side::Debit => totals.0 += amount,
            Side::Credit => totals.1 += amount,
        }

        let summaries = accounts_by_entry.entry(entry_id).or_default();
        if !summaries.iter().any(|s| s.id == account_id) {
            summaries.push(AccountSummary {
                id: account_id,
                number: r.get("account_number"),
                name: r.get("account_name"),
            });
        }
    }

    let attachment_counts = crate::attachments::counts_for_records(tx, RecordType::JournalEntry, &entry_ids).await?;

    Ok(entries
        .into_iter()
        .map(|entry| {
            let (total_debits, total_credits) = totals_by_entry
                .get(&entry.id)
                .copied()
                .unwrap_or((Cents::ZERO, Cents::ZERO));
            let account_summaries = accounts_by_entry.remove(&entry.id).unwrap_or_default();
            let attachment_count = attachment_counts.get(&entry.id).copied().unwrap_or(0);
            JournalEntryListItem {
                entry,
                total_debits,
                total_credits,
                account_summaries,
                attachment_count,
            }
        })
        .collect())
}

pub async fn get(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<JournalEntryRow>> {
    let sql = format!("SELECT {ENTRY_COLS} FROM journal_entries WHERE id = $1");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(entry_from_row).transpose()
}

pub async fn get_for_update(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<JournalEntryRow>> {
    let sql = format!("SELECT {ENTRY_COLS} FROM journal_entries WHERE id = $1 FOR UPDATE");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(entry_from_row).transpose()
}

/// Acquires a `FOR UPDATE` row lock on `id`, returning `true` if the row exists.
pub async fn lock_id(tx: &mut Tx, id: Uuid) -> anyhow::Result<bool> {
    let row = sqlx::query("SELECT id FROM journal_entries WHERE id = $1 FOR UPDATE")
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    Ok(row.is_some())
}

pub async fn list_lines(tx: &mut Tx, entry_id: Uuid) -> anyhow::Result<Vec<JournalLineRow>> {
    let rows = sqlx::query(
        "SELECT jl.id, jl.journal_entry_id, jl.account_id,
                a.number AS account_number, a.name AS account_name,
                jl.side, jl.amount_cents, jl.memo, jl.contact_id, jl.position,
                jl.created_at, jl.updated_at
         FROM journal_lines jl
         JOIN accounts a ON a.id = jl.account_id
         WHERE jl.journal_entry_id = $1
         ORDER BY jl.position ASC, jl.id ASC",
    )
    .bind(entry_id)
    .fetch_all(&mut **tx)
    .await?;
    rows.iter().map(line_from_row).collect()
}

pub async fn list_adjustment_ids(tx: &mut Tx, entry_id: Uuid) -> anyhow::Result<Vec<Uuid>> {
    let ids: Vec<Uuid> = sqlx::query_scalar(
        "SELECT id FROM journal_entries
         WHERE adjusts_entry_id = $1
         ORDER BY created_at ASC, id ASC",
    )
    .bind(entry_id)
    .fetch_all(&mut **tx)
    .await?;
    Ok(ids)
}

/// Returns active/sub_type attributes for every line's account on `entry_id`,
/// used to evaluate linked adjustment eligibility and restricted-account rules.
pub async fn list_line_account_info(tx: &mut Tx, entry_id: Uuid) -> anyhow::Result<Vec<AdjustmentLineAccount>> {
    let rows = sqlx::query(
        "SELECT a.active, a.sub_type
         FROM journal_lines jl
         JOIN accounts a ON a.id = jl.account_id
         WHERE jl.journal_entry_id = $1
         ORDER BY jl.position ASC, jl.id ASC",
    )
    .bind(entry_id)
    .fetch_all(&mut **tx)
    .await?;

    rows.iter()
        .map(|r| {
            let active: bool = r.get("active");
            let raw_sub: Option<&str> = r.get("sub_type");
            let sub_type = raw_sub
                .map(|s| AccountSubType::parse(s).ok_or_else(|| anyhow::anyhow!("invalid sub_type in db: {s}")))
                .transpose()?;
            Ok(AdjustmentLineAccount { active, sub_type })
        })
        .collect()
}

/// Acquires a transaction-scoped advisory lock for `(company_id, key)` so
/// concurrent idempotent adjustment requests serialize cleanly even when they
/// target different source entries.
pub async fn acquire_adjustment_lock(tx: &mut Tx, company_id: Uuid, key: &str) -> anyhow::Result<()> {
    let lock_key = format!("visibooks-adjustment:{company_id}:{key}");
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(lock_key)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// Looks up an existing idempotency request record for `key` within the
/// transaction's company scope.
pub async fn find_adjustment_request(tx: &mut Tx, key: &str) -> anyhow::Result<Option<AdjustmentRequestRow>> {
    let row = sqlx::query(
        "SELECT id, key, request_digest, journal_entry_id, created_at, updated_at
         FROM adjustment_requests
         WHERE key = $1",
    )
    .bind(key)
    .fetch_optional(&mut **tx)
    .await?;

    Ok(row.map(|r| AdjustmentRequestRow {
        id: r.get("id"),
        key: r.get("key"),
        request_digest: r.get("request_digest"),
        journal_entry_id: r.get("journal_entry_id"),
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
    }))
}

/// Inserts a durable idempotency request record linked to `journal_entry_id`.
pub async fn insert_adjustment_request(
    tx: &mut Tx,
    company_id: Uuid,
    key: &str,
    request_digest: &str,
    journal_entry_id: Uuid,
    now: DateTime<Utc>,
) -> anyhow::Result<AdjustmentRequestRow> {
    let id = new_id();
    let r = sqlx::query(
        "INSERT INTO adjustment_requests (
             id, company_id, key, request_digest, journal_entry_id, created_at, updated_at
         ) VALUES ($1, $2, $3, $4, $5, $6, $6)
         RETURNING id, key, request_digest, journal_entry_id, created_at, updated_at",
    )
    .bind(id)
    .bind(company_id)
    .bind(key)
    .bind(request_digest)
    .bind(journal_entry_id)
    .bind(now)
    .fetch_one(&mut **tx)
    .await?;

    Ok(AdjustmentRequestRow {
        id: r.get("id"),
        key: r.get("key"),
        request_digest: r.get("request_digest"),
        journal_entry_id: r.get("journal_entry_id"),
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
    })
}

/// Creates an empty manual `adjusting` draft linked to `new.adjusts_entry_id`.
pub async fn create_adjustment_draft(
    tx: &mut Tx,
    company_id: Uuid,
    new: NewAdjustmentDraft<'_>,
    now: DateTime<Utc>,
) -> anyhow::Result<JournalEntryRow> {
    let id = new_id();
    let sql = format!(
        "INSERT INTO journal_entries (
             id, company_id, period_id, entry_date, memo,
             status, entry_type, source, kind, created_by,
             adjusts_entry_id, adjustment_reason,
             edit_revision, created_at, updated_at
         ) VALUES ($1, $2, $3, $4, $5, 'draft', 'adjusting', 'manual', 'normal', $6, $7, $8, 0, $9, $9)
         RETURNING {ENTRY_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(company_id)
        .bind(new.period_id)
        .bind(new.entry_date)
        .bind(new.memo)
        .bind(new.created_by)
        .bind(new.adjusts_entry_id)
        .bind(new.adjustment_reason)
        .bind(now)
        .fetch_one(&mut **tx)
        .await?;
    entry_from_row(&row)
}

/// Up to `limit` most recent audit events related to this journal entry.
pub async fn list_related_events(tx: &mut Tx, entry_id: Uuid, limit: i64) -> anyhow::Result<Vec<Event>> {
    let id_text = entry_id.to_string();
    let rows = sqlx::query(
        "SELECT e.id, e.kind, e.entity_id, e.actor_kind, e.actor_id,
                p.name AS actor_name, p.email AS actor_email,
                e.command, e.mutation_decision_id, e.run_id, e.payload, e.created_at
         FROM events e
         LEFT JOIN people p ON e.actor_kind = 'person' AND p.id = e.actor_id
         WHERE e.entity_id = $1
            OR e.payload->>'journal_entry_id' = $2
            OR e.payload->>'reversal_id' = $2
            OR e.payload->>'adjusts_entry_id' = $2
         ORDER BY e.id DESC
         LIMIT $3",
    )
    .bind(entry_id)
    .bind(id_text)
    .bind(limit)
    .fetch_all(&mut **tx)
    .await?;

    Ok(rows.iter().map(crate::events::event_from_row).collect())
}

pub async fn person_name(tx: &mut Tx, person_id: Uuid) -> anyhow::Result<Option<String>> {
    let name: Option<String> = sqlx::query_scalar("SELECT name FROM people WHERE id = $1")
        .bind(person_id)
        .fetch_optional(&mut **tx)
        .await?;
    Ok(name.filter(|s| !s.is_empty()))
}

pub async fn create(
    tx: &mut Tx,
    company_id: Uuid,
    new: NewJournalEntry<'_>,
    lines: &[NewJournalLine<'_>],
    now: DateTime<Utc>,
) -> anyhow::Result<JournalEntryRow> {
    let (entry, _) = create_returning_line_ids(tx, company_id, new, lines, now).await?;
    Ok(entry)
}

/// Same as [`create`], also returning the newly inserted `journal_lines.id`
/// values in the same order as `lines`.
pub async fn create_returning_line_ids(
    tx: &mut Tx,
    company_id: Uuid,
    new: NewJournalEntry<'_>,
    lines: &[NewJournalLine<'_>],
    now: DateTime<Utc>,
) -> anyhow::Result<(JournalEntryRow, Vec<Uuid>)> {
    let id = new_id();
    sqlx::query(
        "INSERT INTO journal_entries (
             id, company_id, period_id, entry_date, memo,
             status, entry_type, source, kind, contact_id, csv_upload_id, created_by,
             edit_revision, created_at, updated_at
         ) VALUES ($1, $2, $3, $4, $5, 'draft', $6, $7, $8, $9, $10, $11, 0, $12, $12)",
    )
    .bind(id)
    .bind(company_id)
    .bind(new.period_id)
    .bind(new.entry_date)
    .bind(new.memo)
    .bind(new.entry_type.as_str())
    .bind(new.source.as_str())
    .bind(new.kind.as_str())
    .bind(new.contact_id)
    .bind(new.csv_upload_id)
    .bind(new.created_by)
    .bind(now)
    .execute(&mut **tx)
    .await?;

    let line_ids = insert_lines(tx, company_id, id, lines, now).await?;

    // Re-read after line inserts so edit_revision reflects the post-trigger value.
    let entry = get(tx, id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("newly created journal entry {id} vanished"))?;
    Ok((entry, line_ids))
}

pub async fn update(
    tx: &mut Tx,
    company_id: Uuid,
    id: Uuid,
    patch: UpdateJournalEntry<'_>,
    replace_lines: Option<&[NewJournalLine<'_>]>,
    now: DateTime<Utc>,
) -> anyhow::Result<Option<JournalEntryRow>> {
    Ok(update_returning_line_ids(tx, company_id, id, patch, replace_lines, now)
        .await?
        .map(|(entry, _)| entry))
}

/// Same as [`update`], also returning the newly inserted `journal_lines.id`
/// values when `replace_lines` was `Some`.
pub async fn update_returning_line_ids(
    tx: &mut Tx,
    company_id: Uuid,
    id: Uuid,
    patch: UpdateJournalEntry<'_>,
    replace_lines: Option<&[NewJournalLine<'_>]>,
    now: DateTime<Utc>,
) -> anyhow::Result<Option<(JournalEntryRow, Option<Vec<Uuid>>)>> {
    let updated = sqlx::query(
        "UPDATE journal_entries
         SET period_id = $2, entry_date = $3, memo = $4, entry_type = $5, updated_at = $6
         WHERE id = $1",
    )
    .bind(id)
    .bind(patch.period_id)
    .bind(patch.entry_date)
    .bind(patch.memo)
    .bind(patch.entry_type.as_str())
    .bind(now)
    .execute(&mut **tx)
    .await?;

    if updated.rows_affected() == 0 {
        return Ok(None);
    }

    let new_line_ids = if let Some(lines) = replace_lines {
        sqlx::query("DELETE FROM journal_lines WHERE journal_entry_id = $1")
            .bind(id)
            .execute(&mut **tx)
            .await?;
        Some(insert_lines(tx, company_id, id, lines, now).await?)
    } else {
        None
    };

    Ok(get(tx, id).await?.map(|entry| (entry, new_line_ids)))
}

async fn insert_lines(
    tx: &mut Tx,
    company_id: Uuid,
    entry_id: Uuid,
    lines: &[NewJournalLine<'_>],
    now: DateTime<Utc>,
) -> anyhow::Result<Vec<Uuid>> {
    let mut ids = Vec::with_capacity(lines.len());
    for line in lines {
        let line_id = new_id();
        sqlx::query(
            "INSERT INTO journal_lines (
                 id, company_id, journal_entry_id, account_id,
                 side, amount_cents, memo, contact_id, position, created_at, updated_at
             ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $10)",
        )
        .bind(line_id)
        .bind(company_id)
        .bind(entry_id)
        .bind(line.account_id)
        .bind(line.side.as_str())
        .bind(line.amount.0)
        .bind(line.memo)
        .bind(line.contact_id)
        .bind(line.position)
        .bind(now)
        .execute(&mut **tx)
        .await?;
        ids.push(line_id);
    }
    Ok(ids)
}

pub async fn delete(tx: &mut Tx, id: Uuid) -> anyhow::Result<bool> {
    let res = sqlx::query("DELETE FROM journal_entries WHERE id = $1")
        .bind(id)
        .execute(&mut **tx)
        .await?;
    Ok(res.rows_affected() == 1)
}

pub async fn mark_posted(tx: &mut Tx, id: Uuid, now: DateTime<Utc>) -> anyhow::Result<Option<JournalEntryRow>> {
    let sql = format!(
        "UPDATE journal_entries
         SET status = 'posted', posted_at = $2, updated_at = $2
         WHERE id = $1 AND status = 'draft'
         RETURNING {ENTRY_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(entry_from_row).transpose()
}

/// Atomically creates a posted `reversing` journal entry (inserted as draft ->
/// lines -> posted so immutability triggers remain satisfied) and transitions
/// the original entry from `posted` to `reversed` with `reversed_by_id` set.
///
/// Returns `(updated_original, posted_reversal)` or `None` if the original
/// entry was no longer `posted` with `reversed_by_id IS NULL`.
pub async fn create_reversal(
    tx: &mut Tx,
    company_id: Uuid,
    new: NewReversalEntry<'_>,
    lines: &[NewJournalLine<'_>],
    now: DateTime<Utc>,
) -> anyhow::Result<Option<(JournalEntryRow, JournalEntryRow)>> {
    Ok(create_reversal_returning_line_ids(tx, company_id, new, lines, now)
        .await?
        .map(|(orig, rev, _)| (orig, rev)))
}

/// Same as [`create_reversal`], also returning the newly inserted reversal
/// `journal_lines.id` values in the exact order of `lines`.
pub async fn create_reversal_returning_line_ids(
    tx: &mut Tx,
    company_id: Uuid,
    new: NewReversalEntry<'_>,
    lines: &[NewJournalLine<'_>],
    now: DateTime<Utc>,
) -> anyhow::Result<Option<(JournalEntryRow, JournalEntryRow, Vec<Uuid>)>> {
    let reversal_id = new_id();
    sqlx::query(
        "INSERT INTO journal_entries (
             id, company_id, period_id, entry_date, memo,
             status, entry_type, source, kind, contact_id, created_by,
             reversal_of_id, edit_revision, created_at, updated_at
         ) VALUES ($1, $2, $3, $4, $5, 'draft', 'reversing', $6, 'normal', NULL, $7, $8, 0, $9, $9)",
    )
    .bind(reversal_id)
    .bind(company_id)
    .bind(new.period_id)
    .bind(new.entry_date)
    .bind(new.memo)
    .bind(new.source.as_str())
    .bind(new.created_by)
    .bind(new.reversal_of_id)
    .bind(now)
    .execute(&mut **tx)
    .await?;

    let line_ids = insert_lines(tx, company_id, reversal_id, lines, now).await?;

    let reversal = mark_posted(tx, reversal_id, now)
        .await?
        .ok_or_else(|| anyhow::anyhow!("newly created reversal entry {reversal_id} could not be marked posted"))?;

    let sql = format!(
        "UPDATE journal_entries
         SET status = 'reversed', reversed_by_id = $2, updated_at = $3
         WHERE id = $1 AND status = 'posted' AND reversed_by_id IS NULL
         RETURNING {ENTRY_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(new.reversal_of_id)
        .bind(reversal.id)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await?;
    let Some(updated_original) = row.as_ref().map(entry_from_row).transpose()? else {
        return Ok(None);
    };

    Ok(Some((updated_original, reversal, line_ids)))
}

pub async fn set_contact(
    tx: &mut Tx,
    id: Uuid,
    contact_id: Option<Uuid>,
    now: DateTime<Utc>,
) -> anyhow::Result<Option<JournalEntryRow>> {
    let sql = format!(
        "UPDATE journal_entries
         SET contact_id = $2, updated_at = $3
         WHERE id = $1
         RETURNING {ENTRY_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(contact_id)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(entry_from_row).transpose()
}

/// Sum of posted (and reversed) journal lines per account, optionally up to
/// `as_of` (inclusive: `entry_date <= as_of`).
///
/// Follows VisiBooks' single inclusion rule: `status IN ('posted', 'reversed')`
/// so same-date reversals cancel to zero and later-date void reversals preserve
/// closed-period historical balances.
pub async fn account_balances(tx: &mut Tx, as_of: Option<NaiveDate>) -> anyhow::Result<BTreeMap<Uuid, AccountTotals>> {
    let rows = sqlx::query(
        "SELECT
             jl.account_id,
             COALESCE(SUM(CASE WHEN jl.side = 'debit' THEN jl.amount_cents ELSE 0 END), 0)::bigint AS debit_cents,
             COALESCE(SUM(CASE WHEN jl.side = 'credit' THEN jl.amount_cents ELSE 0 END), 0)::bigint AS credit_cents
         FROM journal_lines jl
         JOIN journal_entries je ON je.id = jl.journal_entry_id
         WHERE je.status IN ('posted', 'reversed')
           AND ($1::date IS NULL OR je.entry_date <= $1)
         GROUP BY jl.account_id
         ORDER BY jl.account_id",
    )
    .bind(as_of)
    .fetch_all(&mut **tx)
    .await?;

    let mut out = BTreeMap::new();
    for r in rows {
        let account_id: Uuid = r.get("account_id");
        let debit = Cents(r.get("debit_cents"));
        let credit = Cents(r.get("credit_cents"));
        out.insert(
            account_id,
            AccountTotals {
                account_id,
                debit,
                credit,
            },
        );
    }
    Ok(out)
}

/// Most recent posted (or reversed) lines for one account, newest first.
pub async fn recent_posted_lines_for_account(
    tx: &mut Tx,
    account_id: Uuid,
    limit: i64,
) -> anyhow::Result<Vec<RecentAccountLine>> {
    let rows = sqlx::query(
        "SELECT
             jl.id, jl.journal_entry_id, je.entry_date,
             je.memo AS entry_memo, jl.memo AS line_memo,
             jl.side, jl.amount_cents, je.status, je.posted_at
         FROM journal_lines jl
         JOIN journal_entries je ON je.id = jl.journal_entry_id
         WHERE jl.account_id = $1
           AND je.status IN ('posted', 'reversed')
         ORDER BY je.entry_date DESC, je.created_at DESC, jl.id DESC
         LIMIT $2",
    )
    .bind(account_id)
    .bind(limit)
    .fetch_all(&mut **tx)
    .await?;

    rows.iter()
        .map(|r| {
            let raw_side: &str = r.get("side");
            let side = Side::parse(raw_side).ok_or_else(|| anyhow::anyhow!("invalid side in db: {raw_side}"))?;
            let raw_status: &str = r.get("status");
            let status =
                EntryStatus::parse(raw_status).ok_or_else(|| anyhow::anyhow!("invalid status in db: {raw_status}"))?;
            Ok(RecentAccountLine {
                id: r.get("id"),
                journal_entry_id: r.get("journal_entry_id"),
                entry_date: r.get("entry_date"),
                entry_memo: r.get("entry_memo"),
                line_memo: r.get("line_memo"),
                side,
                amount: Cents(r.get("amount_cents")),
                status,
                posted_at: r.get("posted_at"),
            })
        })
        .collect()
}

/// Returns the company's ledger start date from `company_settings` (`None` when
/// it isn't set or the company has no settings row yet). The query runs under
/// the transaction's company scope.
pub async fn ledger_start_date(tx: &mut Tx) -> anyhow::Result<Option<NaiveDate>> {
    let date: Option<Option<NaiveDate>> = sqlx::query_scalar("SELECT ledger_start_date FROM company_settings")
        .fetch_optional(&mut **tx)
        .await?;
    Ok(date.flatten())
}

/// Summary of a draft journal entry for close-readiness evidence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DraftEntrySummary {
    pub id: Uuid,
    pub entry_date: NaiveDate,
    pub memo: Option<String>,
}

/// Acquires a transaction-scoped advisory lock for `(company_id, fy_start)` so
/// concurrent approvals of competing closing entries for the same fiscal year
/// serialize cleanly even when they target different accounting periods (e.g.
/// Dec 31 vs Jan 1).
pub async fn acquire_closing_lock(tx: &mut Tx, company_id: Uuid, fy_start: NaiveDate) -> anyhow::Result<()> {
    let lock_key = format!("visibooks-closing:{company_id}:{fy_start}");
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(lock_key)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// Returns the id and date of a draft or posted (not reversed) closing entry
/// dated after `after` and on or before `through`, if any.
///
/// Closing entries default to the day after the close date, so a trial balance
/// through the close date does not see them; this is the guard that keeps one
/// year from being closed twice.
pub async fn find_live_closing_entry_between(
    tx: &mut Tx,
    after: NaiveDate,
    through: NaiveDate,
) -> anyhow::Result<Option<(Uuid, NaiveDate)>> {
    let row = sqlx::query(
        "SELECT id, entry_date
         FROM journal_entries
         WHERE entry_type = 'closing'
           AND status IN ('draft', 'posted')
           AND entry_date > $1
           AND entry_date <= $2
         ORDER BY entry_date ASC, id ASC
         LIMIT 1",
    )
    .bind(after)
    .bind(through)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.map(|r| (r.get("id"), r.get("entry_date"))))
}

/// Counts draft journal entries belonging to `period_id` or dated within `[start_date, end_date]`.
pub async fn count_drafts_in_period(
    tx: &mut Tx,
    period_id: Uuid,
    start_date: NaiveDate,
    end_date: NaiveDate,
) -> anyhow::Result<i64> {
    let n: i64 = sqlx::query_scalar(
        "SELECT COUNT(*)
         FROM journal_entries
         WHERE status = 'draft'
           AND (period_id = $1 OR (entry_date >= $2 AND entry_date <= $3))",
    )
    .bind(period_id)
    .bind(start_date)
    .bind(end_date)
    .fetch_one(&mut **tx)
    .await?;
    Ok(n)
}

/// Lists up to `limit` draft journal entries belonging to `period_id` or dated
/// within `[start_date, end_date]`, ordered by `entry_date ASC, id ASC`.
pub async fn list_drafts_in_period(
    tx: &mut Tx,
    period_id: Uuid,
    start_date: NaiveDate,
    end_date: NaiveDate,
    limit: i64,
) -> anyhow::Result<Vec<DraftEntrySummary>> {
    let rows = sqlx::query(
        "SELECT id, entry_date, memo
         FROM journal_entries
         WHERE status = 'draft'
           AND (period_id = $1 OR (entry_date >= $2 AND entry_date <= $3))
         ORDER BY entry_date ASC, id ASC
         LIMIT $4",
    )
    .bind(period_id)
    .bind(start_date)
    .bind(end_date)
    .bind(limit)
    .fetch_all(&mut **tx)
    .await?;

    Ok(rows
        .into_iter()
        .map(|r| DraftEntrySummary {
            id: r.get("id"),
            entry_date: r.get("entry_date"),
            memo: r.get("memo"),
        })
        .collect())
}

/// Counts journal entries (of any status: draft, posted, or reversed) in
/// `period_id` whose `entry_date` falls outside `[start_date, end_date]`.
pub async fn count_entries_outside_range(
    tx: &mut Tx,
    period_id: Uuid,
    start_date: NaiveDate,
    end_date: NaiveDate,
) -> anyhow::Result<i64> {
    let n: i64 = sqlx::query_scalar(
        "SELECT COUNT(*)
         FROM journal_entries
         WHERE period_id = $1
           AND (entry_date < $2 OR entry_date > $3)",
    )
    .bind(period_id)
    .bind(start_date)
    .bind(end_date)
    .fetch_one(&mut **tx)
    .await?;
    Ok(n)
}

/// Sums debit/credit totals from the active posted opening entry
/// (`kind = 'opening' AND status = 'posted'`) for the requested accounts.
///
/// Reversed opening entries are excluded because their reversing entries cancel
/// them out in the general ledger, leaving only the active opening balance.
pub async fn opening_entry_account_balances(
    tx: &mut Tx,
    account_ids: &[Uuid],
) -> anyhow::Result<BTreeMap<Uuid, AccountTotals>> {
    if account_ids.is_empty() {
        return Ok(BTreeMap::new());
    }
    let rows = sqlx::query(
        "SELECT
             jl.account_id,
             COALESCE(SUM(CASE WHEN jl.side = 'debit' THEN jl.amount_cents ELSE 0 END), 0)::bigint AS debit_cents,
             COALESCE(SUM(CASE WHEN jl.side = 'credit' THEN jl.amount_cents ELSE 0 END), 0)::bigint AS credit_cents
         FROM journal_lines jl
         JOIN journal_entries je ON je.id = jl.journal_entry_id
         WHERE je.kind = 'opening'
           AND je.status = 'posted'
           AND jl.account_id = ANY($1)
         GROUP BY jl.account_id
         ORDER BY jl.account_id",
    )
    .bind(account_ids)
    .fetch_all(&mut **tx)
    .await?;

    let mut out = BTreeMap::new();
    for r in rows {
        let account_id: Uuid = r.get("account_id");
        out.insert(
            account_id,
            AccountTotals {
                account_id,
                debit: Cents(r.get("debit_cents")),
                credit: Cents(r.get("credit_cents")),
            },
        );
    }
    Ok(out)
}

/// Closing staleness metadata stamped onto a closing draft at creation time so
/// `journal.post` can recompute the P&L snapshot through `close_date` and
/// refuse with `closing_entry_stale` if inputs changed before posting.
pub struct NewClosingMetadata<'a> {
    pub close_date: NaiveDate,
    pub pl_nets_sha256: &'a str,
}

/// Same as [`create_returning_line_ids`], optionally attaching closing
/// staleness metadata (`closing_close_date`, `closing_pl_nets_sha256`) in the
/// initial `INSERT`.
pub async fn create_with_closing_metadata_returning_line_ids(
    tx: &mut Tx,
    company_id: Uuid,
    new: NewJournalEntry<'_>,
    lines: &[NewJournalLine<'_>],
    closing: Option<NewClosingMetadata<'_>>,
    now: DateTime<Utc>,
) -> anyhow::Result<(JournalEntryRow, Vec<Uuid>)> {
    let id = new_id();
    let (closing_close_date, closing_pl_nets_sha256) = match closing {
        Some(meta) => (Some(meta.close_date), Some(meta.pl_nets_sha256)),
        None => (None, None),
    };
    sqlx::query(
        "INSERT INTO journal_entries (
             id, company_id, period_id, entry_date, memo,
             status, entry_type, source, kind, contact_id, csv_upload_id, created_by,
             closing_close_date, closing_pl_nets_sha256,
             edit_revision, created_at, updated_at
         ) VALUES ($1, $2, $3, $4, $5, 'draft', $6, $7, $8, $9, $10, $11, $12, $13, 0, $14, $14)",
    )
    .bind(id)
    .bind(company_id)
    .bind(new.period_id)
    .bind(new.entry_date)
    .bind(new.memo)
    .bind(new.entry_type.as_str())
    .bind(new.source.as_str())
    .bind(new.kind.as_str())
    .bind(new.contact_id)
    .bind(new.csv_upload_id)
    .bind(new.created_by)
    .bind(closing_close_date)
    .bind(closing_pl_nets_sha256)
    .bind(now)
    .execute(&mut **tx)
    .await?;

    let line_ids = insert_lines(tx, company_id, id, lines, now).await?;

    // Re-read after line inserts so edit_revision reflects the post-trigger value.
    let entry = get(tx, id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("newly created journal entry {id} vanished"))?;
    Ok((entry, line_ids))
}

/// Returns the id and date of a draft or posted (not reversed) closing entry
/// dated in `(after, through]`, optionally excluding `exclude_id` (used when
/// posting an existing closing draft so it does not trip on itself).
pub async fn find_live_closing_entry_between_excluding(
    tx: &mut Tx,
    after: NaiveDate,
    through: NaiveDate,
    exclude_id: Option<Uuid>,
) -> anyhow::Result<Option<(Uuid, NaiveDate)>> {
    let row = sqlx::query(
        "SELECT id, entry_date
         FROM journal_entries
         WHERE entry_type = 'closing'
           AND status IN ('draft', 'posted')
           AND entry_date > $1
           AND entry_date <= $2
           AND ($3::uuid IS NULL OR id <> $3)
         ORDER BY entry_date ASC, id ASC
         LIMIT 1",
    )
    .bind(after)
    .bind(through)
    .bind(exclude_id)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.map(|r| (r.get("id"), r.get("entry_date"))))
}
