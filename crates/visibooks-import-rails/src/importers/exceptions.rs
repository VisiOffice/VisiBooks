//! Imports Rails exception dismissals (`books_exception_dismissals`),
//! sightings (`books_exception_sightings`), and daily health snapshots
//! (`books_health_snapshots`) for a company (issue #108).
//!
//! - Maps polymorphic `(resource_type, resource_id)` pairs from Rails class
//!   names (`"Books::Contact"`, `"Books::Bill"`, etc.) to canonical VisiBooks
//!   resource types and resolves `resource_id` through `import_id_map`. Rows
//!   referencing retired Rails models (e.g. `Books::PayrollRun`) or unimported
//!   records are flagged and skipped without aborting the company import.
//! - Maps `user_id` through `users`; missing users are flagged and imported
//!   with `created_by_id = NULL`.
//! - Preserves `created_at`, `updated_at`, `first_seen_at`, `last_seen_at`,
//!   and historical `category_counts` JSONB.
//! - Records IDs in `import_id_map` for idempotent re-runs.

use std::collections::HashMap;

use chrono::{DateTime, Duration, NaiveDate, Utc};
use serde_json::Value;
use sqlx::Row;
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::exceptions::{
    DEFAULT_SNOOZE_DAYS, DismissalAction, ExceptionCategory, ExceptionResourceType, MAX_REASON_CHARS,
};
use visibooks_store::events::ActorKind;
use visibooks_store::exceptions::{
    self as store_exc, ImportDismissal, ImportHealthSnapshot, ImportSighting,
};
use visibooks_store::new_id;

use crate::ImportContext;
use crate::importers::people::RAILS_TABLE_USERS;
use crate::importers::{BoxFuture, TableImporter};
use crate::report::TableOutcome;

pub const RAILS_TABLE_EXCEPTION_DISMISSALS: &str = "books_exception_dismissals";
pub const RAILS_TABLE_EXCEPTION_SIGHTINGS: &str = "books_exception_sightings";
pub const RAILS_TABLE_HEALTH_SNAPSHOTS: &str = "books_health_snapshots";

async fn resolve_polymorphic_resource(
    cx: &mut ImportContext,
    cache: &mut HashMap<&'static str, HashMap<i64, Uuid>>,
    raw_type: Option<&str>,
    raw_id: Option<i64>,
) -> anyhow::Result<Result<(Option<String>, Option<Uuid>), (&'static str, String)>> {
    match (raw_type.map(str::trim).filter(|s| !s.is_empty()), raw_id) {
        (None, None) => Ok(Ok((None, None))),
        (Some(_), None) | (None, Some(_)) => Ok(Err((
            "mismatched_resource_pair",
            "only one of resource_type / resource_id was set".to_owned(),
        ))),
        (Some(rt), Some(rid)) => {
            let Some((canonical, rails_table)) = ExceptionResourceType::from_rails_type(rt) else {
                return Ok(Err((
                    "unsupported_resource_type",
                    format!("retired or unknown Rails resource_type {rt:?}"),
                )));
            };
            if !cache.contains_key(rails_table) {
                let loaded = cx.load_id_map(rails_table).await?;
                cache.insert(rails_table, loaded);
            }
            let Some(&mapped_uuid) = cache.get(rails_table).and_then(|m| m.get(&rid)) else {
                return Ok(Err((
                    "unmapped_resource_id",
                    format!("{rt}#{rid} was not found in import_id_map({rails_table})"),
                )));
            };
            Ok(Ok((Some(canonical.as_str().to_owned()), Some(mapped_uuid))))
        }
    }
}

// ── books_exception_dismissals ───────────────────────────────────────────────

pub struct ExceptionDismissalsImporter;

impl TableImporter for ExceptionDismissalsImporter {
    fn table_name(&self) -> &'static str {
        RAILS_TABLE_EXCEPTION_DISMISSALS
    }

    fn import<'a>(&'a self, cx: &'a mut ImportContext) -> BoxFuture<'a, anyhow::Result<TableOutcome>> {
        Box::pin(async move {
            let mut outcome = TableOutcome::new(RAILS_TABLE_EXCEPTION_DISMISSALS);
            if !cx.rails_table_exists(RAILS_TABLE_EXCEPTION_DISMISSALS).await? {
                return Ok(outcome);
            }

            let rows = sqlx::query(
                "SELECT id,
                        category,
                        resource_type,
                        resource_id,
                        action,
                        reason,
                        snooze_until,
                        user_id,
                        created_at::timestamptz AS created_at,
                        updated_at::timestamptz AS updated_at
                 FROM books_exception_dismissals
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

            let existing_map = cx.load_id_map(RAILS_TABLE_EXCEPTION_DISMISSALS).await?;
            let users_map = cx.load_id_map(RAILS_TABLE_USERS).await?;
            let mut resource_cache: HashMap<&'static str, HashMap<i64, Uuid>> = HashMap::new();

            for row in rows {
                let rails_id: i64 = row.get("id");
                let raw_category: String = row.get("category");
                let raw_resource_type: Option<String> = row.get("resource_type");
                let raw_resource_id: Option<i64> = row.get("resource_id");
                let raw_action: i32 = row.get("action");
                let raw_reason: Option<String> = row.get("reason");
                let raw_snooze_until: Option<NaiveDate> = row.get("snooze_until");
                let rails_user_id: i64 = row.get("user_id");
                let created_at: DateTime<Utc> = row.get("created_at");
                let updated_at: DateTime<Utc> = row.get("updated_at");

                let Some(category) = ExceptionCategory::parse(&raw_category) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "retired_or_unknown_category",
                        format!(
                            "Rails exception_dismissal {rails_id} has retired/unknown category {raw_category:?}; skipped"
                        ),
                    );
                    continue;
                };

                let Some(action) = DismissalAction::from_rails_enum(raw_action) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "unknown_action",
                        format!("Rails exception_dismissal {rails_id} has unknown action {raw_action}; skipped"),
                    );
                    continue;
                };

                let (resource_type, resource_id) = match resolve_polymorphic_resource(
                    cx,
                    &mut resource_cache,
                    raw_resource_type.as_deref(),
                    raw_resource_id,
                )
                .await?
                {
                    Ok(pair) => pair,
                    Err((code, msg)) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            code,
                            format!("Rails exception_dismissal {rails_id}: {msg}; skipped"),
                        );
                        continue;
                    }
                };

                let mut reason = raw_reason
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|s| s.chars().take(MAX_REASON_CHARS).collect::<String>());

                if action == DismissalAction::Dismissed && category.requires_reason_on_dismiss() && reason.is_none() {
                    outcome.flag(
                        rails_id,
                        "missing_required_reason_defaulted",
                        format!(
                            "Rails exception_dismissal {rails_id} for {} had blank reason; defaulted",
                            category.as_str()
                        ),
                    );
                    reason = Some("Imported from Rails without recorded reason".to_owned());
                }

                let snooze_until = match action {
                    DismissalAction::Snoozed => match raw_snooze_until {
                        Some(d) => Some(d),
                        None => {
                            let fallback = created_at.date_naive() + Duration::days(DEFAULT_SNOOZE_DAYS);
                            outcome.flag(
                                rails_id,
                                "missing_snooze_until_defaulted",
                                format!(
                                    "Rails snoozed exception_dismissal {rails_id} had null snooze_until; defaulted to {fallback}"
                                ),
                            );
                            Some(fallback)
                        }
                    },
                    DismissalAction::Dismissed => None,
                };

                let created_by_id = match users_map.get(&rails_user_id).copied() {
                    Some(uid) => Some(uid),
                    None => {
                        outcome.flag(
                            rails_id,
                            "missing_user",
                            format!(
                                "Rails exception_dismissal {rails_id} references unimported user_id {rails_user_id}; imported with null actor"
                            ),
                        );
                        None
                    }
                };

                let target_id = existing_map.get(&rails_id).copied().unwrap_or_else(new_id);
                let (saved_id, upsert) = store_exc::import_dismissal(
                    &mut cx.target_tx,
                    cx.company_id,
                    target_id,
                    &ImportDismissal {
                        category: category.as_str(),
                        resource_type: resource_type.as_deref(),
                        resource_id,
                        action,
                        reason: reason.as_deref(),
                        snooze_until,
                        created_by_kind: ActorKind::Person,
                        created_by_id,
                        created_at,
                        updated_at,
                    },
                )
                .await?;

                cx.record_id(RAILS_TABLE_EXCEPTION_DISMISSALS, rails_id, saved_id)
                    .await?;
                outcome.record_upsert(upsert);
            }

            Ok(outcome)
        })
    }
}

// ── books_exception_sightings ────────────────────────────────────────────────

pub struct ExceptionSightingsImporter;

impl TableImporter for ExceptionSightingsImporter {
    fn table_name(&self) -> &'static str {
        RAILS_TABLE_EXCEPTION_SIGHTINGS
    }

    fn import<'a>(&'a self, cx: &'a mut ImportContext) -> BoxFuture<'a, anyhow::Result<TableOutcome>> {
        Box::pin(async move {
            let mut outcome = TableOutcome::new(RAILS_TABLE_EXCEPTION_SIGHTINGS);
            if !cx.rails_table_exists(RAILS_TABLE_EXCEPTION_SIGHTINGS).await? {
                return Ok(outcome);
            }

            let rows = sqlx::query(
                "SELECT id,
                        category,
                        resource_type,
                        resource_id,
                        first_seen_at::timestamptz AS first_seen_at,
                        last_seen_at::timestamptz AS last_seen_at,
                        created_at::timestamptz AS created_at,
                        updated_at::timestamptz AS updated_at
                 FROM books_exception_sightings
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

            let existing_map = cx.load_id_map(RAILS_TABLE_EXCEPTION_SIGHTINGS).await?;
            let mut resource_cache: HashMap<&'static str, HashMap<i64, Uuid>> = HashMap::new();

            for row in rows {
                let rails_id: i64 = row.get("id");
                let raw_category: String = row.get("category");
                let raw_resource_type: Option<String> = row.get("resource_type");
                let raw_resource_id: Option<i64> = row.get("resource_id");
                let first_seen_at: DateTime<Utc> = row.get("first_seen_at");
                let mut last_seen_at: DateTime<Utc> = row.get("last_seen_at");
                let created_at: DateTime<Utc> = row.get("created_at");
                let updated_at: DateTime<Utc> = row.get("updated_at");

                let category = raw_category.trim();
                if category.is_empty() || category.chars().count() > 100 {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "invalid_category",
                        format!("Rails exception_sighting {rails_id} has invalid category {raw_category:?}; skipped"),
                    );
                    continue;
                }

                let (resource_type, resource_id) = match resolve_polymorphic_resource(
                    cx,
                    &mut resource_cache,
                    raw_resource_type.as_deref(),
                    raw_resource_id,
                )
                .await?
                {
                    Ok(pair) => pair,
                    Err((code, msg)) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            code,
                            format!("Rails exception_sighting {rails_id}: {msg}; skipped"),
                        );
                        continue;
                    }
                };

                if last_seen_at < first_seen_at {
                    outcome.flag(
                        rails_id,
                        "last_seen_before_first_seen_clamped",
                        format!(
                            "Rails exception_sighting {rails_id} had last_seen_at < first_seen_at; clamped to first_seen_at"
                        ),
                    );
                    last_seen_at = first_seen_at;
                }

                let target_id = existing_map.get(&rails_id).copied().unwrap_or_else(new_id);
                let (saved_id, upsert) = store_exc::import_sighting(
                    &mut cx.target_tx,
                    cx.company_id,
                    target_id,
                    &ImportSighting {
                        category,
                        resource_type: resource_type.as_deref(),
                        resource_id,
                        first_seen_at,
                        last_seen_at,
                        created_at,
                        updated_at,
                    },
                )
                .await?;

                cx.record_id(RAILS_TABLE_EXCEPTION_SIGHTINGS, rails_id, saved_id)
                    .await?;
                outcome.record_upsert(upsert);
            }

            Ok(outcome)
        })
    }
}

// ── books_health_snapshots ───────────────────────────────────────────────────

pub struct HealthSnapshotsImporter;

impl TableImporter for HealthSnapshotsImporter {
    fn table_name(&self) -> &'static str {
        RAILS_TABLE_HEALTH_SNAPSHOTS
    }

    fn import<'a>(&'a self, cx: &'a mut ImportContext) -> BoxFuture<'a, anyhow::Result<TableOutcome>> {
        Box::pin(async move {
            let mut outcome = TableOutcome::new(RAILS_TABLE_HEALTH_SNAPSHOTS);
            if !cx.rails_table_exists(RAILS_TABLE_HEALTH_SNAPSHOTS).await? {
                return Ok(outcome);
            }

            let rows = sqlx::query(
                "SELECT id,
                        snapshot_date,
                        health_score,
                        critical_count,
                        warning_count,
                        info_count,
                        total_count,
                        category_counts,
                        overdue_ar_total_minor,
                        created_at::timestamptz AS created_at,
                        updated_at::timestamptz AS updated_at
                 FROM books_health_snapshots
                 WHERE owner_type = $1 AND owner_id = $2
                 ORDER BY snapshot_date ASC, id ASC",
            )
            .bind(cx.rails_owner_type)
            .bind(cx.rails_company_id)
            .fetch_all(&mut *cx.rails_tx)
            .await?;

            if rows.is_empty() {
                return Ok(outcome);
            }

            let existing_map = cx.load_id_map(RAILS_TABLE_HEALTH_SNAPSHOTS).await?;

            for row in rows {
                let rails_id: i64 = row.get("id");
                let snapshot_date: NaiveDate = row.get("snapshot_date");
                let raw_score: i32 = row.get("health_score");
                let raw_critical: i32 = row.get("critical_count");
                let raw_warning: i32 = row.get("warning_count");
                let raw_info: i32 = row.get("info_count");
                let raw_total: i32 = row.get("total_count");
                let raw_category_counts: Value = row.get("category_counts");
                let raw_overdue_ar: Option<i64> = row.get("overdue_ar_total_minor");
                let created_at: DateTime<Utc> = row.get("created_at");
                let updated_at: DateTime<Utc> = row.get("updated_at");

                if raw_critical < 0 || raw_warning < 0 || raw_info < 0 || raw_total < 0 {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "negative_counts",
                        format!("Rails health_snapshot {rails_id} has negative severity counts; skipped"),
                    );
                    continue;
                }

                let health_score = if (0..=100).contains(&raw_score) {
                    raw_score
                } else {
                    let clamped = raw_score.clamp(0, 100);
                    outcome.flag(
                        rails_id,
                        "health_score_clamped",
                        format!("Rails health_snapshot {rails_id} had out-of-range health_score {raw_score}; clamped to {clamped}"),
                    );
                    clamped
                };

                let category_counts = if raw_category_counts.is_object() {
                    raw_category_counts
                } else {
                    outcome.flag(
                        rails_id,
                        "invalid_category_counts_defaulted",
                        format!("Rails health_snapshot {rails_id} had non-object category_counts; defaulted to {{}}"),
                    );
                    serde_json::json!({})
                };

                let overdue_ar_cents = Cents(raw_overdue_ar.unwrap_or(0).max(0));
                let target_id = existing_map.get(&rails_id).copied().unwrap_or_else(new_id);
                let (saved_id, upsert) = store_exc::import_health_snapshot(
                    &mut cx.target_tx,
                    cx.company_id,
                    target_id,
                    &ImportHealthSnapshot {
                        snapshot_date,
                        health_score,
                        critical_count: raw_critical,
                        warning_count: raw_warning,
                        info_count: raw_info,
                        total_count: raw_total,
                        category_counts: &category_counts,
                        overdue_ar_total_cents: overdue_ar_cents,
                        created_at,
                        updated_at,
                    },
                )
                .await?;

                cx.record_id(RAILS_TABLE_HEALTH_SNAPSHOTS, rails_id, saved_id)
                    .await?;
                outcome.record_upsert(upsert);
            }

            Ok(outcome)
        })
    }
}
