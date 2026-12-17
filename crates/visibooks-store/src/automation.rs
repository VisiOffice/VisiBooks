//! Storage queries for post-import automation and automation stats.
//!
//! Every query runs inside a company-scoped [`Tx`] protected by forced
//! row-level security. `automation.stats` aggregates `import_completed` events
//! directly in Postgres without loading the event log into memory.

use chrono::{DateTime, Utc};
use sqlx::Row;
use uuid::Uuid;
use visibooks_domain::automation::{AutomationStats, ImportWindowStats, build_current_inbox_stats, round_one_decimal};

use crate::Tx;

/// Lightweight pending transaction projection used by post-import automation
/// steps that inspect descriptions (merchant mappings).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingRowCandidate {
    pub id: Uuid,
    pub description: Option<String>,
}

/// Lists pending imported transactions oldest-first
/// (`posted_on ASC, created_at ASC, id ASC`), skipping `exclude_ids` and
/// optionally restricting to `only_ids`.
pub async fn list_pending_candidates_oldest_first(
    tx: &mut Tx,
    exclude_ids: &[Uuid],
    only_ids: Option<&[Uuid]>,
) -> anyhow::Result<Vec<PendingRowCandidate>> {
    let exclude_slice: Option<&[Uuid]> = (!exclude_ids.is_empty()).then_some(exclude_ids);
    let rows = sqlx::query(
        "SELECT id, description
         FROM imported_transactions
         WHERE status = 'pending'
           AND ($1::uuid[] IS NULL OR NOT (id = ANY($1)))
           AND ($2::uuid[] IS NULL OR id = ANY($2))
         ORDER BY posted_on ASC, created_at ASC, id ASC",
    )
    .bind(exclude_slice)
    .bind(only_ids)
    .fetch_all(&mut **tx)
    .await?;

    Ok(rows
        .into_iter()
        .map(|r| PendingRowCandidate {
            id: r.get("id"),
            description: r.get("description"),
        })
        .collect())
}

/// Counts all pending imported transactions in the current company.
pub async fn count_pending(tx: &mut Tx) -> anyhow::Result<i64> {
    let count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*)::bigint
         FROM imported_transactions
         WHERE status = 'pending'",
    )
    .fetch_one(&mut **tx)
    .await?;
    Ok(count)
}

/// Counts pending imported transactions excluding `exclude_ids` and optionally
/// restricted to `only_ids`.
pub async fn count_pending_filtered(
    tx: &mut Tx,
    exclude_ids: &[Uuid],
    only_ids: Option<&[Uuid]>,
) -> anyhow::Result<i64> {
    let exclude_slice: Option<&[Uuid]> = (!exclude_ids.is_empty()).then_some(exclude_ids);
    let count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*)::bigint
         FROM imported_transactions
         WHERE status = 'pending'
           AND ($1::uuid[] IS NULL OR NOT (id = ANY($1)))
           AND ($2::uuid[] IS NULL OR id = ANY($2))",
    )
    .bind(exclude_slice)
    .bind(only_ids)
    .fetch_one(&mut **tx)
    .await?;
    Ok(count)
}

/// Computes `automation.stats` (issue #65) in two SQL aggregate queries:
/// one over `events WHERE kind = 'import_completed'` (covering both `last_30d`
/// and `all_time`, plus `last_inbox_zero_at` and `last_import_at`), and one
/// over `imported_transactions` for current inbox coverage.
pub async fn fetch_automation_stats(tx: &mut Tx, since_30d: DateTime<Utc>) -> anyhow::Result<AutomationStats> {
    let event_row = sqlx::query(
        "SELECT
             COUNT(*)::bigint AS all_imports,
             COALESCE(SUM(
                 CASE WHEN (e.payload->>'imported_count') ~ '^-?[0-9]+$'
                      THEN (e.payload->>'imported_count')::bigint ELSE 0 END
             ), 0)::bigint AS all_imported,
             COALESCE(SUM(
                 CASE WHEN (e.payload->>'auto_applied') ~ '^-?[0-9]+$'
                      THEN (e.payload->>'auto_applied')::bigint ELSE 0 END
             ), 0)::bigint AS all_auto_applied,
             COALESCE(SUM(
                 CASE WHEN (e.payload->>'merchant_applied') ~ '^-?[0-9]+$'
                      THEN (e.payload->>'merchant_applied')::bigint ELSE 0 END
             ), 0)::bigint AS all_merchant_applied,
             AVG(
                 CASE WHEN (e.payload->>'auto_handled_pct') ~ '^-?[0-9]+(\\.[0-9]+)?$'
                      THEN (e.payload->>'auto_handled_pct')::double precision ELSE 0.0 END
             ) AS all_avg_auto_pct,

             COUNT(*) FILTER (WHERE e.created_at >= $1)::bigint AS recent_imports,
             COALESCE(SUM(
                 CASE WHEN (e.payload->>'imported_count') ~ '^-?[0-9]+$'
                      THEN (e.payload->>'imported_count')::bigint ELSE 0 END
             ) FILTER (WHERE e.created_at >= $1), 0)::bigint AS recent_imported,
             COALESCE(SUM(
                 CASE WHEN (e.payload->>'auto_applied') ~ '^-?[0-9]+$'
                      THEN (e.payload->>'auto_applied')::bigint ELSE 0 END
             ) FILTER (WHERE e.created_at >= $1), 0)::bigint AS recent_auto_applied,
             COALESCE(SUM(
                 CASE WHEN (e.payload->>'merchant_applied') ~ '^-?[0-9]+$'
                      THEN (e.payload->>'merchant_applied')::bigint ELSE 0 END
             ) FILTER (WHERE e.created_at >= $1), 0)::bigint AS recent_merchant_applied,
             AVG(
                 CASE WHEN (e.payload->>'auto_handled_pct') ~ '^-?[0-9]+(\\.[0-9]+)?$'
                      THEN (e.payload->>'auto_handled_pct')::double precision ELSE 0.0 END
             ) FILTER (WHERE e.created_at >= $1) AS recent_avg_auto_pct,

             MAX(e.created_at) FILTER (
                 WHERE jsonb_typeof(e.payload->'pending_count') = 'number'
                   AND (e.payload->>'pending_count')::numeric = 0
             ) AS last_inbox_zero_at,
             MAX(e.created_at) AS last_import_at
         FROM events e
         WHERE e.kind = 'import_completed'",
    )
    .bind(since_30d)
    .fetch_one(&mut **tx)
    .await?;

    let all_imports: i64 = event_row.get("all_imports");
    let all_time = if all_imports == 0 {
        ImportWindowStats::default()
    } else {
        let avg: Option<f64> = event_row.get("all_avg_auto_pct");
        ImportWindowStats {
            imports: all_imports,
            imported: event_row.get("all_imported"),
            auto_applied: event_row.get("all_auto_applied"),
            merchant_applied: event_row.get("all_merchant_applied"),
            avg_auto_pct: round_one_decimal(avg.unwrap_or(0.0)),
        }
    };

    let recent_imports: i64 = event_row.get("recent_imports");
    let last_30d = if recent_imports == 0 {
        ImportWindowStats::default()
    } else {
        let avg: Option<f64> = event_row.get("recent_avg_auto_pct");
        ImportWindowStats {
            imports: recent_imports,
            imported: event_row.get("recent_imported"),
            auto_applied: event_row.get("recent_auto_applied"),
            merchant_applied: event_row.get("recent_merchant_applied"),
            avg_auto_pct: round_one_decimal(avg.unwrap_or(0.0)),
        }
    };

    let last_inbox_zero_at: Option<DateTime<Utc>> = event_row.get("last_inbox_zero_at");
    let last_import_at: Option<DateTime<Utc>> = event_row.get("last_import_at");

    let inbox_row = sqlx::query(
        "SELECT
             COUNT(*)::bigint AS total_transactions,
             COUNT(*) FILTER (WHERE status = 'pending')::bigint AS pending_count
         FROM imported_transactions",
    )
    .fetch_one(&mut **tx)
    .await?;

    let total_transactions: i64 = inbox_row.get("total_transactions");
    let pending_count: i64 = inbox_row.get("pending_count");
    let current = build_current_inbox_stats(pending_count, total_transactions);

    Ok(AutomationStats {
        last_30d,
        all_time,
        current,
        last_inbox_zero_at,
        last_import_at,
    })
}
