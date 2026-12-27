//! Storage for exception sightings, dismissals/snoozes, daily health snapshots,
//! and exception-source loaders (issue #108).
//!
//! Every company-scoped query runs inside a [`Tx`] protected by forced
//! row-level security. The sole cross-company helper
//! ([`list_companies_needing_snapshot`]) uses the narrow SELECT-only
//! `health_snapshots_worker_lookup` policy via transaction-local `set_config`
//! and resets the GUC immediately before returning.

use std::collections::{BTreeMap, HashMap, HashSet};

use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use serde::Serialize;
use serde_json::Value;
use sqlx::{Acquire, Row};
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::exceptions::{
    BillExceptionInput, DismissalAction, ExceptionItem, ExceptionKey, HealthSnapshotData,
    InvalidatedReconciliationInput, OutOfSyncAssetInput, OverdueScheduledEntryInput, OverdueScheduledInvoiceInput,
    PendingBankTxnGroupInput, SightingRecord, SightingTimestamps, StaleDraftJournalEntryInput, ValidatedDismissal,
};
use visibooks_domain::fixed_asset::{AssetStatus, DepreciationStatus, compute_economics};

use crate::events::ActorKind;
use crate::fixed_assets::{self, ListFilter as FixedAssetListFilter, active_posted_depreciation_total};
use crate::import::UpsertOutcome;
use crate::{Tx, bills, new_id};

// ── Stored row types ─────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ExceptionDismissalRow {
    pub id: Uuid,
    pub category: String,
    pub resource_type: Option<String>,
    pub resource_id: Option<Uuid>,
    pub action: DismissalAction,
    pub reason: Option<String>,
    pub snooze_until: Option<NaiveDate>,
    pub created_by_kind: ActorKind,
    pub created_by_id: Option<Uuid>,
    pub user_email: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ExceptionSightingRow {
    pub id: Uuid,
    pub category: String,
    pub resource_type: Option<String>,
    pub resource_id: Option<Uuid>,
    pub first_seen_at: DateTime<Utc>,
    pub last_seen_at: DateTime<Utc>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HealthSnapshotRow {
    pub id: Uuid,
    pub snapshot_date: NaiveDate,
    pub health_score: i32,
    pub critical_count: i32,
    pub warning_count: i32,
    pub info_count: i32,
    pub total_count: i32,
    pub category_counts: BTreeMap<String, i32>,
    pub overdue_ar_total_cents: Cents,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl HealthSnapshotRow {
    pub fn as_domain_data(&self) -> HealthSnapshotData {
        HealthSnapshotData {
            snapshot_date: self.snapshot_date,
            health_score: self.health_score,
            critical_count: self.critical_count,
            warning_count: self.warning_count,
            info_count: self.info_count,
            total_count: self.total_count,
            category_counts: self.category_counts.clone(),
            overdue_ar_total_cents: self.overdue_ar_total_cents,
        }
    }
}

const DISMISSAL_SELECT: &str = "SELECT d.id,
         d.category,
         d.resource_type,
         d.resource_id,
         d.action,
         d.reason,
         d.snooze_until,
         d.created_by_kind,
         d.created_by_id,
         p.email AS user_email,
         d.created_at,
         d.updated_at
     FROM exception_dismissals d
     LEFT JOIN people p ON d.created_by_kind = 'person' AND p.id = d.created_by_id";

const SNAPSHOT_COLS: &str = "id, snapshot_date, health_score, critical_count, warning_count, \
     info_count, total_count, category_counts, overdue_ar_total_cents, created_at, updated_at";

fn parse_actor_kind(raw: &str) -> anyhow::Result<ActorKind> {
    match raw {
        "person" => Ok(ActorKind::Person),
        "agent" => Ok(ActorKind::Agent),
        "system" => Ok(ActorKind::System),
        other => anyhow::bail!("invalid created_by_kind in exception_dismissals: {other}"),
    }
}

fn dismissal_from_row(r: &sqlx::postgres::PgRow) -> anyhow::Result<ExceptionDismissalRow> {
    let raw_action: &str = r.get("action");
    let action = DismissalAction::parse(raw_action)
        .ok_or_else(|| anyhow::anyhow!("invalid exception_dismissals.action: {raw_action}"))?;
    let raw_kind: &str = r.get("created_by_kind");
    Ok(ExceptionDismissalRow {
        id: r.get("id"),
        category: r.get("category"),
        resource_type: r.get("resource_type"),
        resource_id: r.get("resource_id"),
        action,
        reason: r.get("reason"),
        snooze_until: r.get("snooze_until"),
        created_by_kind: parse_actor_kind(raw_kind)?,
        created_by_id: r.get("created_by_id"),
        user_email: r.get("user_email"),
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
    })
}

fn snapshot_from_row(r: &sqlx::postgres::PgRow) -> anyhow::Result<HealthSnapshotRow> {
    let counts_val: Value = r.get("category_counts");
    let category_counts: BTreeMap<String, i32> = serde_json::from_value(counts_val)?;
    Ok(HealthSnapshotRow {
        id: r.get("id"),
        snapshot_date: r.get("snapshot_date"),
        health_score: r.get("health_score"),
        critical_count: r.get("critical_count"),
        warning_count: r.get("warning_count"),
        info_count: r.get("info_count"),
        total_count: r.get("total_count"),
        category_counts,
        overdue_ar_total_cents: Cents(r.get("overdue_ar_total_cents")),
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
    })
}

// ── Dismissals CRUD ──────────────────────────────────────────────────────────

/// Upserts a dismissal/snooze by `(company_id, category, resource_type, resource_id)`.
/// Returns `(row, created)` where `created` is true on insert and false on update.
pub async fn upsert_dismissal(
    tx: &mut Tx,
    company_id: Uuid,
    input: &ValidatedDismissal,
    actor_kind: ActorKind,
    actor_id: Option<Uuid>,
    now: DateTime<Utc>,
) -> anyhow::Result<(ExceptionDismissalRow, bool)> {
    let id = new_id();
    let row = sqlx::query(
        "INSERT INTO exception_dismissals (
             id, company_id, category, resource_type, resource_id,
             action, reason, snooze_until, created_by_kind, created_by_id,
             created_at, updated_at
         ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $11)
         ON CONFLICT ON CONSTRAINT exception_dismissals_unique DO UPDATE SET
             action = EXCLUDED.action,
             reason = EXCLUDED.reason,
             snooze_until = EXCLUDED.snooze_until,
             created_by_kind = EXCLUDED.created_by_kind,
             created_by_id = EXCLUDED.created_by_id,
             updated_at = EXCLUDED.updated_at
         RETURNING id, (xmax = 0) AS inserted",
    )
    .bind(id)
    .bind(company_id)
    .bind(input.category.as_str())
    .bind(input.resource_type.map(|rt| rt.as_str()))
    .bind(input.resource_id)
    .bind(input.action.as_str())
    .bind(input.reason.as_deref())
    .bind(input.snooze_until)
    .bind(actor_kind.as_str())
    .bind(actor_id)
    .bind(now)
    .fetch_one(&mut **tx)
    .await?;

    let saved_id: Uuid = row.get("id");
    let created: bool = row.get("inserted");
    let saved = get_dismissal(tx, saved_id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("upserted exception_dismissal {saved_id} vanished"))?;
    Ok((saved, created))
}

pub async fn get_dismissal(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<ExceptionDismissalRow>> {
    let sql = format!("{DISMISSAL_SELECT} WHERE d.id = $1");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(dismissal_from_row).transpose()
}

/// Lists dismissals newest first. When `active_as_of` is `Some(date)`, returns
/// only permanently dismissed rows and snoozes with `snooze_until >= date`.
pub async fn list_dismissals(
    tx: &mut Tx,
    active_as_of: Option<NaiveDate>,
) -> anyhow::Result<Vec<ExceptionDismissalRow>> {
    let sql = format!(
        "{DISMISSAL_SELECT}
         WHERE ($1::date IS NULL
             OR d.action = 'dismissed'
             OR (d.action = 'snoozed' AND d.snooze_until >= $1))
         ORDER BY d.created_at DESC, d.id DESC"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(active_as_of)
        .fetch_all(&mut **tx)
        .await?;
    rows.iter().map(dismissal_from_row).collect()
}

/// Loads active dismissal keys as of `as_of` for exception filtering.
pub async fn list_active_dismissal_keys(tx: &mut Tx, as_of: NaiveDate) -> anyhow::Result<HashSet<ExceptionKey>> {
    let rows = sqlx::query(
        "SELECT category, resource_type, resource_id
         FROM exception_dismissals
         WHERE action = 'dismissed'
            OR (action = 'snoozed' AND snooze_until >= $1)",
    )
    .bind(as_of)
    .fetch_all(&mut **tx)
    .await?;

    Ok(rows
        .into_iter()
        .map(|r| ExceptionKey {
            category: r.get("category"),
            resource_type: r.get("resource_type"),
            resource_id: r.get("resource_id"),
        })
        .collect())
}

/// Deletes a dismissal by ID, returning the deleted row if it existed.
pub async fn delete_dismissal(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<ExceptionDismissalRow>> {
    let existing = get_dismissal(tx, id).await?;
    if existing.is_none() {
        return Ok(None);
    }
    sqlx::query("DELETE FROM exception_dismissals WHERE id = $1")
        .bind(id)
        .execute(&mut **tx)
        .await?;
    Ok(existing)
}

// ── Sightings ────────────────────────────────────────────────────────────────

/// Loads all existing sightings for the company keyed by `(category, resource_type, resource_id)`.
pub async fn list_sightings_map(tx: &mut Tx) -> anyhow::Result<HashMap<ExceptionKey, SightingTimestamps>> {
    let rows = sqlx::query(
        "SELECT category, resource_type, resource_id, first_seen_at, last_seen_at
         FROM exception_sightings",
    )
    .fetch_all(&mut **tx)
    .await?;

    Ok(rows
        .into_iter()
        .map(|r| {
            (
                ExceptionKey {
                    category: r.get("category"),
                    resource_type: r.get("resource_type"),
                    resource_id: r.get("resource_id"),
                },
                SightingTimestamps {
                    first_seen_at: r.get("first_seen_at"),
                    last_seen_at: r.get("last_seen_at"),
                },
            )
        })
        .collect())
}

/// Lists sightings whose `last_seen_at >= since` (for `repeat_offenders`).
pub async fn list_sightings_last_seen_since(tx: &mut Tx, since: DateTime<Utc>) -> anyhow::Result<Vec<SightingRecord>> {
    let rows = sqlx::query(
        "SELECT category, resource_type, resource_id, first_seen_at, last_seen_at
         FROM exception_sightings
         WHERE last_seen_at >= $1
         ORDER BY (EXTRACT(EPOCH FROM last_seen_at) - EXTRACT(EPOCH FROM first_seen_at)) DESC, id ASC",
    )
    .bind(since)
    .fetch_all(&mut **tx)
    .await?;

    Ok(rows
        .into_iter()
        .map(|r| SightingRecord {
            category: r.get("category"),
            resource_type: r.get("resource_type"),
            resource_id: r.get("resource_id"),
            first_seen_at: r.get("first_seen_at"),
            last_seen_at: r.get("last_seen_at"),
        })
        .collect())
}

/// Lists sightings whose `first_seen_at >= since` (for `resolution_velocity`).
pub async fn list_sightings_first_seen_since(tx: &mut Tx, since: DateTime<Utc>) -> anyhow::Result<Vec<SightingRecord>> {
    let rows = sqlx::query(
        "SELECT category, resource_type, resource_id, first_seen_at, last_seen_at
         FROM exception_sightings
         WHERE first_seen_at >= $1
         ORDER BY first_seen_at ASC, id ASC",
    )
    .bind(since)
    .fetch_all(&mut **tx)
    .await?;

    Ok(rows
        .into_iter()
        .map(|r| SightingRecord {
            category: r.get("category"),
            resource_type: r.get("resource_type"),
            resource_id: r.get("resource_id"),
            first_seen_at: r.get("first_seen_at"),
            last_seen_at: r.get("last_seen_at"),
        })
        .collect())
}

/// Upserts sightings for all active exception items seen at `seen_at`.
/// Preserves the earliest `first_seen_at` and latest `last_seen_at` so
/// historical backfills never overwrite newer observations.
pub async fn upsert_sightings(
    tx: &mut Tx,
    company_id: Uuid,
    items: &[ExceptionItem],
    seen_at: DateTime<Utc>,
    now: DateTime<Utc>,
) -> anyhow::Result<usize> {
    if items.is_empty() {
        return Ok(0);
    }

    for item in items {
        let id = new_id();
        sqlx::query(
            "INSERT INTO exception_sightings (
                 id, company_id, category, resource_type, resource_id,
                 first_seen_at, last_seen_at, created_at, updated_at
             ) VALUES ($1, $2, $3, $4, $5, $6, $6, $7, $7)
             ON CONFLICT ON CONSTRAINT exception_sightings_unique DO UPDATE SET
                 first_seen_at = LEAST(exception_sightings.first_seen_at, EXCLUDED.first_seen_at),
                 last_seen_at = GREATEST(exception_sightings.last_seen_at, EXCLUDED.last_seen_at),
                 updated_at = EXCLUDED.updated_at",
        )
        .bind(id)
        .bind(company_id)
        .bind(item.category.as_str())
        .bind(item.resource_type.as_str())
        .bind(item.resource_id)
        .bind(seen_at)
        .bind(now)
        .execute(&mut **tx)
        .await?;
    }

    Ok(items.len())
}

// ── Health snapshots ─────────────────────────────────────────────────────────

/// Upserts the company's daily health snapshot for `data.snapshot_date`.
/// Returns `(row, created)` where `created` is true on insert.
pub async fn upsert_health_snapshot(
    tx: &mut Tx,
    company_id: Uuid,
    data: &HealthSnapshotData,
    now: DateTime<Utc>,
) -> anyhow::Result<(HealthSnapshotRow, bool)> {
    let id = new_id();
    let counts_json = serde_json::to_value(&data.category_counts)?;
    let sql = format!(
        "INSERT INTO health_snapshots (
             id, company_id, snapshot_date, health_score,
             critical_count, warning_count, info_count, total_count,
             category_counts, overdue_ar_total_cents, created_at, updated_at
         ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $11)
         ON CONFLICT (company_id, snapshot_date) DO UPDATE SET
             health_score = EXCLUDED.health_score,
             critical_count = EXCLUDED.critical_count,
             warning_count = EXCLUDED.warning_count,
             info_count = EXCLUDED.info_count,
             total_count = EXCLUDED.total_count,
             category_counts = EXCLUDED.category_counts,
             overdue_ar_total_cents = EXCLUDED.overdue_ar_total_cents,
             updated_at = EXCLUDED.updated_at
         RETURNING {SNAPSHOT_COLS}, (xmax = 0) AS inserted"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(company_id)
        .bind(data.snapshot_date)
        .bind(data.health_score)
        .bind(data.critical_count)
        .bind(data.warning_count)
        .bind(data.info_count)
        .bind(data.total_count)
        .bind(counts_json)
        .bind(data.overdue_ar_total_cents.0)
        .bind(now)
        .fetch_one(&mut **tx)
        .await?;

    let created: bool = row.get("inserted");
    Ok((snapshot_from_row(&row)?, created))
}

/// Lists health snapshots in `[from_date, to_date]` ordered chronologically (`snapshot_date ASC`).
pub async fn list_health_snapshots(
    tx: &mut Tx,
    from_date: NaiveDate,
    to_date: NaiveDate,
) -> anyhow::Result<Vec<HealthSnapshotRow>> {
    let sql = format!(
        "SELECT {SNAPSHOT_COLS}
         FROM health_snapshots
         WHERE snapshot_date >= $1 AND snapshot_date <= $2
         ORDER BY snapshot_date ASC"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(from_date)
        .bind(to_date)
        .fetch_all(&mut **tx)
        .await?;
    rows.iter().map(snapshot_from_row).collect()
}

/// Cross-company worker lookup: returns every company ID that does not yet have
/// a `health_snapshots` row for `snapshot_date`.
///
/// Must be called inside `Store::begin_unscoped()`. Enables the narrow
/// SELECT-only `health_snapshots_worker_lookup` RLS policy for the duration of
/// the query and resets the GUC immediately afterward.
pub async fn list_companies_needing_snapshot(tx: &mut Tx, snapshot_date: NaiveDate) -> anyhow::Result<Vec<Uuid>> {
    sqlx::query("SELECT set_config('visibooks.health_snapshot_worker', '1', true)")
        .execute(&mut **tx)
        .await?;
    let res = sqlx::query_scalar::<_, Uuid>(
        "SELECT c.id
         FROM companies c
         WHERE NOT EXISTS (
             SELECT 1
             FROM health_snapshots hs
             WHERE hs.company_id = c.id
               AND hs.snapshot_date = $1
         )
         ORDER BY c.id ASC",
    )
    .bind(snapshot_date)
    .fetch_all(&mut **tx)
    .await;
    let _ = sqlx::query("SELECT set_config('visibooks.health_snapshot_worker', '', true)")
        .execute(&mut **tx)
        .await;
    Ok(res?)
}

// ── Exception-source loaders ─────────────────────────────────────────────────

/// Contacts that currently have a `pending` `stripe_connect` customer payment
/// received on or before `as_of` (excluded from `overdue_ar`).
pub async fn load_pending_stripe_contact_ids(tx: &mut Tx, as_of: NaiveDate) -> anyhow::Result<HashSet<Uuid>> {
    let to_exclusive_ts: Option<DateTime<Utc>> = as_of
        .succ_opt()
        .and_then(|d| d.and_hms_opt(0, 0, 0))
        .map(|ndt| Utc.from_utc_datetime(&ndt));

    let ids: Vec<Uuid> = sqlx::query_scalar(
        "SELECT DISTINCT contact_id
         FROM payments
         WHERE status = 'pending'
           AND processor = 'stripe_connect'
           AND ($1::timestamptz IS NULL OR received_at < $1)",
    )
    .bind(to_exclusive_ts)
    .fetch_all(&mut **tx)
    .await?;

    Ok(ids.into_iter().collect())
}

/// Open payable bills across all currencies as of `as_of` (reusing `store::bills`).
pub async fn load_open_bills_for_exceptions(tx: &mut Tx, as_of: NaiveDate) -> anyhow::Result<Vec<BillExceptionInput>> {
    let rows = bills::open_bills_as_of_all_currencies(tx, as_of).await?;
    Ok(rows
        .into_iter()
        .map(|b| BillExceptionInput {
            id: b.id,
            bill_number: b.bill_number,
            due_date: b.due_date,
            balance_due_cents: b.balance_due_cents,
            currency: b.currency,
        })
        .collect())
}

/// Pending imported bank transactions on or before `as_of`, grouped by feed account.
pub async fn load_pending_bank_txn_groups(
    tx: &mut Tx,
    as_of: NaiveDate,
) -> anyhow::Result<Vec<PendingBankTxnGroupInput>> {
    let rows = sqlx::query(
        "SELECT fa.id AS feed_account_id,
                fa.name AS feed_account_name,
                fa.account_id,
                COUNT(*)::bigint AS pending_count
         FROM imported_transactions t
         JOIN feed_accounts fa ON fa.id = t.feed_account_id
         WHERE t.status = 'pending'
           AND t.posted_on <= $1
         GROUP BY fa.id, fa.name, fa.account_id
         ORDER BY fa.name ASC, fa.id ASC",
    )
    .bind(as_of)
    .fetch_all(&mut **tx)
    .await?;

    Ok(rows
        .into_iter()
        .map(|r| PendingBankTxnGroupInput {
            feed_account_id: r.get("feed_account_id"),
            feed_account_name: r.get("feed_account_name"),
            account_id: r.get("account_id"),
            pending_count: r.get("pending_count"),
        })
        .collect())
}

/// Draft journal entries created strictly before `cutoff` (typically `now - 3 days`).
pub async fn load_stale_draft_journal_entries(
    tx: &mut Tx,
    cutoff: DateTime<Utc>,
) -> anyhow::Result<Vec<StaleDraftJournalEntryInput>> {
    let rows = sqlx::query(
        "SELECT id, entry_date, created_at
         FROM journal_entries
         WHERE status = 'draft'
           AND created_at < $1
         ORDER BY created_at ASC, id ASC",
    )
    .bind(cutoff)
    .fetch_all(&mut **tx)
    .await?;

    Ok(rows
        .into_iter()
        .map(|r| StaleDraftJournalEntryInput {
            id: r.get("id"),
            entry_date: r.get("entry_date"),
            created_at: r.get("created_at"),
        })
        .collect())
}

/// Pending scheduled invoices dated on or before `as_of` on active billing plans.
pub async fn load_overdue_scheduled_invoices(
    tx: &mut Tx,
    as_of: NaiveDate,
) -> anyhow::Result<Vec<OverdueScheduledInvoiceInput>> {
    let rows = sqlx::query(
        "SELECT si.id, si.billing_plan_id, si.scheduled_date, si.amount_cents, bp.currency
         FROM scheduled_invoices si
         JOIN billing_plans bp ON bp.company_id = si.company_id AND bp.id = si.billing_plan_id
         WHERE bp.status = 'active'
           AND si.status = 'pending'
           AND si.scheduled_date <= $1
         ORDER BY si.scheduled_date ASC, si.id ASC",
    )
    .bind(as_of)
    .fetch_all(&mut **tx)
    .await?;

    Ok(rows
        .into_iter()
        .map(|r| OverdueScheduledInvoiceInput {
            id: r.get("id"),
            billing_plan_id: r.get("billing_plan_id"),
            scheduled_date: r.get("scheduled_date"),
            amount_cents: Cents(r.get("amount_cents")),
            currency: r.get("currency"),
        })
        .collect())
}

/// Pending scheduled recurring journal entries dated on or before `as_of` on
/// active recurring templates.
pub async fn load_overdue_scheduled_entries(
    tx: &mut Tx,
    as_of: NaiveDate,
) -> anyhow::Result<Vec<OverdueScheduledEntryInput>> {
    let rows = sqlx::query(
        "SELECT s.id, s.recurring_entry_id, s.scheduled_date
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

    Ok(rows
        .into_iter()
        .map(|r| OverdueScheduledEntryInput {
            id: r.get("id"),
            recurring_entry_id: r.get("recurring_entry_id"),
            scheduled_date: r.get("scheduled_date"),
        })
        .collect())
}

/// Invalidated bank reconciliations joined with their account display name.
pub async fn load_invalidated_reconciliations(tx: &mut Tx) -> anyhow::Result<Vec<InvalidatedReconciliationInput>> {
    let rows = sqlx::query(
        "SELECT r.id, a.name AS account_name, r.end_date
         FROM reconciliations r
         LEFT JOIN accounts a ON a.id = r.account_id
         WHERE r.status = 'invalidated'
         ORDER BY r.end_date ASC, r.id ASC",
    )
    .fetch_all(&mut **tx)
    .await?;

    Ok(rows
        .into_iter()
        .map(|r| InvalidatedReconciliationInput {
            id: r.get("id"),
            account_name: r.get("account_name"),
            end_date: r.get("end_date"),
        })
        .collect())
}

/// Active fixed assets whose depreciation status is `out_of_sync` as of `as_of`,
/// evaluated using [`visibooks_domain::fixed_asset::compute_economics`].
pub async fn load_out_of_sync_assets(tx: &mut Tx, as_of: NaiveDate) -> anyhow::Result<Vec<OutOfSyncAssetInput>> {
    let active_assets = fixed_assets::list(
        tx,
        FixedAssetListFilter {
            status: Some(AssetStatus::Active),
            category: None,
            top_level: false,
        },
    )
    .await?;

    let mut out = Vec::new();
    for asset in active_assets {
        let deps = fixed_assets::list_depreciations(tx, asset.id).await?;
        let posted_minor = active_posted_depreciation_total(&deps);
        let schedule_input = asset.schedule_input();
        let econ = match compute_economics(
            asset.status,
            &schedule_input,
            posted_minor,
            asset.loan_remaining_balance_minor,
            as_of,
        ) {
            Ok(e) => e,
            Err(_) => continue,
        };
        if econ.depreciation_status == DepreciationStatus::OutOfSync {
            out.push(OutOfSyncAssetInput {
                id: asset.id,
                name: asset.name,
                net_book_value_cents: econ.net_book_value_minor,
            });
        }
    }
    Ok(out)
}

// ── Rails import helpers ─────────────────────────────────────────────────────

pub struct ImportDismissal<'a> {
    pub category: &'a str,
    pub resource_type: Option<&'a str>,
    pub resource_id: Option<Uuid>,
    pub action: DismissalAction,
    pub reason: Option<&'a str>,
    pub snooze_until: Option<NaiveDate>,
    pub created_by_kind: ActorKind,
    pub created_by_id: Option<Uuid>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Idempotent importer for a Rails `books_exception_dismissals` row.
pub async fn import_dismissal(
    tx: &mut Tx,
    company_id: Uuid,
    id: Uuid,
    row: &ImportDismissal<'_>,
) -> anyhow::Result<(Uuid, UpsertOutcome)> {
    let mut sp = tx.begin().await?;
    let res = sqlx::query(
        "INSERT INTO exception_dismissals (
             id, company_id, category, resource_type, resource_id,
             action, reason, snooze_until, created_by_kind, created_by_id,
             created_at, updated_at
         ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)
         ON CONFLICT ON CONSTRAINT exception_dismissals_unique DO UPDATE SET
             action = EXCLUDED.action,
             reason = EXCLUDED.reason,
             snooze_until = EXCLUDED.snooze_until,
             created_by_kind = EXCLUDED.created_by_kind,
             created_by_id = EXCLUDED.created_by_id,
             updated_at = EXCLUDED.updated_at
         RETURNING id, (xmax = 0) AS inserted",
    )
    .bind(id)
    .bind(company_id)
    .bind(row.category)
    .bind(row.resource_type)
    .bind(row.resource_id)
    .bind(row.action.as_str())
    .bind(row.reason)
    .bind(row.snooze_until)
    .bind(row.created_by_kind.as_str())
    .bind(row.created_by_id)
    .bind(row.created_at)
    .bind(row.updated_at)
    .fetch_one(&mut *sp)
    .await?;
    sp.commit().await?;

    let saved_id: Uuid = res.get("id");
    let inserted: bool = res.get("inserted");
    Ok((
        saved_id,
        if inserted {
            UpsertOutcome::Inserted
        } else {
            UpsertOutcome::Updated
        },
    ))
}

pub struct ImportSighting<'a> {
    pub category: &'a str,
    pub resource_type: Option<&'a str>,
    pub resource_id: Option<Uuid>,
    pub first_seen_at: DateTime<Utc>,
    pub last_seen_at: DateTime<Utc>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Idempotent importer for a Rails `books_exception_sightings` row.
pub async fn import_sighting(
    tx: &mut Tx,
    company_id: Uuid,
    id: Uuid,
    row: &ImportSighting<'_>,
) -> anyhow::Result<(Uuid, UpsertOutcome)> {
    let mut sp = tx.begin().await?;
    let res = sqlx::query(
        "INSERT INTO exception_sightings (
             id, company_id, category, resource_type, resource_id,
             first_seen_at, last_seen_at, created_at, updated_at
         ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
         ON CONFLICT ON CONSTRAINT exception_sightings_unique DO UPDATE SET
             first_seen_at = LEAST(exception_sightings.first_seen_at, EXCLUDED.first_seen_at),
             last_seen_at = GREATEST(exception_sightings.last_seen_at, EXCLUDED.last_seen_at),
             updated_at = EXCLUDED.updated_at
         RETURNING id, (xmax = 0) AS inserted",
    )
    .bind(id)
    .bind(company_id)
    .bind(row.category)
    .bind(row.resource_type)
    .bind(row.resource_id)
    .bind(row.first_seen_at)
    .bind(row.last_seen_at)
    .bind(row.created_at)
    .bind(row.updated_at)
    .fetch_one(&mut *sp)
    .await?;
    sp.commit().await?;

    let saved_id: Uuid = res.get("id");
    let inserted: bool = res.get("inserted");
    Ok((
        saved_id,
        if inserted {
            UpsertOutcome::Inserted
        } else {
            UpsertOutcome::Updated
        },
    ))
}

pub struct ImportHealthSnapshot<'a> {
    pub snapshot_date: NaiveDate,
    pub health_score: i32,
    pub critical_count: i32,
    pub warning_count: i32,
    pub info_count: i32,
    pub total_count: i32,
    pub category_counts: &'a Value,
    pub overdue_ar_total_cents: Cents,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Idempotent importer for a Rails `books_health_snapshots` row.
pub async fn import_health_snapshot(
    tx: &mut Tx,
    company_id: Uuid,
    id: Uuid,
    row: &ImportHealthSnapshot<'_>,
) -> anyhow::Result<(Uuid, UpsertOutcome)> {
    let mut sp = tx.begin().await?;
    let res = sqlx::query(
        "INSERT INTO health_snapshots (
             id, company_id, snapshot_date, health_score,
             critical_count, warning_count, info_count, total_count,
             category_counts, overdue_ar_total_cents, created_at, updated_at
         ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)
         ON CONFLICT (company_id, snapshot_date) DO UPDATE SET
             health_score = EXCLUDED.health_score,
             critical_count = EXCLUDED.critical_count,
             warning_count = EXCLUDED.warning_count,
             info_count = EXCLUDED.info_count,
             total_count = EXCLUDED.total_count,
             category_counts = EXCLUDED.category_counts,
             overdue_ar_total_cents = EXCLUDED.overdue_ar_total_cents,
             updated_at = EXCLUDED.updated_at
         RETURNING id, (xmax = 0) AS inserted",
    )
    .bind(id)
    .bind(company_id)
    .bind(row.snapshot_date)
    .bind(row.health_score)
    .bind(row.critical_count)
    .bind(row.warning_count)
    .bind(row.info_count)
    .bind(row.total_count)
    .bind(row.category_counts)
    .bind(row.overdue_ar_total_cents.0)
    .bind(row.created_at)
    .bind(row.updated_at)
    .fetch_one(&mut *sp)
    .await?;
    sp.commit().await?;

    let saved_id: Uuid = res.get("id");
    let inserted: bool = res.get("inserted");
    Ok((
        saved_id,
        if inserted {
            UpsertOutcome::Inserted
        } else {
            UpsertOutcome::Updated
        },
    ))
}
