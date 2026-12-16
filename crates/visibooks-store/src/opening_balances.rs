//! Opening balances and opening balance versions storage.
//!
//! Every query runs inside a company-scoped [`Tx`] from [`crate::Store::begin`],
//! protected by forced row-level security.

use chrono::{DateTime, NaiveDate, Utc};
use serde::Serialize;
use serde_json::Value;
use sqlx::Row;
use uuid::Uuid;
use visibooks_domain::ledger::{EntrySource, EntryStatus};
use visibooks_domain::opening_balance::{
    END_REASON_REPLACED, OPENING_EQUITY_ACCOUNT_NAME, OpeningBalanceSource, VersionLifecycleStatus,
};

use crate::accounts::{self, Account};
use crate::journal::{self, JournalEntryRow, NewJournalLine};
use crate::{Tx, new_id};

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OpeningBalanceVersionRow {
    pub id: Uuid,
    pub version_number: i32,
    pub ledger_start_date: NaiveDate,
    pub journal_entry_reference_id: Option<Uuid>,
    pub source: OpeningBalanceSource,
    pub lifecycle_status: VersionLifecycleStatus,
    pub created_by: Option<Uuid>,
    pub created_by_name: Option<String>,
    pub ended_by: Option<Uuid>,
    pub ended_by_name: Option<String>,
    pub ended_at: Option<DateTime<Utc>>,
    pub end_reason: Option<String>,
    pub supersedes_id: Option<Uuid>,
    pub snapshot: Value,
    pub evidence: Value,
    pub created_at: DateTime<Utc>,
}

pub struct NewOpeningBalanceVersion<'a> {
    pub ledger_start_date: NaiveDate,
    pub journal_entry_reference_id: Option<Uuid>,
    pub source: OpeningBalanceSource,
    pub created_by: Option<Uuid>,
    pub snapshot: &'a Value,
    pub evidence: &'a Value,
}

const SELECT_VERSION_SQL: &str = "
    SELECT v.id,
           v.version_number,
           v.ledger_start_date,
           v.journal_entry_reference_id,
           v.source,
           v.lifecycle_status,
           v.created_by,
           cp.name AS created_by_name,
           cp.email AS created_by_email,
           v.ended_by,
           ep.name AS ended_by_name,
           ep.email AS ended_by_email,
           v.ended_at,
           v.end_reason,
           v.supersedes_id,
           v.snapshot,
           v.evidence,
           v.created_at
    FROM opening_balance_versions v
    LEFT JOIN people cp ON cp.id = v.created_by
    LEFT JOIN people ep ON ep.id = v.ended_by
";

fn display_name(name: Option<String>, email: Option<String>) -> Option<String> {
    name.filter(|s| !s.trim().is_empty())
        .or_else(|| email.filter(|s| !s.trim().is_empty()))
}

fn version_from_row(r: &sqlx::postgres::PgRow) -> anyhow::Result<OpeningBalanceVersionRow> {
    let raw_source: &str = r.get("source");
    let source = OpeningBalanceSource::parse(raw_source)
        .ok_or_else(|| anyhow::anyhow!("invalid opening_balance_versions.source in db: {raw_source:?}"))?;
    let raw_status: &str = r.get("lifecycle_status");
    let lifecycle_status = VersionLifecycleStatus::parse(raw_status)
        .ok_or_else(|| anyhow::anyhow!("invalid opening_balance_versions.lifecycle_status in db: {raw_status:?}"))?;

    Ok(OpeningBalanceVersionRow {
        id: r.get("id"),
        version_number: r.get("version_number"),
        ledger_start_date: r.get("ledger_start_date"),
        journal_entry_reference_id: r.get("journal_entry_reference_id"),
        source,
        lifecycle_status,
        created_by: r.get("created_by"),
        created_by_name: display_name(r.get("created_by_name"), r.get("created_by_email")),
        ended_by: r.get("ended_by"),
        ended_by_name: display_name(r.get("ended_by_name"), r.get("ended_by_email")),
        ended_at: r.get("ended_at"),
        end_reason: r.get("end_reason"),
        supersedes_id: r.get("supersedes_id"),
        snapshot: r.get("snapshot"),
        evidence: r.get("evidence"),
        created_at: r.get("created_at"),
    })
}

/// Ensures the company's `company_settings` row exists and acquires a
/// `FOR UPDATE` row lock on it, returning the current `ledger_start_date`.
pub async fn lock_or_create_settings(
    tx: &mut Tx,
    company_id: Uuid,
    now: DateTime<Utc>,
) -> anyhow::Result<Option<NaiveDate>> {
    sqlx::query(
        "INSERT INTO company_settings (company_id, created_at, updated_at)
         VALUES ($1, $2, $2)
         ON CONFLICT (company_id) DO NOTHING",
    )
    .bind(company_id)
    .bind(now)
    .execute(&mut **tx)
    .await?;

    let date: Option<NaiveDate> = sqlx::query_scalar(
        "SELECT ledger_start_date
         FROM company_settings
         WHERE company_id = $1
         FOR UPDATE",
    )
    .bind(company_id)
    .fetch_one(&mut **tx)
    .await?;

    Ok(date)
}

/// Returns the company's current (non-reversed) opening journal entry
/// (`kind = 'opening' AND status <> 'reversed'`), if any.
pub async fn get_opening_entry(tx: &mut Tx) -> anyhow::Result<Option<JournalEntryRow>> {
    let id: Option<Uuid> =
        sqlx::query_scalar("SELECT id FROM journal_entries WHERE kind = 'opening' AND status <> 'reversed'")
            .fetch_optional(&mut **tx)
            .await?;
    match id {
        Some(id) => journal::get(tx, id).await,
        None => Ok(None),
    }
}

/// Locks (`FOR UPDATE`) and returns the company's current (non-reversed)
/// opening journal entry, if any.
pub async fn get_opening_entry_for_update(tx: &mut Tx) -> anyhow::Result<Option<JournalEntryRow>> {
    let id: Option<Uuid> =
        sqlx::query_scalar("SELECT id FROM journal_entries WHERE kind = 'opening' AND status <> 'reversed' FOR UPDATE")
            .fetch_optional(&mut **tx)
            .await?;
    match id {
        Some(id) => journal::get(tx, id).await,
        None => Ok(None),
    }
}

/// Returns true if any posted (or reversed) journal entry other than
/// `opening_entry_id` exists in this company, locking opening balance edits.
pub async fn has_other_posted_entries(tx: &mut Tx, opening_entry_id: Option<Uuid>) -> anyhow::Result<bool> {
    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS (
             SELECT 1 FROM journal_entries
             WHERE status IN ('posted', 'reversed')
               AND ($1::uuid IS NULL OR id <> $1)
         )",
    )
    .bind(opening_entry_id)
    .fetch_one(&mut **tx)
    .await?;
    Ok(exists)
}

/// Counts posted (or reversed) normal journal entries dated in
/// `[from_inclusive, to_exclusive)` that would be orphaned by moving
/// `ledger_start_date` forward.
///
/// Reversing entries whose target is a `kind = 'opening'` entry are excluded:
/// they cancel their superseded opening entry to zero on the prior start date
/// rather than representing normal ledger activity before the new start date.
pub async fn count_normal_posted_entries_in_range(
    tx: &mut Tx,
    from_inclusive: NaiveDate,
    to_exclusive: NaiveDate,
) -> anyhow::Result<i64> {
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*)
         FROM journal_entries je
         WHERE je.kind = 'normal'
           AND je.status IN ('posted', 'reversed')
           AND je.entry_date >= $1
           AND je.entry_date < $2
           AND NOT (
               je.entry_type = 'reversing'
               AND je.reversal_of_id IS NOT NULL
               AND EXISTS (
                   SELECT 1 FROM journal_entries orig
                   WHERE orig.id = je.reversal_of_id
                     AND orig.kind = 'opening'
               )
           )",
    )
    .bind(from_inclusive)
    .bind(to_exclusive)
    .fetch_one(&mut **tx)
    .await?;
    Ok(count)
}

/// Finds an account in the current company by case-insensitive name, preferring
/// an exact case match if multiple exist.
pub async fn find_account_by_name_ci(tx: &mut Tx, name: &str) -> anyhow::Result<Option<Account>> {
    let id: Option<Uuid> = sqlx::query_scalar(
        "SELECT id
         FROM accounts
         WHERE LOWER(name) = LOWER($1)
         ORDER BY (name = $1) DESC, id ASC
         LIMIT 1",
    )
    .bind(name)
    .fetch_optional(&mut **tx)
    .await?;
    match id {
        Some(id) => accounts::get_by_id(tx, id).await,
        None => Ok(None),
    }
}

/// Finds the company's opening-equity offset account, if one exists.
///
/// Single store-layer entry point so features (opening balances, loan
/// activation, etc.) never look up an account by the literal name
/// `"Opening Equity"`.
pub async fn find_opening_equity_account(tx: &mut Tx) -> anyhow::Result<Option<Account>> {
    find_account_by_name_ci(tx, OPENING_EQUITY_ACCOUNT_NAME).await
}

/// Atomically replaces an unlocked opening journal entry's header and lines and
/// leaves it `posted` in the same transaction.
///
/// Uses the narrowly scoped transaction-local `visibooks.allow_opening_replace`
/// flag enforced by `journal_entries_guard_immutable`, which still refuses any
/// non-opening entry or any locked opening entry.
#[allow(clippy::too_many_arguments)]
pub async fn replace_opening_entry(
    tx: &mut Tx,
    company_id: Uuid,
    existing: &JournalEntryRow,
    period_id: Uuid,
    entry_date: NaiveDate,
    memo: &str,
    source: EntrySource,
    created_by: Option<Uuid>,
    lines: &[NewJournalLine<'_>],
    now: DateTime<Utc>,
) -> anyhow::Result<JournalEntryRow> {
    sqlx::query("SELECT set_config('visibooks.allow_opening_replace', 'on', true)")
        .execute(&mut **tx)
        .await?;

    let result: anyhow::Result<JournalEntryRow> = async {
        if existing.status == EntryStatus::Posted {
            sqlx::query(
                "UPDATE journal_entries
                 SET status = 'draft', posted_at = NULL, updated_at = $2
                 WHERE id = $1 AND kind = 'opening' AND status = 'posted'",
            )
            .bind(existing.id)
            .bind(now)
            .execute(&mut **tx)
            .await?;
        }

        sqlx::query(
            "UPDATE journal_entries
             SET period_id = $2,
                 entry_date = $3,
                 memo = $4,
                 entry_type = 'standard',
                 source = $5,
                 created_by = $6,
                 updated_at = $7
             WHERE id = $1 AND kind = 'opening' AND status = 'draft'",
        )
        .bind(existing.id)
        .bind(period_id)
        .bind(entry_date)
        .bind(memo)
        .bind(source.as_str())
        .bind(created_by)
        .bind(now)
        .execute(&mut **tx)
        .await?;

        sqlx::query("DELETE FROM journal_lines WHERE journal_entry_id = $1")
            .bind(existing.id)
            .execute(&mut **tx)
            .await?;

        for line in lines {
            sqlx::query(
                "INSERT INTO journal_lines (
                     id, company_id, journal_entry_id, account_id,
                     side, amount_cents, memo, position, created_at, updated_at
                 ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $9)",
            )
            .bind(new_id())
            .bind(company_id)
            .bind(existing.id)
            .bind(line.account_id)
            .bind(line.side.as_str())
            .bind(line.amount.0)
            .bind(line.memo)
            .bind(line.position)
            .bind(now)
            .execute(&mut **tx)
            .await?;
        }

        journal::mark_posted(tx, existing.id, now)
            .await?
            .ok_or_else(|| anyhow::anyhow!("opening journal entry {} failed to re-post", existing.id))
    }
    .await;

    if result.is_ok() {
        sqlx::query("SELECT set_config('visibooks.allow_opening_replace', 'off', true)")
            .execute(&mut **tx)
            .await?;
    }

    result
}

/// Deletes an unlocked opening journal entry (for start-fresh reset).
pub async fn delete_opening_entry(tx: &mut Tx, entry_id: Uuid) -> anyhow::Result<bool> {
    sqlx::query("SELECT set_config('visibooks.allow_opening_replace', 'on', true)")
        .execute(&mut **tx)
        .await?;

    let res = sqlx::query("DELETE FROM journal_entries WHERE id = $1 AND kind = 'opening'")
        .bind(entry_id)
        .execute(&mut **tx)
        .await;

    if res.is_ok() {
        sqlx::query("SELECT set_config('visibooks.allow_opening_replace', 'off', true)")
            .execute(&mut **tx)
            .await?;
    }

    Ok(res?.rows_affected() == 1)
}

/// Fetches the single active opening balance version for the current company, if any.
pub async fn get_active_version(tx: &mut Tx) -> anyhow::Result<Option<OpeningBalanceVersionRow>> {
    let sql = format!("{SELECT_VERSION_SQL} WHERE v.lifecycle_status = 'active'");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql)).fetch_optional(&mut **tx).await?;
    row.as_ref().map(version_from_row).transpose()
}

/// Fetches one opening balance version by ID.
pub async fn get_version(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<OpeningBalanceVersionRow>> {
    let sql = format!("{SELECT_VERSION_SQL} WHERE v.id = $1");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(version_from_row).transpose()
}

/// Lists all opening balance versions for the current company, newest first.
pub async fn list_versions(tx: &mut Tx) -> anyhow::Result<Vec<OpeningBalanceVersionRow>> {
    let sql = format!("{SELECT_VERSION_SQL} ORDER BY v.version_number DESC, v.id DESC");
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql)).fetch_all(&mut **tx).await?;
    rows.iter().map(version_from_row).collect()
}

/// Ends any currently active opening balance version as `superseded` and
/// appends the next numbered immutable version linked via `supersedes_id`.
pub async fn record_version(
    tx: &mut Tx,
    company_id: Uuid,
    input: NewOpeningBalanceVersion<'_>,
    now: DateTime<Utc>,
) -> anyhow::Result<OpeningBalanceVersionRow> {
    let prior = sqlx::query(
        "SELECT id, version_number
         FROM opening_balance_versions
         ORDER BY version_number DESC
         LIMIT 1
         FOR UPDATE",
    )
    .fetch_optional(&mut **tx)
    .await?;

    let (supersedes_id, next_number) = match prior {
        Some(row) => {
            let pid: Uuid = row.get("id");
            let num: i32 = row.get("version_number");
            (Some(pid), num + 1)
        }
        None => (None, 1),
    };

    sqlx::query(
        "UPDATE opening_balance_versions
         SET lifecycle_status = 'superseded',
             ended_at = $1,
             ended_by = $2,
             end_reason = $3
         WHERE lifecycle_status = 'active'",
    )
    .bind(now)
    .bind(input.created_by)
    .bind(END_REASON_REPLACED)
    .execute(&mut **tx)
    .await?;

    let id = new_id();
    sqlx::query(
        "INSERT INTO opening_balance_versions (
             id, company_id, version_number, ledger_start_date,
             journal_entry_reference_id, source, lifecycle_status,
             created_by, supersedes_id, snapshot, evidence, created_at
         ) VALUES ($1, $2, $3, $4, $5, $6, 'active', $7, $8, $9, $10, $11)",
    )
    .bind(id)
    .bind(company_id)
    .bind(next_number)
    .bind(input.ledger_start_date)
    .bind(input.journal_entry_reference_id)
    .bind(input.source.as_str())
    .bind(input.created_by)
    .bind(supersedes_id)
    .bind(input.snapshot)
    .bind(input.evidence)
    .bind(now)
    .execute(&mut **tx)
    .await?;

    get_version(tx, id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("newly recorded opening_balance_version {id} vanished"))
}
