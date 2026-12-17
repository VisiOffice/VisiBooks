//! Postgres storage for bank reconciliations (`reconciliations`) and cleared
//! journal line items (`reconciliation_items`).
//!
//! Every query runs inside a company-scoped [`Tx`] (forced RLS). Queries are
//! runtime `sqlx::query` calls with explicit binds.

use chrono::{DateTime, NaiveDate, Utc};
use serde::Serialize;
use serde_json::Value;
use sqlx::Row;
use sqlx::postgres::PgRow;
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::account::{AccountSubType, AccountType, NormalBalance};
use visibooks_domain::bank_transaction::TransactionStatus;
use visibooks_domain::ledger::{EntryStatus, EntryType, Side};
use visibooks_domain::reconciliation::{
    InvalidationReason, ReconciliationItemLifecycle, ReconciliationSourceKind, ReconciliationStatus, StaleReason,
};

use crate::events::ActorKind;
use crate::{Tx, new_id};

const RECON_COLUMNS: &str = "id, company_id, account_id, period_id, start_date, end_date, \
    ending_balance_cents, status, source_kind, stale_reason, invalidation_reasons, \
    snapshot_at, snapshot_balance_cents, statement_document_id, completed_at, \
    completed_by, created_at, updated_at";

const ITEM_COLUMNS: &str = "id, company_id, reconciliation_id, journal_line_id, \
    journal_line_reference_id, journal_line_snapshot, cleared_on, lifecycle_status, \
    created_by_kind, created_by_id, ended_by_kind, ended_by_id, ended_at, end_reason, \
    mutation_decision_id, evidence, created_at, updated_at";

#[derive(Debug, Clone, Serialize)]
pub struct Reconciliation {
    pub id: Uuid,
    pub company_id: Uuid,
    pub account_id: Uuid,
    pub period_id: Uuid,
    pub start_date: NaiveDate,
    pub end_date: NaiveDate,
    pub ending_balance_cents: Cents,
    pub status: ReconciliationStatus,
    pub source_kind: ReconciliationSourceKind,
    pub stale_reason: Option<StaleReason>,
    pub invalidation_reasons: Vec<InvalidationReason>,
    pub snapshot_at: Option<DateTime<Utc>>,
    pub snapshot_balance_cents: Option<Cents>,
    pub statement_document_id: Option<Uuid>,
    pub completed_at: Option<DateTime<Utc>>,
    pub completed_by: Option<Uuid>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ReconciliationItem {
    pub id: Uuid,
    pub company_id: Uuid,
    pub reconciliation_id: Uuid,
    pub journal_line_id: Option<Uuid>,
    pub journal_line_reference_id: Option<Uuid>,
    pub journal_line_snapshot: Value,
    pub cleared_on: Option<NaiveDate>,
    pub lifecycle_status: ReconciliationItemLifecycle,
    pub created_by_kind: Option<ActorKind>,
    pub created_by_id: Option<Uuid>,
    pub ended_by_kind: Option<ActorKind>,
    pub ended_by_id: Option<Uuid>,
    pub ended_at: Option<DateTime<Utc>>,
    pub end_reason: Option<String>,
    pub mutation_decision_id: Option<Uuid>,
    pub evidence: Value,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ReconciliationLineRow {
    pub id: Uuid,
    pub journal_entry_id: Uuid,
    pub account_id: Uuid,
    pub entry_date: NaiveDate,
    pub memo: Option<String>,
    pub side: Side,
    pub amount_cents: Cents,
    pub debit_cents: Cents,
    pub credit_cents: Cents,
    pub entry_status: EntryStatus,
    pub entry_type: EntryType,
    pub position: i32,
}

#[derive(Debug, Clone, Serialize)]
pub struct PendingFeedTransactionRow {
    pub id: Uuid,
    pub connection_id: Uuid,
    pub feed_account_id: Uuid,
    pub feed_account_name: Option<String>,
    pub external_id: String,
    pub posted_on: NaiveDate,
    pub description: Option<String>,
    pub amount_cents: Cents,
    pub currency: String,
    pub status: TransactionStatus,
}

#[derive(Debug, Clone)]
pub struct ActiveItemOwner {
    pub item_id: Uuid,
    pub reconciliation_id: Uuid,
    pub reconciliation_status: ReconciliationStatus,
    pub reconciliation_end_date: NaiveDate,
}

#[derive(Debug, Clone, Serialize)]
pub struct AccountReconciliationStatusRow {
    pub account_id: Uuid,
    pub account_number: String,
    pub account_name: String,
    pub account_type: AccountType,
    pub sub_type: Option<AccountSubType>,
    pub normal_balance: NormalBalance,
    pub has_feed_account: bool,
    pub book_balance_cents: Cents,
    pub last_reconciled_through: Option<NaiveDate>,
    pub last_statement_balance_cents: Option<Cents>,
    pub pending_transaction_count: i64,
    pub active_draft_id: Option<Uuid>,
    pub invalidated_count: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct AffectedReconciliationSummary {
    pub id: Uuid,
    pub account_id: Uuid,
    pub account_number: String,
    pub account_name: String,
    pub period_id: Uuid,
    pub end_date: NaiveDate,
    pub ending_balance_cents: Cents,
    pub stale_reason: Option<StaleReason>,
    pub invalidation_reasons: Vec<InvalidationReason>,
}

#[derive(Debug, Clone, Serialize)]
pub struct UnreconciledAccountSummary {
    pub id: Uuid,
    pub number: String,
    pub name: String,
    pub uncleared_line_count: i64,
}

#[derive(Debug, thiserror::Error)]
pub enum WriteError {
    #[error("a non-voided reconciliation already exists for this account and period")]
    DuplicateForAccountPeriod,
    #[error("journal line is already cleared by another active reconciliation item")]
    LineAlreadyClaimed,
    #[error(transparent)]
    Db(#[from] sqlx::Error),
}

fn map_write_error(err: sqlx::Error) -> WriteError {
    if let sqlx::Error::Database(ref db_err) = err
        && db_err.code().as_deref() == Some("23505")
    {
        match db_err.constraint() {
            Some("reconciliations_one_non_voided_per_account_period") => {
                return WriteError::DuplicateForAccountPeriod;
            }
            Some("reconciliation_items_one_active_per_line") => {
                return WriteError::LineAlreadyClaimed;
            }
            _ => {}
        }
    }
    WriteError::Db(err)
}

fn decode_actor_kind(raw: Option<String>) -> anyhow::Result<Option<ActorKind>> {
    match raw {
        None => Ok(None),
        Some(s) => match s.as_str() {
            "person" => Ok(Some(ActorKind::Person)),
            "agent" => Ok(Some(ActorKind::Agent)),
            "system" => Ok(Some(ActorKind::System)),
            other => anyhow::bail!("unknown actor_kind `{other}`"),
        },
    }
}

fn encode_actor_kind(kind: Option<ActorKind>) -> Option<&'static str> {
    kind.map(|k| match k {
        ActorKind::Person => "person",
        ActorKind::Agent => "agent",
        ActorKind::System => "system",
    })
}

fn row_to_reconciliation(row: &PgRow) -> anyhow::Result<Reconciliation> {
    let status_raw: String = row.try_get("status")?;
    let status = ReconciliationStatus::parse(&status_raw)
        .ok_or_else(|| anyhow::anyhow!("invalid reconciliation status `{status_raw}`"))?;

    let source_raw: String = row.try_get("source_kind")?;
    let source_kind = ReconciliationSourceKind::parse(&source_raw)
        .ok_or_else(|| anyhow::anyhow!("invalid reconciliation source_kind `{source_raw}`"))?;

    let stale_raw: Option<String> = row.try_get("stale_reason")?;
    let stale_reason = match stale_raw {
        None => None,
        Some(s) => Some(StaleReason::parse(&s).ok_or_else(|| anyhow::anyhow!("invalid stale_reason `{s}`"))?),
    };

    let reasons_val: Value = row.try_get("invalidation_reasons")?;
    let invalidation_reasons: Vec<InvalidationReason> = serde_json::from_value(reasons_val)?;

    let ending: i64 = row.try_get("ending_balance_cents")?;
    let snap: Option<i64> = row.try_get("snapshot_balance_cents")?;

    Ok(Reconciliation {
        id: row.try_get("id")?,
        company_id: row.try_get("company_id")?,
        account_id: row.try_get("account_id")?,
        period_id: row.try_get("period_id")?,
        start_date: row.try_get("start_date")?,
        end_date: row.try_get("end_date")?,
        ending_balance_cents: Cents(ending),
        status,
        source_kind,
        stale_reason,
        invalidation_reasons,
        snapshot_at: row.try_get("snapshot_at")?,
        snapshot_balance_cents: snap.map(Cents),
        statement_document_id: row.try_get("statement_document_id")?,
        completed_at: row.try_get("completed_at")?,
        completed_by: row.try_get("completed_by")?,
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
    })
}

fn row_to_item(row: &PgRow) -> anyhow::Result<ReconciliationItem> {
    let lifecycle_raw: String = row.try_get("lifecycle_status")?;
    let lifecycle_status = ReconciliationItemLifecycle::parse(&lifecycle_raw)
        .ok_or_else(|| anyhow::anyhow!("invalid reconciliation item lifecycle `{lifecycle_raw}`"))?;

    Ok(ReconciliationItem {
        id: row.try_get("id")?,
        company_id: row.try_get("company_id")?,
        reconciliation_id: row.try_get("reconciliation_id")?,
        journal_line_id: row.try_get("journal_line_id")?,
        journal_line_reference_id: row.try_get("journal_line_reference_id")?,
        journal_line_snapshot: row.try_get("journal_line_snapshot")?,
        cleared_on: row.try_get("cleared_on")?,
        lifecycle_status,
        created_by_kind: decode_actor_kind(row.try_get("created_by_kind")?)?,
        created_by_id: row.try_get("created_by_id")?,
        ended_by_kind: decode_actor_kind(row.try_get("ended_by_kind")?)?,
        ended_by_id: row.try_get("ended_by_id")?,
        ended_at: row.try_get("ended_at")?,
        end_reason: row.try_get("end_reason")?,
        mutation_decision_id: row.try_get("mutation_decision_id")?,
        evidence: row.try_get("evidence")?,
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
    })
}

fn row_to_line(row: &PgRow) -> anyhow::Result<ReconciliationLineRow> {
    let side_raw: String = row.try_get("side")?;
    let side = Side::parse(&side_raw).ok_or_else(|| anyhow::anyhow!("invalid side `{side_raw}`"))?;
    let amount: i64 = row.try_get("amount_cents")?;
    let (debit_cents, credit_cents) = match side {
        Side::Debit => (Cents(amount), Cents::ZERO),
        Side::Credit => (Cents::ZERO, Cents(amount)),
    };
    let status_raw: String = row.try_get("entry_status")?;
    let entry_status =
        EntryStatus::parse(&status_raw).ok_or_else(|| anyhow::anyhow!("invalid entry_status `{status_raw}`"))?;
    let type_raw: String = row.try_get("entry_type")?;
    let entry_type = EntryType::parse(&type_raw).ok_or_else(|| anyhow::anyhow!("invalid entry_type `{type_raw}`"))?;
    let line_memo: Option<String> = row.try_get("line_memo")?;
    let entry_memo: Option<String> = row.try_get("entry_memo")?;
    let memo = line_memo
        .filter(|s| !s.trim().is_empty())
        .or_else(|| entry_memo.filter(|s| !s.trim().is_empty()));

    Ok(ReconciliationLineRow {
        id: row.try_get("id")?,
        journal_entry_id: row.try_get("journal_entry_id")?,
        account_id: row.try_get("account_id")?,
        entry_date: row.try_get("entry_date")?,
        memo,
        side,
        amount_cents: Cents(amount),
        debit_cents,
        credit_cents,
        entry_status,
        entry_type,
        position: row.try_get("position")?,
    })
}

pub async fn get(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<Reconciliation>> {
    let sql = format!("SELECT {RECON_COLUMNS} FROM reconciliations WHERE id = $1");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(row_to_reconciliation).transpose()
}

pub async fn get_for_update(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<Reconciliation>> {
    let sql = format!("SELECT {RECON_COLUMNS} FROM reconciliations WHERE id = $1 FOR UPDATE");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(row_to_reconciliation).transpose()
}

pub async fn list(
    tx: &mut Tx,
    account_id: Option<Uuid>,
    period_id: Option<Uuid>,
    status: Option<ReconciliationStatus>,
) -> anyhow::Result<Vec<Reconciliation>> {
    let sql = format!(
        "SELECT {RECON_COLUMNS} FROM reconciliations
         WHERE ($1::uuid IS NULL OR account_id = $1)
           AND ($2::uuid IS NULL OR period_id = $2)
           AND ($3::text IS NULL OR status = $3)
         ORDER BY created_at DESC, id DESC"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(account_id)
        .bind(period_id)
        .bind(status.map(ReconciliationStatus::as_str))
        .fetch_all(&mut **tx)
        .await?;
    rows.iter().map(row_to_reconciliation).collect()
}

pub async fn find_non_voided_in_period(
    tx: &mut Tx,
    account_id: Uuid,
    period_id: Uuid,
) -> anyhow::Result<Option<Reconciliation>> {
    let sql = format!(
        "SELECT {RECON_COLUMNS} FROM reconciliations
         WHERE account_id = $1 AND period_id = $2 AND status <> 'voided'
         LIMIT 1"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(account_id)
        .bind(period_id)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(row_to_reconciliation).transpose()
}

pub async fn find_draft_by_end_date(
    tx: &mut Tx,
    account_id: Uuid,
    end_date: NaiveDate,
) -> anyhow::Result<Option<Reconciliation>> {
    let sql = format!(
        "SELECT {RECON_COLUMNS} FROM reconciliations
         WHERE account_id = $1 AND end_date = $2 AND status = 'draft'
         ORDER BY created_at DESC, id DESC
         LIMIT 1"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(account_id)
        .bind(end_date)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(row_to_reconciliation).transpose()
}

/// Most recent prior completed or invalidated reconciliation for `account_id`
/// strictly before `before_end_date`.
pub async fn find_prior_anchor(
    tx: &mut Tx,
    account_id: Uuid,
    before_end_date: NaiveDate,
    exclude_id: Option<Uuid>,
) -> anyhow::Result<Option<Reconciliation>> {
    let sql = format!(
        "SELECT {RECON_COLUMNS} FROM reconciliations
         WHERE account_id = $1
           AND status IN ('completed', 'invalidated')
           AND end_date < $2
           AND ($3::uuid IS NULL OR id <> $3)
         ORDER BY end_date DESC, id DESC
         LIMIT 1"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(account_id)
        .bind(before_end_date)
        .bind(exclude_id)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(row_to_reconciliation).transpose()
}

/// Whether any completed or invalidated reconciliation exists for `account_id`
/// other than `exclude_id`.
pub async fn has_any_prior_anchor(tx: &mut Tx, account_id: Uuid, exclude_id: Option<Uuid>) -> anyhow::Result<bool> {
    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS (
             SELECT 1 FROM reconciliations
             WHERE account_id = $1
               AND status IN ('completed', 'invalidated')
               AND ($2::uuid IS NULL OR id <> $2)
         )",
    )
    .bind(account_id)
    .bind(exclude_id)
    .fetch_one(&mut **tx)
    .await?;
    Ok(exists)
}

/// Most recent completed or invalidated reconciliation with `end_date >= target_end_date`.
pub async fn find_blocking_later_or_same(
    tx: &mut Tx,
    account_id: Uuid,
    target_end_date: NaiveDate,
) -> anyhow::Result<Option<Reconciliation>> {
    let sql = format!(
        "SELECT {RECON_COLUMNS} FROM reconciliations
         WHERE account_id = $1
           AND status IN ('completed', 'invalidated')
           AND end_date >= $2
         ORDER BY end_date DESC, id DESC
         LIMIT 1"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(account_id)
        .bind(target_end_date)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(row_to_reconciliation).transpose()
}

/// Whether any completed or invalidated reconciliation exists for `account_id`
/// with `end_date > after_end_date`.
pub async fn later_anchor_exists(tx: &mut Tx, account_id: Uuid, after_end_date: NaiveDate) -> anyhow::Result<bool> {
    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS (
             SELECT 1 FROM reconciliations
             WHERE account_id = $1
               AND status IN ('completed', 'invalidated')
               AND end_date > $2
         )",
    )
    .bind(account_id)
    .bind(after_end_date)
    .fetch_one(&mut **tx)
    .await?;
    Ok(exists)
}

pub struct NewReconciliation {
    pub account_id: Uuid,
    pub period_id: Uuid,
    pub start_date: NaiveDate,
    pub end_date: NaiveDate,
    pub ending_balance_cents: Cents,
    pub source_kind: ReconciliationSourceKind,
    pub snapshot_at: Option<DateTime<Utc>>,
    pub snapshot_balance_cents: Option<Cents>,
}

pub async fn create(
    tx: &mut Tx,
    company_id: Uuid,
    input: NewReconciliation,
    now: DateTime<Utc>,
) -> Result<Reconciliation, WriteError> {
    let id = new_id();
    let sql = format!(
        "INSERT INTO reconciliations (
             id, company_id, account_id, period_id, start_date, end_date,
             ending_balance_cents, status, source_kind, stale_reason,
             invalidation_reasons, snapshot_at, snapshot_balance_cents,
             statement_document_id, completed_at, completed_by, created_at, updated_at
         ) VALUES (
             $1, $2, $3, $4, $5, $6,
             $7, 'draft', $8, NULL,
             '[]'::jsonb, $9, $10,
             NULL, NULL, NULL, $11, $11
         )
         RETURNING {RECON_COLUMNS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(company_id)
        .bind(input.account_id)
        .bind(input.period_id)
        .bind(input.start_date)
        .bind(input.end_date)
        .bind(input.ending_balance_cents.0)
        .bind(input.source_kind.as_str())
        .bind(input.snapshot_at)
        .bind(input.snapshot_balance_cents.map(|c| c.0))
        .bind(now)
        .fetch_one(&mut **tx)
        .await
        .map_err(map_write_error)?;
    row_to_reconciliation(&row).map_err(|e| WriteError::Db(sqlx::Error::Protocol(e.to_string())))
}

pub struct UpdateReconciliation {
    pub start_date: NaiveDate,
    pub end_date: NaiveDate,
    pub ending_balance_cents: Cents,
    pub source_kind: ReconciliationSourceKind,
    pub snapshot_at: Option<DateTime<Utc>>,
    pub snapshot_balance_cents: Option<Cents>,
}

pub async fn update_draft(
    tx: &mut Tx,
    id: Uuid,
    input: UpdateReconciliation,
    now: DateTime<Utc>,
) -> Result<Option<Reconciliation>, WriteError> {
    let sql = format!(
        "UPDATE reconciliations
         SET start_date = $2,
             end_date = $3,
             ending_balance_cents = $4,
             source_kind = $5,
             snapshot_at = $6,
             snapshot_balance_cents = $7,
             updated_at = $8
         WHERE id = $1
         RETURNING {RECON_COLUMNS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(input.start_date)
        .bind(input.end_date)
        .bind(input.ending_balance_cents.0)
        .bind(input.source_kind.as_str())
        .bind(input.snapshot_at)
        .bind(input.snapshot_balance_cents.map(|c| c.0))
        .bind(now)
        .fetch_optional(&mut **tx)
        .await
        .map_err(map_write_error)?;
    row.as_ref()
        .map(row_to_reconciliation)
        .transpose()
        .map_err(|e| WriteError::Db(sqlx::Error::Protocol(e.to_string())))
}

pub async fn mark_completed(
    tx: &mut Tx,
    id: Uuid,
    completed_by: Option<Uuid>,
    now: DateTime<Utc>,
) -> anyhow::Result<Option<Reconciliation>> {
    let sql = format!(
        "UPDATE reconciliations
         SET status = 'completed',
             completed_at = $2,
             completed_by = $3,
             stale_reason = NULL,
             invalidation_reasons = '[]'::jsonb,
             updated_at = $2
         WHERE id = $1
         RETURNING {RECON_COLUMNS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(now)
        .bind(completed_by)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(row_to_reconciliation).transpose()
}

pub async fn mark_voided(tx: &mut Tx, id: Uuid, now: DateTime<Utc>) -> anyhow::Result<Option<Reconciliation>> {
    let sql = format!(
        "UPDATE reconciliations
         SET status = 'voided',
             completed_at = NULL,
             completed_by = NULL,
             stale_reason = NULL,
             invalidation_reasons = '[]'::jsonb,
             updated_at = $2
         WHERE id = $1
         RETURNING {RECON_COLUMNS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(row_to_reconciliation).transpose()
}

pub async fn mark_restarted(tx: &mut Tx, id: Uuid, now: DateTime<Utc>) -> Result<Option<Reconciliation>, WriteError> {
    let sql = format!(
        "UPDATE reconciliations
         SET status = 'draft',
             completed_at = NULL,
             completed_by = NULL,
             snapshot_at = NULL,
             snapshot_balance_cents = NULL,
             stale_reason = NULL,
             invalidation_reasons = '[]'::jsonb,
             updated_at = $2
         WHERE id = $1
         RETURNING {RECON_COLUMNS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await
        .map_err(map_write_error)?;
    row.as_ref()
        .map(row_to_reconciliation)
        .transpose()
        .map_err(|e| WriteError::Db(sqlx::Error::Protocol(e.to_string())))
}

pub async fn mark_invalidated(
    tx: &mut Tx,
    id: Uuid,
    stale_reason: StaleReason,
    reasons: &[InvalidationReason],
    now: DateTime<Utc>,
) -> anyhow::Result<Option<Reconciliation>> {
    let reasons_json = serde_json::to_value(reasons)?;
    let sql = format!(
        "UPDATE reconciliations
         SET status = 'invalidated',
             stale_reason = $2,
             invalidation_reasons = $3,
             updated_at = $4
         WHERE id = $1
         RETURNING {RECON_COLUMNS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(stale_reason.as_str())
        .bind(reasons_json)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(row_to_reconciliation).transpose()
}

pub async fn delete(tx: &mut Tx, id: Uuid) -> anyhow::Result<bool> {
    let res = sqlx::query("DELETE FROM reconciliations WHERE id = $1")
        .bind(id)
        .execute(&mut **tx)
        .await?;
    Ok(res.rows_affected() > 0)
}

pub async fn list_active_items(tx: &mut Tx, reconciliation_id: Uuid) -> anyhow::Result<Vec<ReconciliationItem>> {
    let sql = format!(
        "SELECT {ITEM_COLUMNS} FROM reconciliation_items
         WHERE reconciliation_id = $1 AND lifecycle_status = 'active'
         ORDER BY created_at ASC, id ASC"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(reconciliation_id)
        .fetch_all(&mut **tx)
        .await?;
    rows.iter().map(row_to_item).collect()
}

pub async fn list_item_history(tx: &mut Tx, reconciliation_id: Uuid) -> anyhow::Result<Vec<ReconciliationItem>> {
    let sql = format!(
        "SELECT {ITEM_COLUMNS} FROM reconciliation_items
         WHERE reconciliation_id = $1 AND lifecycle_status <> 'active'
         ORDER BY ended_at DESC NULLS LAST, id DESC"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(reconciliation_id)
        .fetch_all(&mut **tx)
        .await?;
    rows.iter().map(row_to_item).collect()
}

pub async fn has_any_items(tx: &mut Tx, reconciliation_id: Uuid) -> anyhow::Result<bool> {
    let exists: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM reconciliation_items WHERE reconciliation_id = $1)")
            .bind(reconciliation_id)
            .fetch_one(&mut **tx)
            .await?;
    Ok(exists)
}

pub async fn find_active_item_for_line_in_recon(
    tx: &mut Tx,
    reconciliation_id: Uuid,
    journal_line_id: Uuid,
) -> anyhow::Result<Option<ReconciliationItem>> {
    let sql = format!(
        "SELECT {ITEM_COLUMNS} FROM reconciliation_items
         WHERE reconciliation_id = $1 AND journal_line_id = $2 AND lifecycle_status = 'active'
         LIMIT 1
         FOR UPDATE"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(reconciliation_id)
        .bind(journal_line_id)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(row_to_item).transpose()
}

pub async fn find_active_item_owner(tx: &mut Tx, journal_line_id: Uuid) -> anyhow::Result<Option<ActiveItemOwner>> {
    let row = sqlx::query(
        "SELECT ri.id AS item_id,
                r.id AS reconciliation_id,
                r.status AS reconciliation_status,
                r.end_date AS reconciliation_end_date
         FROM reconciliation_items ri
         JOIN reconciliations r ON r.id = ri.reconciliation_id
         WHERE ri.journal_line_id = $1 AND ri.lifecycle_status = 'active'
         LIMIT 1
         FOR UPDATE OF ri",
    )
    .bind(journal_line_id)
    .fetch_optional(&mut **tx)
    .await?;

    let Some(row) = row else {
        return Ok(None);
    };
    let status_raw: String = row.try_get("reconciliation_status")?;
    let status = ReconciliationStatus::parse(&status_raw)
        .ok_or_else(|| anyhow::anyhow!("invalid reconciliation status `{status_raw}`"))?;
    Ok(Some(ActiveItemOwner {
        item_id: row.try_get("item_id")?,
        reconciliation_id: row.try_get("reconciliation_id")?,
        reconciliation_status: status,
        reconciliation_end_date: row.try_get("reconciliation_end_date")?,
    }))
}

pub struct NewReconciliationItem<'a> {
    pub reconciliation_id: Uuid,
    pub journal_line_id: Uuid,
    pub journal_line_snapshot: &'a Value,
    pub cleared_on: Option<NaiveDate>,
    pub created_by_kind: Option<ActorKind>,
    pub created_by_id: Option<Uuid>,
    pub mutation_decision_id: Option<Uuid>,
    pub evidence: &'a Value,
}

pub async fn insert_item(
    tx: &mut Tx,
    company_id: Uuid,
    input: NewReconciliationItem<'_>,
    now: DateTime<Utc>,
) -> Result<ReconciliationItem, WriteError> {
    let id = new_id();
    let sql = format!(
        "INSERT INTO reconciliation_items (
             id, company_id, reconciliation_id, journal_line_id,
             journal_line_reference_id, journal_line_snapshot, cleared_on,
             lifecycle_status, created_by_kind, created_by_id,
             ended_by_kind, ended_by_id, ended_at, end_reason,
             mutation_decision_id, evidence, created_at, updated_at
         ) VALUES (
             $1, $2, $3, $4,
             $4, $5, $6,
             'active', $7, $8,
             NULL, NULL, NULL, NULL,
             $9, $10, $11, $11
         )
         RETURNING {ITEM_COLUMNS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(company_id)
        .bind(input.reconciliation_id)
        .bind(input.journal_line_id)
        .bind(input.journal_line_snapshot)
        .bind(input.cleared_on)
        .bind(encode_actor_kind(input.created_by_kind))
        .bind(input.created_by_id)
        .bind(input.mutation_decision_id)
        .bind(input.evidence)
        .bind(now)
        .fetch_one(&mut **tx)
        .await
        .map_err(map_write_error)?;
    row_to_item(&row).map_err(|e| WriteError::Db(sqlx::Error::Protocol(e.to_string())))
}

#[allow(clippy::too_many_arguments)]
pub async fn end_item(
    tx: &mut Tx,
    item_id: Uuid,
    lifecycle_status: ReconciliationItemLifecycle,
    ended_by_kind: Option<ActorKind>,
    ended_by_id: Option<Uuid>,
    end_reason: &str,
    detach_line: bool,
    now: DateTime<Utc>,
) -> anyhow::Result<Option<ReconciliationItem>> {
    let sql = if detach_line {
        format!(
            "UPDATE reconciliation_items
             SET lifecycle_status = $2,
                 journal_line_id = NULL,
                 ended_by_kind = $3,
                 ended_by_id = $4,
                 ended_at = $5,
                 end_reason = $6,
                 updated_at = $5
             WHERE id = $1 AND lifecycle_status = 'active'
             RETURNING {ITEM_COLUMNS}"
        )
    } else {
        format!(
            "UPDATE reconciliation_items
             SET lifecycle_status = $2,
                 ended_by_kind = $3,
                 ended_by_id = $4,
                 ended_at = $5,
                 end_reason = $6,
                 updated_at = $5
             WHERE id = $1 AND lifecycle_status = 'active'
             RETURNING {ITEM_COLUMNS}"
        )
    };
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(item_id)
        .bind(lifecycle_status.as_str())
        .bind(encode_actor_kind(ended_by_kind))
        .bind(ended_by_id)
        .bind(now)
        .bind(end_reason)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(row_to_item).transpose()
}

pub async fn void_all_active_items(
    tx: &mut Tx,
    reconciliation_id: Uuid,
    ended_by_kind: Option<ActorKind>,
    ended_by_id: Option<Uuid>,
    end_reason: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<u64> {
    let res = sqlx::query(
        "UPDATE reconciliation_items
         SET lifecycle_status = 'voided',
             ended_by_kind = $2,
             ended_by_id = $3,
             ended_at = $4,
             end_reason = $5,
             updated_at = $4
         WHERE reconciliation_id = $1 AND lifecycle_status = 'active'",
    )
    .bind(reconciliation_id)
    .bind(encode_actor_kind(ended_by_kind))
    .bind(ended_by_id)
    .bind(now)
    .bind(end_reason)
    .execute(&mut **tx)
    .await?;
    Ok(res.rows_affected())
}

pub async fn get_line_for_reconciliation(
    tx: &mut Tx,
    journal_line_id: Uuid,
) -> anyhow::Result<Option<ReconciliationLineRow>> {
    let row = sqlx::query(
        "SELECT jl.id,
                jl.journal_entry_id,
                jl.account_id,
                je.entry_date,
                jl.memo AS line_memo,
                je.memo AS entry_memo,
                jl.side,
                jl.amount_cents,
                je.status AS entry_status,
                je.entry_type,
                jl.position
         FROM journal_lines jl
         JOIN journal_entries je ON je.id = jl.journal_entry_id
         WHERE jl.id = $1",
    )
    .bind(journal_line_id)
    .fetch_optional(&mut **tx)
    .await?;
    row.as_ref().map(row_to_line).transpose()
}

/// Active cleared lines on `reconciliation_id` belonging to posted, non-reversing entries.
pub async fn list_cleared_lines(tx: &mut Tx, reconciliation_id: Uuid) -> anyhow::Result<Vec<ReconciliationLineRow>> {
    let rows = sqlx::query(
        "SELECT jl.id,
                jl.journal_entry_id,
                jl.account_id,
                je.entry_date,
                jl.memo AS line_memo,
                je.memo AS entry_memo,
                jl.side,
                jl.amount_cents,
                je.status AS entry_status,
                je.entry_type,
                jl.position
         FROM reconciliation_items ri
         JOIN journal_lines jl ON jl.id = ri.journal_line_id
         JOIN journal_entries je ON je.id = jl.journal_entry_id
         WHERE ri.reconciliation_id = $1
           AND ri.lifecycle_status = 'active'
           AND je.status = 'posted'
           AND je.entry_type <> 'reversing'
         ORDER BY je.entry_date ASC, jl.id ASC",
    )
    .bind(reconciliation_id)
    .fetch_all(&mut **tx)
    .await?;
    rows.iter().map(row_to_line).collect()
}

/// Candidate posted non-reversing lines on `account_id` dated on or before
/// `end_date` that are NOT already cleared by another completed/invalidated
/// reconciliation. When `exclude_current_cleared` is true, lines already
/// actively cleared on `current_reconciliation_id` are also excluded.
pub async fn list_candidate_lines(
    tx: &mut Tx,
    account_id: Uuid,
    end_date: NaiveDate,
    current_reconciliation_id: Option<Uuid>,
    exclude_current_cleared: bool,
) -> anyhow::Result<Vec<ReconciliationLineRow>> {
    let rows = sqlx::query(
        "SELECT jl.id,
                jl.journal_entry_id,
                jl.account_id,
                je.entry_date,
                jl.memo AS line_memo,
                je.memo AS entry_memo,
                jl.side,
                jl.amount_cents,
                je.status AS entry_status,
                je.entry_type,
                jl.position
         FROM journal_lines jl
         JOIN journal_entries je ON je.id = jl.journal_entry_id
         WHERE jl.account_id = $1
           AND je.status = 'posted'
           AND je.entry_type <> 'reversing'
           AND je.entry_date <= $2
           AND NOT EXISTS (
               SELECT 1
               FROM reconciliation_items ri
               JOIN reconciliations r ON r.id = ri.reconciliation_id
               WHERE ri.journal_line_id = jl.id
                 AND ri.lifecycle_status = 'active'
                 AND (
                     (r.status IN ('completed', 'invalidated') AND ($3::uuid IS NULL OR r.id <> $3))
                     OR ($4::boolean AND $3::uuid IS NOT NULL AND r.id = $3)
                 )
           )
         ORDER BY je.entry_date ASC, jl.id ASC",
    )
    .bind(account_id)
    .bind(end_date)
    .bind(current_reconciliation_id)
    .bind(exclude_current_cleared)
    .fetch_all(&mut **tx)
    .await?;
    rows.iter().map(row_to_line).collect()
}

/// Counts posted non-reversing lines on `account_id` inside the coverage window
/// `[coverage_start_date, end_date]` (unbounded below when `coverage_start_date` is `None`).
pub async fn count_lines_in_coverage(
    tx: &mut Tx,
    account_id: Uuid,
    coverage_start_date: Option<NaiveDate>,
    end_date: NaiveDate,
) -> anyhow::Result<i64> {
    let count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*)
         FROM journal_lines jl
         JOIN journal_entries je ON je.id = jl.journal_entry_id
         WHERE jl.account_id = $1
           AND je.status = 'posted'
           AND je.entry_type <> 'reversing'
           AND je.entry_date <= $2
           AND ($3::date IS NULL OR je.entry_date >= $3)",
    )
    .bind(account_id)
    .bind(end_date)
    .bind(coverage_start_date)
    .fetch_one(&mut **tx)
    .await?;
    Ok(count)
}

/// Counts posted lines on `account_id` dated in `[start_date, end_date]` that
/// were already cleared in another completed/invalidated reconciliation.
pub async fn count_lines_cleared_in_prior(
    tx: &mut Tx,
    account_id: Uuid,
    exclude_reconciliation_id: Uuid,
    start_date: NaiveDate,
    end_date: NaiveDate,
) -> anyhow::Result<i64> {
    let count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*)
         FROM reconciliation_items ri
         JOIN reconciliations r ON r.id = ri.reconciliation_id
         JOIN journal_lines jl ON jl.id = ri.journal_line_id
         JOIN journal_entries je ON je.id = jl.journal_entry_id
         WHERE r.account_id = $1
           AND r.status IN ('completed', 'invalidated')
           AND r.id <> $2
           AND ri.lifecycle_status = 'active'
           AND je.entry_date BETWEEN $3 AND $4",
    )
    .bind(account_id)
    .bind(exclude_reconciliation_id)
    .bind(start_date)
    .bind(end_date)
    .fetch_one(&mut **tx)
    .await?;
    Ok(count)
}

/// Counts pending imported feed transactions mapped to `account_id` dated on or
/// before `through_date`.
pub async fn count_pending_feed_transactions(
    tx: &mut Tx,
    account_id: Uuid,
    through_date: NaiveDate,
) -> anyhow::Result<i64> {
    let count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*)
         FROM imported_transactions it
         JOIN feed_accounts fa ON fa.id = it.feed_account_id
         WHERE fa.account_id = $1
           AND it.status = 'pending'
           AND it.posted_on <= $2",
    )
    .bind(account_id)
    .bind(through_date)
    .fetch_one(&mut **tx)
    .await?;
    Ok(count)
}

/// Lists pending imported feed transactions mapped to `account_id` dated on or
/// before `through_date`, newest first.
pub async fn list_pending_feed_transactions(
    tx: &mut Tx,
    account_id: Uuid,
    through_date: NaiveDate,
) -> anyhow::Result<Vec<PendingFeedTransactionRow>> {
    let rows = sqlx::query(
        "SELECT it.id,
                it.connection_id,
                it.feed_account_id,
                fa.name AS feed_account_name,
                it.external_id,
                it.posted_on,
                it.description,
                it.amount_cents,
                it.currency,
                it.status
         FROM imported_transactions it
         JOIN feed_accounts fa ON fa.id = it.feed_account_id
         WHERE fa.account_id = $1
           AND it.status = 'pending'
           AND it.posted_on <= $2
         ORDER BY it.posted_on DESC, it.id DESC",
    )
    .bind(account_id)
    .bind(through_date)
    .fetch_all(&mut **tx)
    .await?;

    rows.iter()
        .map(|row| {
            let status_raw: String = row.try_get("status")?;
            let status = TransactionStatus::parse(&status_raw)
                .ok_or_else(|| anyhow::anyhow!("invalid transaction status `{status_raw}`"))?;
            let amount: i64 = row.try_get("amount_cents")?;
            Ok(PendingFeedTransactionRow {
                id: row.try_get("id")?,
                connection_id: row.try_get("connection_id")?,
                feed_account_id: row.try_get("feed_account_id")?,
                feed_account_name: row.try_get("feed_account_name")?,
                external_id: row.try_get("external_id")?,
                posted_on: row.try_get("posted_on")?,
                description: row.try_get("description")?,
                amount_cents: Cents(amount),
                currency: row.try_get("currency")?,
                status,
            })
        })
        .collect()
}

pub async fn account_has_feed(tx: &mut Tx, account_id: Uuid) -> anyhow::Result<bool> {
    let exists: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM feed_accounts WHERE account_id = $1)")
        .bind(account_id)
        .fetch_one(&mut **tx)
        .await?;
    Ok(exists)
}

/// Lists all active reconcilable accounts (asset/liability with sub_type in
/// bank/cash/credit_card OR mapped to a feed account) with their current book
/// balance, last completed reconciliation, pending feed rows, active draft, and
/// invalidated count.
pub async fn list_reconciliation_status(tx: &mut Tx) -> anyhow::Result<Vec<AccountReconciliationStatusRow>> {
    let rows = sqlx::query(
        "SELECT a.id AS account_id,
                a.number AS account_number,
                a.name AS account_name,
                a.account_type,
                a.sub_type,
                a.normal_balance,
                EXISTS (
                    SELECT 1 FROM feed_accounts fa WHERE fa.account_id = a.id
                ) AS has_feed_account,
                COALESCE((
                    SELECT SUM(CASE WHEN jl.side = 'debit' THEN jl.amount_cents ELSE -jl.amount_cents END)::bigint
                    FROM journal_lines jl
                    JOIN journal_entries je ON je.id = jl.journal_entry_id
                    WHERE jl.account_id = a.id
                      AND je.status IN ('posted', 'reversed')
                ), 0)::bigint AS book_balance_cents,
                last_r.end_date AS last_reconciled_through,
                last_r.ending_balance_cents AS last_statement_balance_cents,
                COALESCE((
                    SELECT COUNT(*)
                    FROM imported_transactions it
                    JOIN feed_accounts fa ON fa.id = it.feed_account_id
                    WHERE fa.account_id = a.id
                      AND it.status = 'pending'
                ), 0)::bigint AS pending_transaction_count,
                (
                    SELECT r.id
                    FROM reconciliations r
                    WHERE r.account_id = a.id AND r.status = 'draft'
                    ORDER BY r.end_date DESC, r.id DESC
                    LIMIT 1
                ) AS active_draft_id,
                COALESCE((
                    SELECT COUNT(*)
                    FROM reconciliations r
                    WHERE r.account_id = a.id AND r.status = 'invalidated'
                ), 0)::bigint AS invalidated_count
         FROM accounts a
         LEFT JOIN LATERAL (
             SELECT r.end_date, r.ending_balance_cents
             FROM reconciliations r
             WHERE r.account_id = a.id AND r.status = 'completed'
             ORDER BY r.end_date DESC, r.id DESC
             LIMIT 1
         ) last_r ON true
         WHERE a.active = true
           AND a.account_type IN ('asset', 'liability')
           AND (
               a.sub_type IN ('bank', 'cash', 'credit_card')
               OR EXISTS (SELECT 1 FROM feed_accounts fa WHERE fa.account_id = a.id)
           )
         ORDER BY a.number ASC, a.id ASC",
    )
    .fetch_all(&mut **tx)
    .await?;

    rows.iter()
        .map(|row| {
            let at_raw: String = row.try_get("account_type")?;
            let account_type =
                AccountType::parse(&at_raw).ok_or_else(|| anyhow::anyhow!("invalid account_type `{at_raw}`"))?;
            let st_raw: Option<String> = row.try_get("sub_type")?;
            let sub_type = match st_raw {
                None => None,
                Some(s) => Some(AccountSubType::parse(&s).ok_or_else(|| anyhow::anyhow!("invalid sub_type `{s}`"))?),
            };
            let nb_raw: String = row.try_get("normal_balance")?;
            let normal_balance =
                NormalBalance::parse(&nb_raw).ok_or_else(|| anyhow::anyhow!("invalid normal_balance `{nb_raw}`"))?;
            let book: i64 = row.try_get("book_balance_cents")?;
            let last_stmt: Option<i64> = row.try_get("last_statement_balance_cents")?;
            Ok(AccountReconciliationStatusRow {
                account_id: row.try_get("account_id")?,
                account_number: row.try_get("account_number")?,
                account_name: row.try_get("account_name")?,
                account_type,
                sub_type,
                normal_balance,
                has_feed_account: row.try_get("has_feed_account")?,
                book_balance_cents: Cents(book),
                last_reconciled_through: row.try_get("last_reconciled_through")?,
                last_statement_balance_cents: last_stmt.map(Cents),
                pending_transaction_count: row.try_get("pending_transaction_count")?,
                active_draft_id: row.try_get("active_draft_id")?,
                invalidated_count: row.try_get("invalidated_count")?,
            })
        })
        .collect()
}

/// Finds and locks (`FOR UPDATE`) all `completed` or `invalidated`
/// reconciliations affected by reversing `journal_entry_id` (dated
/// `entry_date`): either holding an active cleared item on one of the entry's
/// lines, or covering `entry_date` on an account touched by the entry.
pub async fn find_reconciliations_affected_by_reversed_entry(
    tx: &mut Tx,
    journal_entry_id: Uuid,
    entry_date: NaiveDate,
) -> anyhow::Result<Vec<Reconciliation>> {
    let sql = format!(
        "SELECT {RECON_COLUMNS}
         FROM reconciliations r
         WHERE r.status IN ('completed', 'invalidated')
           AND (
               EXISTS (
                   SELECT 1
                   FROM reconciliation_items ri
                   JOIN journal_lines jl ON jl.id = ri.journal_line_id
                   WHERE ri.reconciliation_id = r.id
                     AND ri.lifecycle_status = 'active'
                     AND jl.journal_entry_id = $1
               )
               OR (
                   EXISTS (
                       SELECT 1
                       FROM journal_lines jl
                       WHERE jl.journal_entry_id = $1
                         AND jl.account_id = r.account_id
                   )
                   AND $2 <= r.end_date
                   AND COALESCE((
                       SELECT MAX(p.end_date)
                       FROM reconciliations p
                       WHERE p.account_id = r.account_id
                         AND p.status IN ('completed', 'invalidated')
                         AND p.end_date < r.end_date
                         AND p.id <> r.id
                   ), DATE '0001-01-01') < $2
               )
           )
         ORDER BY r.end_date ASC, r.id ASC
         FOR UPDATE OF r"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(journal_entry_id)
        .bind(entry_date)
        .fetch_all(&mut **tx)
        .await?;
    rows.iter().map(row_to_reconciliation).collect()
}

/// Finds all `completed` reconciliations that cover the given period (either
/// directly tied to `period_id` or spanning its dates in their coverage window).
pub async fn find_completed_reconciliations_covering_period(
    tx: &mut Tx,
    period_id: Uuid,
    period_start: NaiveDate,
    period_end: NaiveDate,
    for_update: bool,
) -> anyhow::Result<Vec<AffectedReconciliationSummary>> {
    let lock = if for_update { " FOR UPDATE OF r" } else { "" };
    let sql = format!(
        "SELECT r.id,
                r.account_id,
                a.number AS account_number,
                a.name AS account_name,
                r.period_id,
                r.end_date,
                r.ending_balance_cents,
                r.stale_reason,
                r.invalidation_reasons
         FROM reconciliations r
         JOIN accounts a ON a.id = r.account_id
         WHERE r.status = 'completed'
           AND (
               r.period_id = $1
               OR (
                   r.end_date >= $2
                   AND (
                       SELECT MAX(p.end_date)
                       FROM reconciliations p
                       WHERE p.account_id = r.account_id
                         AND p.status IN ('completed', 'invalidated')
                         AND p.end_date < r.end_date
                         AND p.id <> r.id
                   ) IS NULL
                   OR (
                       r.end_date >= $2
                       AND (
                           SELECT MAX(p.end_date)
                           FROM reconciliations p
                           WHERE p.account_id = r.account_id
                             AND p.status IN ('completed', 'invalidated')
                             AND p.end_date < r.end_date
                             AND p.id <> r.id
                       ) < $3
                   )
               )
           )
         ORDER BY a.number ASC, r.end_date ASC, r.id ASC{lock}"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(period_id)
        .bind(period_start)
        .bind(period_end)
        .fetch_all(&mut **tx)
        .await?;

    rows.iter().map(row_to_affected_summary).collect()
}

fn row_to_affected_summary(row: &PgRow) -> anyhow::Result<AffectedReconciliationSummary> {
    let ending: i64 = row.try_get("ending_balance_cents")?;
    let stale_raw: Option<String> = row.try_get("stale_reason")?;
    let stale_reason = match stale_raw {
        None => None,
        Some(s) => Some(StaleReason::parse(&s).ok_or_else(|| anyhow::anyhow!("invalid stale_reason `{s}`"))?),
    };
    let reasons_val: Value = row.try_get("invalidation_reasons")?;
    let invalidation_reasons: Vec<InvalidationReason> = serde_json::from_value(reasons_val)?;
    Ok(AffectedReconciliationSummary {
        id: row.try_get("id")?,
        account_id: row.try_get("account_id")?,
        account_number: row.try_get("account_number")?,
        account_name: row.try_get("account_name")?,
        period_id: row.try_get("period_id")?,
        end_date: row.try_get("end_date")?,
        ending_balance_cents: Cents(ending),
        stale_reason,
        invalidation_reasons,
    })
}

/// Tombstones active items clearing lines of `opening_entry_id`
/// (`lifecycle_status = 'reversed'`, `end_reason = 'opening_balance_replaced'`,
/// `journal_line_id = NULL`), detaches already-inactive items
/// (`journal_line_id = NULL`), and reopens affected completed/invalidated
/// reconciliations back to `draft`. Returns the reopened reconciliation IDs.
pub async fn detach_and_reopen_for_opening_entry(
    tx: &mut Tx,
    opening_entry_id: Uuid,
    ended_by_kind: Option<ActorKind>,
    ended_by_id: Option<Uuid>,
    now: DateTime<Utc>,
) -> anyhow::Result<Vec<Uuid>> {
    // 1. Collect distinct reconciliations holding active items on the opening entry's lines.
    let affected_ids: Vec<Uuid> = sqlx::query_scalar(
        "SELECT DISTINCT ri.reconciliation_id
         FROM reconciliation_items ri
         JOIN journal_lines jl ON jl.id = ri.journal_line_id
         WHERE jl.journal_entry_id = $1
           AND ri.lifecycle_status = 'active'
         ORDER BY ri.reconciliation_id ASC",
    )
    .bind(opening_entry_id)
    .fetch_all(&mut **tx)
    .await?;

    // 2. Tombstone active items and detach journal_line_id so opening entry lines can be replaced.
    sqlx::query(
        "UPDATE reconciliation_items ri
         SET lifecycle_status = 'reversed',
             journal_line_id = NULL,
             ended_by_kind = $2,
             ended_by_id = $3,
             ended_at = $4,
             end_reason = 'opening_balance_replaced',
             updated_at = $4
         FROM journal_lines jl
         WHERE ri.journal_line_id = jl.id
           AND jl.journal_entry_id = $1
           AND ri.lifecycle_status = 'active'",
    )
    .bind(opening_entry_id)
    .bind(encode_actor_kind(ended_by_kind))
    .bind(ended_by_id)
    .bind(now)
    .execute(&mut **tx)
    .await?;

    // 3. Detach any already-inactive items still pointing to those lines.
    sqlx::query(
        "UPDATE reconciliation_items ri
         SET journal_line_id = NULL,
             updated_at = $2
         FROM journal_lines jl
         WHERE ri.journal_line_id = jl.id
           AND jl.journal_entry_id = $1
           AND ri.lifecycle_status <> 'active'",
    )
    .bind(opening_entry_id)
    .bind(now)
    .execute(&mut **tx)
    .await?;

    if affected_ids.is_empty() {
        return Ok(Vec::new());
    }

    // 4. Reopen affected completed/invalidated reconciliations back to draft.
    let reopened: Vec<Uuid> = sqlx::query_scalar(
        "UPDATE reconciliations
         SET status = 'draft',
             completed_at = NULL,
             completed_by = NULL,
             snapshot_at = NULL,
             snapshot_balance_cents = NULL,
             stale_reason = NULL,
             invalidation_reasons = '[]'::jsonb,
             updated_at = $2
         WHERE id = ANY($1)
           AND status IN ('completed', 'invalidated')
         RETURNING id",
    )
    .bind(&affected_ids)
    .bind(now)
    .fetch_all(&mut **tx)
    .await?;

    Ok(reopened)
}

/// Counts and samples `invalidated` reconciliations for `period_id` (used by
/// the `InvalidatedReconciliationsCheck` close gate).
pub async fn count_and_sample_invalidated_in_period(
    tx: &mut Tx,
    period_id: Uuid,
    limit: i64,
) -> anyhow::Result<(i64, Vec<AffectedReconciliationSummary>)> {
    let count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*)
         FROM reconciliations
         WHERE period_id = $1 AND status = 'invalidated'",
    )
    .bind(period_id)
    .fetch_one(&mut **tx)
    .await?;

    if count == 0 {
        return Ok((0, Vec::new()));
    }

    let rows = sqlx::query(
        "SELECT r.id,
                r.account_id,
                a.number AS account_number,
                a.name AS account_name,
                r.period_id,
                r.end_date,
                r.ending_balance_cents,
                r.stale_reason,
                r.invalidation_reasons
         FROM reconciliations r
         JOIN accounts a ON a.id = r.account_id
         WHERE r.period_id = $1 AND r.status = 'invalidated'
         ORDER BY a.number ASC, r.id ASC
         LIMIT $2",
    )
    .bind(period_id)
    .bind(limit)
    .fetch_all(&mut **tx)
    .await?;

    let sample = rows
        .iter()
        .map(row_to_affected_summary)
        .collect::<anyhow::Result<Vec<_>>>()?;
    Ok((count, sample))
}

/// Lists asset/liability accounts backed by a bank feed that have at least one
/// posted, non-reversing journal line in `[period_start, period_end]` not
/// cleared by any `completed` reconciliation (matches Rails
/// `CloseReadiness#check_unreconciled_accounts`).
pub async fn list_unreconciled_feed_accounts_in_period(
    tx: &mut Tx,
    period_start: NaiveDate,
    period_end: NaiveDate,
) -> anyhow::Result<Vec<UnreconciledAccountSummary>> {
    let rows = sqlx::query(
        "SELECT a.id,
                a.number,
                a.name,
                COUNT(jl.id)::bigint AS uncleared_line_count
         FROM accounts a
         JOIN journal_lines jl ON jl.account_id = a.id
         JOIN journal_entries je ON je.id = jl.journal_entry_id
         WHERE a.account_type IN ('asset', 'liability')
           AND EXISTS (
               SELECT 1 FROM feed_accounts fa WHERE fa.account_id = a.id
           )
           AND je.status = 'posted'
           AND je.entry_type <> 'reversing'
           AND je.entry_date BETWEEN $1 AND $2
           AND NOT EXISTS (
               SELECT 1
               FROM reconciliation_items ri
               JOIN reconciliations r ON r.id = ri.reconciliation_id
               WHERE ri.journal_line_id = jl.id
                 AND ri.lifecycle_status = 'active'
                 AND r.status = 'completed'
           )
         GROUP BY a.id, a.number, a.name
         ORDER BY a.number ASC, a.id ASC",
    )
    .bind(period_start)
    .bind(period_end)
    .fetch_all(&mut **tx)
    .await?;

    rows.iter()
        .map(|row| {
            Ok(UnreconciledAccountSummary {
                id: row.try_get("id")?,
                number: row.try_get("number")?,
                name: row.try_get("name")?,
                uncleared_line_count: row.try_get("uncleared_line_count")?,
            })
        })
        .collect()
}

// ── Rails importer helpers ───────────────────────────────────────────────────

pub struct ImportReconciliation<'a> {
    pub account_id: Uuid,
    pub period_id: Uuid,
    pub start_date: NaiveDate,
    pub end_date: NaiveDate,
    pub ending_balance_cents: Cents,
    pub status: ReconciliationStatus,
    pub source_kind: ReconciliationSourceKind,
    pub stale_reason: Option<StaleReason>,
    pub invalidation_reasons: &'a Value,
    pub snapshot_at: Option<DateTime<Utc>>,
    pub snapshot_balance_cents: Option<Cents>,
    pub completed_at: Option<DateTime<Utc>>,
    pub completed_by: Option<Uuid>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

pub async fn upsert_reconciliation_for_import(
    tx: &mut Tx,
    company_id: Uuid,
    existing_id: Option<Uuid>,
    input: ImportReconciliation<'_>,
) -> Result<Uuid, WriteError> {
    sqlx::query("SAVEPOINT sp_import_reconciliation")
        .execute(&mut **tx)
        .await
        .map_err(map_write_error)?;

    let res = upsert_reconciliation_for_import_inner(tx, company_id, existing_id, input).await;
    match res {
        Ok(id) => {
            sqlx::query("RELEASE SAVEPOINT sp_import_reconciliation")
                .execute(&mut **tx)
                .await
                .map_err(map_write_error)?;
            Ok(id)
        }
        Err(err) => {
            let _ = sqlx::query("ROLLBACK TO SAVEPOINT sp_import_reconciliation")
                .execute(&mut **tx)
                .await;
            let _ = sqlx::query("RELEASE SAVEPOINT sp_import_reconciliation")
                .execute(&mut **tx)
                .await;
            Err(err)
        }
    }
}

async fn upsert_reconciliation_for_import_inner(
    tx: &mut Tx,
    company_id: Uuid,
    existing_id: Option<Uuid>,
    input: ImportReconciliation<'_>,
) -> Result<Uuid, WriteError> {
    if let Some(id) = existing_id {
        let updated: Option<Uuid> = sqlx::query_scalar(
            "UPDATE reconciliations
             SET account_id = $2,
                 period_id = $3,
                 start_date = $4,
                 end_date = $5,
                 ending_balance_cents = $6,
                 status = $7,
                 source_kind = $8,
                 stale_reason = $9,
                 invalidation_reasons = $10,
                 snapshot_at = $11,
                 snapshot_balance_cents = $12,
                 completed_at = $13,
                 completed_by = $14,
                 updated_at = $15
             WHERE id = $1
             RETURNING id",
        )
        .bind(id)
        .bind(input.account_id)
        .bind(input.period_id)
        .bind(input.start_date)
        .bind(input.end_date)
        .bind(input.ending_balance_cents.0)
        .bind(input.status.as_str())
        .bind(input.source_kind.as_str())
        .bind(input.stale_reason.map(StaleReason::as_str))
        .bind(input.invalidation_reasons)
        .bind(input.snapshot_at)
        .bind(input.snapshot_balance_cents.map(|c| c.0))
        .bind(input.completed_at)
        .bind(input.completed_by)
        .bind(input.updated_at)
        .fetch_optional(&mut **tx)
        .await
        .map_err(map_write_error)?;
        if let Some(id) = updated {
            return Ok(id);
        }
    }

    let id = existing_id.unwrap_or_else(new_id);
    sqlx::query(
        "INSERT INTO reconciliations (
             id, company_id, account_id, period_id, start_date, end_date,
             ending_balance_cents, status, source_kind, stale_reason,
             invalidation_reasons, snapshot_at, snapshot_balance_cents,
             statement_document_id, completed_at, completed_by, created_at, updated_at
         ) VALUES (
             $1, $2, $3, $4, $5, $6,
             $7, $8, $9, $10,
             $11, $12, $13,
             NULL, $14, $15, $16, $17
         )",
    )
    .bind(id)
    .bind(company_id)
    .bind(input.account_id)
    .bind(input.period_id)
    .bind(input.start_date)
    .bind(input.end_date)
    .bind(input.ending_balance_cents.0)
    .bind(input.status.as_str())
    .bind(input.source_kind.as_str())
    .bind(input.stale_reason.map(StaleReason::as_str))
    .bind(input.invalidation_reasons)
    .bind(input.snapshot_at)
    .bind(input.snapshot_balance_cents.map(|c| c.0))
    .bind(input.completed_at)
    .bind(input.completed_by)
    .bind(input.created_at)
    .bind(input.updated_at)
    .execute(&mut **tx)
    .await
    .map_err(map_write_error)?;

    Ok(id)
}

pub struct ImportReconciliationItem<'a> {
    pub reconciliation_id: Uuid,
    pub journal_line_id: Option<Uuid>,
    pub journal_line_reference_id: Option<Uuid>,
    pub journal_line_snapshot: &'a Value,
    pub cleared_on: Option<NaiveDate>,
    pub lifecycle_status: ReconciliationItemLifecycle,
    pub created_by_kind: Option<ActorKind>,
    pub created_by_id: Option<Uuid>,
    pub ended_by_kind: Option<ActorKind>,
    pub ended_by_id: Option<Uuid>,
    pub ended_at: Option<DateTime<Utc>>,
    pub end_reason: Option<&'a str>,
    pub mutation_decision_id: Option<Uuid>,
    pub evidence: &'a Value,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

pub async fn upsert_item_for_import(
    tx: &mut Tx,
    company_id: Uuid,
    existing_id: Option<Uuid>,
    input: ImportReconciliationItem<'_>,
) -> Result<Uuid, WriteError> {
    sqlx::query("SAVEPOINT sp_import_reconciliation_item")
        .execute(&mut **tx)
        .await
        .map_err(map_write_error)?;

    let res = upsert_item_for_import_inner(tx, company_id, existing_id, input).await;
    match res {
        Ok(id) => {
            sqlx::query("RELEASE SAVEPOINT sp_import_reconciliation_item")
                .execute(&mut **tx)
                .await
                .map_err(map_write_error)?;
            Ok(id)
        }
        Err(err) => {
            let _ = sqlx::query("ROLLBACK TO SAVEPOINT sp_import_reconciliation_item")
                .execute(&mut **tx)
                .await;
            let _ = sqlx::query("RELEASE SAVEPOINT sp_import_reconciliation_item")
                .execute(&mut **tx)
                .await;
            Err(err)
        }
    }
}

async fn upsert_item_for_import_inner(
    tx: &mut Tx,
    company_id: Uuid,
    existing_id: Option<Uuid>,
    input: ImportReconciliationItem<'_>,
) -> Result<Uuid, WriteError> {
    if let Some(id) = existing_id {
        let updated: Option<Uuid> = sqlx::query_scalar(
            "UPDATE reconciliation_items
             SET reconciliation_id = $2,
                 journal_line_id = $3,
                 journal_line_reference_id = $4,
                 journal_line_snapshot = $5,
                 cleared_on = $6,
                 lifecycle_status = $7,
                 created_by_kind = $8,
                 created_by_id = $9,
                 ended_by_kind = $10,
                 ended_by_id = $11,
                 ended_at = $12,
                 end_reason = $13,
                 mutation_decision_id = $14,
                 evidence = $15,
                 updated_at = $16
             WHERE id = $1
             RETURNING id",
        )
        .bind(id)
        .bind(input.reconciliation_id)
        .bind(input.journal_line_id)
        .bind(input.journal_line_reference_id)
        .bind(input.journal_line_snapshot)
        .bind(input.cleared_on)
        .bind(input.lifecycle_status.as_str())
        .bind(encode_actor_kind(input.created_by_kind))
        .bind(input.created_by_id)
        .bind(encode_actor_kind(input.ended_by_kind))
        .bind(input.ended_by_id)
        .bind(input.ended_at)
        .bind(input.end_reason)
        .bind(input.mutation_decision_id)
        .bind(input.evidence)
        .bind(input.updated_at)
        .fetch_optional(&mut **tx)
        .await
        .map_err(map_write_error)?;
        if let Some(id) = updated {
            return Ok(id);
        }
    }

    let id = existing_id.unwrap_or_else(new_id);
    sqlx::query(
        "INSERT INTO reconciliation_items (
             id, company_id, reconciliation_id, journal_line_id,
             journal_line_reference_id, journal_line_snapshot, cleared_on,
             lifecycle_status, created_by_kind, created_by_id,
             ended_by_kind, ended_by_id, ended_at, end_reason,
             mutation_decision_id, evidence, created_at, updated_at
         ) VALUES (
             $1, $2, $3, $4,
             $5, $6, $7,
             $8, $9, $10,
             $11, $12, $13, $14,
             $15, $16, $17, $18
         )",
    )
    .bind(id)
    .bind(company_id)
    .bind(input.reconciliation_id)
    .bind(input.journal_line_id)
    .bind(input.journal_line_reference_id)
    .bind(input.journal_line_snapshot)
    .bind(input.cleared_on)
    .bind(input.lifecycle_status.as_str())
    .bind(encode_actor_kind(input.created_by_kind))
    .bind(input.created_by_id)
    .bind(encode_actor_kind(input.ended_by_kind))
    .bind(input.ended_by_id)
    .bind(input.ended_at)
    .bind(input.end_reason)
    .bind(input.mutation_decision_id)
    .bind(input.evidence)
    .bind(input.created_at)
    .bind(input.updated_at)
    .execute(&mut **tx)
    .await
    .map_err(map_write_error)?;

    Ok(id)
}
