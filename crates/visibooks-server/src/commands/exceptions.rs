//! Command handlers for:
//! - `report.exceptions`, `report.health_digest`, `report.exception_trends`,
//!   `report.process_insights`
//! - `exception_dismissal.list`, `exception_dismissal.create`,
//!   `exception_dismissal.delete`
//! - `health_snapshot.capture`, `health_snapshot.list`
//!
//! Sighting persistence decision (issue #108):
//! `report.exceptions` is a strict `RiskTier::Read` command and NEVER mutates
//! the database. Sightings are recorded and updated by `health_snapshot.capture`
//! (both when invoked directly and when driven daily by
//! [`crate::health_snapshot_worker::HealthSnapshotWorker`]); `report.exceptions`
//! reads existing `exception_sightings` rows to report `first_seen_at`,
//! `last_seen_at`, and `exception_age_days`.

use chrono::{DateTime, Duration, NaiveDate, TimeZone, Utc};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;
use visibooks_domain::ar_aging::{self as domain_ar_aging, AgingDateBasis};
use visibooks_domain::balance_check as domain_balance_check;
use visibooks_domain::exceptions::{
    self as domain_exc, DRAFT_JE_STALE_AFTER_DAYS, DismissalAction, ExceptionTrendsReport, ExceptionsInputs,
    ExceptionsReport, HealthSnapshotData, WeeklyHealthDigestPayload,
};
use visibooks_domain::feed_health as domain_feed_health;
use visibooks_domain::receipt_coverage::DEFAULT_WINDOW_DAYS;
use visibooks_store::Tx;
use visibooks_store::ar_aging::{self as store_ar_aging, ArAgingQueryFilter};
use visibooks_store::balance_checks as store_balance_checks;
use visibooks_store::events::ActorKind;
use visibooks_store::exceptions as store_exc;
use visibooks_store::feed_health as store_feed_health;
use visibooks_store::receipt_coverage as store_receipt_coverage;
use visibooks_store::reports as store_reports;

use super::{CommandError, Cx, parse};
use crate::Actor;

fn resolve_as_of(requested: Option<NaiveDate>, now: DateTime<Utc>) -> Result<NaiveDate, CommandError> {
    let today = now.date_naive();
    let as_of = requested.unwrap_or(today);
    if as_of > today {
        return Err(CommandError::refused(
            "future_date",
            format!("as_of date ({as_of}) cannot be in the future (today is {today})"),
        ));
    }
    Ok(as_of)
}

fn effective_now_for_as_of(as_of: NaiveDate, now: DateTime<Utc>) -> DateTime<Utc> {
    if as_of == now.date_naive() {
        now
    } else {
        let ndt = as_of
            .and_hms_opt(23, 59, 59)
            .expect("23:59:59 is always a valid NaiveTime");
        Utc.from_utc_datetime(&ndt)
    }
}

/// Evaluates the full exceptions queue for one company as of `as_of` without
/// mutating any database tables.
pub async fn evaluate_exceptions_for_company(
    tx: &mut Tx,
    company_id: Uuid,
    as_of: NaiveDate,
    now: DateTime<Utc>,
) -> Result<ExceptionsReport, CommandError> {
    let eff_now = effective_now_for_as_of(as_of, now);

    // 1. AR aging (reused directly from store::ar_aging + domain::ar_aging)
    let ar_loaded = store_ar_aging::load_ar_aging_inputs(tx, company_id, as_of, &ArAgingQueryFilter::default()).await?;
    let ar_report = domain_ar_aging::compute_ar_aging(ar_loaded.as_domain_input(as_of, AgingDateBasis::DueDate))
        .map_err(|e| CommandError::Internal(e.into()))?;
    let pending_stripe_contacts = store_exc::load_pending_stripe_contact_ids(tx, as_of).await?;

    // 2. Open payable bills across all currencies as of `as_of`
    let open_bills = store_exc::load_open_bills_for_exceptions(tx, as_of).await?;

    // 3. Feed health (reused directly from store::feed_health + domain::feed_health)
    let drift_inputs = store_feed_health::load_balance_drift_inputs(tx).await?;
    let unavailable_inputs = store_feed_health::load_balance_check_unavailable_inputs(tx).await?;
    let conn_inputs = store_feed_health::load_connection_health_inputs(tx).await?;
    let bank_balance_drift = domain_feed_health::evaluate_bank_balance_drift(&drift_inputs, eff_now);
    let balance_check_unavailable = domain_feed_health::evaluate_balance_check_unavailable(&unavailable_inputs);
    let disconnected_feeds = domain_feed_health::evaluate_disconnected_feeds(&conn_inputs, eff_now);

    // 4. Pending bank rows, stale drafts, scheduled invoices/entries, reconciliations, assets
    let pending_bank_txns = store_exc::load_pending_bank_txn_groups(tx, as_of).await?;
    let draft_cutoff = eff_now - Duration::days(DRAFT_JE_STALE_AFTER_DAYS);
    let stale_draft_entries = store_exc::load_stale_draft_journal_entries(tx, draft_cutoff).await?;
    let overdue_scheduled_invoices = store_exc::load_overdue_scheduled_invoices(tx, as_of).await?;
    let overdue_scheduled_entries = store_exc::load_overdue_scheduled_entries(tx, as_of).await?;
    let invalidated_reconciliations = store_exc::load_invalidated_reconciliations(tx).await?;
    let out_of_sync_assets = store_exc::load_out_of_sync_assets(tx, as_of).await?;
    let receipt_coverage =
        store_receipt_coverage::evaluate_for_company(tx, company_id, as_of, DEFAULT_WINDOW_DAYS).await?;

    // Recorded statement / feed-sync balance check mismatches through `as_of`
    let bc_inputs = store_balance_checks::load_for_evaluation(tx, Some(as_of)).await?;
    let balance_check_mismatches = if let Some(max_date) = bc_inputs.iter().map(|c| c.check_date).max() {
        let lines = store_reports::posted_lines_as_of(tx, max_date, None).await?;
        domain_balance_check::evaluate_balance_check_mismatches(&bc_inputs, &lines)
    } else {
        Vec::new()
    };

    // Totals only ever add amounts in the company's functional currency.
    let functional_currency = visibooks_store::access::get_company(tx, company_id)
        .await?
        .map(|c| c.base_currency)
        .ok_or(CommandError::NotFound("company"))?;

    // 5. Active dismissals & existing sightings (read-only)
    let active_dismissals = store_exc::list_active_dismissal_keys(tx, as_of).await?;
    let sightings = store_exc::list_sightings_map(tx).await?;

    Ok(domain_exc::build_exceptions_report(&ExceptionsInputs {
        as_of,
        now,
        functional_currency: &functional_currency,
        ar_aging: &ar_report,
        pending_stripe_contact_ids: &pending_stripe_contacts,
        open_bills: &open_bills,
        bank_balance_drift: &bank_balance_drift,
        balance_check_unavailable: &balance_check_unavailable,
        disconnected_feeds: &disconnected_feeds,
        pending_bank_txns: &pending_bank_txns,
        stale_draft_entries: &stale_draft_entries,
        overdue_scheduled_invoices: &overdue_scheduled_invoices,
        overdue_scheduled_entries: &overdue_scheduled_entries,
        invalidated_reconciliations: &invalidated_reconciliations,
        out_of_sync_assets: &out_of_sync_assets,
        active_dismissals: &active_dismissals,
        sightings: &sightings,
        missing_receipt_backup: &receipt_coverage.exception_items,
        balance_check_mismatches: &balance_check_mismatches,
    }))
}

async fn load_trends_for_company(
    tx: &mut Tx,
    days: i64,
    as_of: NaiveDate,
    now: DateTime<Utc>,
) -> Result<ExceptionTrendsReport, CommandError> {
    let from_date = as_of - Duration::days(days);
    let snap_rows = store_exc::list_health_snapshots(tx, from_date, as_of).await?;
    let snapshots: Vec<HealthSnapshotData> = snap_rows
        .iter()
        .map(store_exc::HealthSnapshotRow::as_domain_data)
        .collect();

    let eff_now = effective_now_for_as_of(as_of, now);
    let sightings = store_exc::list_sightings_last_seen_since(tx, eff_now - Duration::days(days)).await?;

    Ok(domain_exc::compute_exception_trends(
        &snapshots, &sightings, days, as_of, now,
    ))
}

/// Builds the structured weekly health digest payload for one company, consumed
/// by `digest.send_weekly_health` and `WeeklyHealthDigestWorker` (#111 / #126).
pub async fn build_weekly_health_digest_for_company(
    tx: &mut Tx,
    company_id: Uuid,
    company_name: impl Into<String>,
    now: DateTime<Utc>,
) -> Result<WeeklyHealthDigestPayload, CommandError> {
    let as_of = now.date_naive();
    let exceptions = evaluate_exceptions_for_company(tx, company_id, as_of, now).await?;
    let trends_7d = load_trends_for_company(tx, 7, as_of, now).await?;
    Ok(domain_exc::build_weekly_health_digest(
        company_name,
        &exceptions,
        &trends_7d,
        now,
    ))
}

// ── Report handlers (called from commands/report.rs) ─────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ExceptionsReportInput {
    as_of: Option<NaiveDate>,
}

pub(crate) async fn report_exceptions(cx: &mut Cx<'_>, input: Value) -> Result<Value, CommandError> {
    let parsed: ExceptionsReportInput = parse(input)?;
    let as_of = resolve_as_of(parsed.as_of, cx.now)?;
    let report = evaluate_exceptions_for_company(&mut cx.tx, cx.company_id, as_of, cx.now).await?;
    serde_json::to_value(report).map_err(|e| CommandError::Internal(e.into()))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct WindowedReportInput {
    as_of: Option<NaiveDate>,
    days: Option<i64>,
}

pub(crate) async fn report_health_digest(cx: &mut Cx<'_>, input: Value) -> Result<Value, CommandError> {
    let parsed: WindowedReportInput = parse(input)?;
    let as_of = resolve_as_of(parsed.as_of, cx.now)?;
    let days = domain_exc::validate_trend_days(parsed.days).map_err(CommandError::Invalid)?;

    let exceptions = evaluate_exceptions_for_company(&mut cx.tx, cx.company_id, as_of, cx.now).await?;
    let trends = load_trends_for_company(&mut cx.tx, days, as_of, cx.now).await?;
    let digest = domain_exc::compute_health_digest(&exceptions, &trends);
    serde_json::to_value(digest).map_err(|e| CommandError::Internal(e.into()))
}

pub(crate) async fn report_exception_trends(cx: &mut Cx<'_>, input: Value) -> Result<Value, CommandError> {
    let parsed: WindowedReportInput = parse(input)?;
    let as_of = resolve_as_of(parsed.as_of, cx.now)?;
    let days = domain_exc::validate_trend_days(parsed.days).map_err(CommandError::Invalid)?;

    let trends = load_trends_for_company(&mut cx.tx, days, as_of, cx.now).await?;
    serde_json::to_value(trends).map_err(|e| CommandError::Internal(e.into()))
}

pub(crate) async fn report_process_insights(cx: &mut Cx<'_>, input: Value) -> Result<Value, CommandError> {
    let parsed: WindowedReportInput = parse(input)?;
    let as_of = resolve_as_of(parsed.as_of, cx.now)?;
    let days = domain_exc::validate_trend_days(parsed.days).map_err(CommandError::Invalid)?;

    let from_date = as_of - Duration::days(days);
    let snap_rows = store_exc::list_health_snapshots(&mut cx.tx, from_date, as_of).await?;
    let snapshots: Vec<HealthSnapshotData> = snap_rows
        .iter()
        .map(store_exc::HealthSnapshotRow::as_domain_data)
        .collect();

    let eff_now = effective_now_for_as_of(as_of, cx.now);
    let sightings = store_exc::list_sightings_first_seen_since(&mut cx.tx, eff_now - Duration::days(days)).await?;
    let exceptions = evaluate_exceptions_for_company(&mut cx.tx, cx.company_id, as_of, cx.now).await?;

    let insights = domain_exc::compute_process_insights(&snapshots, &sightings, &exceptions, days, as_of, eff_now);
    serde_json::to_value(insights).map_err(|e| CommandError::Internal(e.into()))
}

// ── exception_dismissal.* handlers ───────────────────────────────────────────

pub async fn run_dismissal(cx: &mut Cx<'_>, name: &str, input: Value) -> Result<Value, CommandError> {
    match name {
        "exception_dismissal.list" => dismissal_list(cx, parse(input)?).await,
        "exception_dismissal.create" => dismissal_create(cx, parse(input)?).await,
        "exception_dismissal.delete" => dismissal_delete(cx, parse(input)?).await,
        _ => Err(CommandError::Unknown(name.to_owned())),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DismissalListInput {
    #[serde(default)]
    include_expired: bool,
}

async fn dismissal_list(cx: &mut Cx<'_>, input: DismissalListInput) -> Result<Value, CommandError> {
    let active_as_of = if input.include_expired {
        None
    } else {
        Some(cx.now.date_naive())
    };
    let dismissals = store_exc::list_dismissals(&mut cx.tx, active_as_of).await?;
    Ok(json!({ "dismissals": dismissals }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DismissalCreateInput {
    category: String,
    action: DismissalAction,
    resource_type: Option<String>,
    resource_id: Option<Uuid>,
    reason: Option<String>,
    snooze_until: Option<NaiveDate>,
}

async fn dismissal_create(cx: &mut Cx<'_>, input: DismissalCreateInput) -> Result<Value, CommandError> {
    let today = cx.now.date_naive();
    let validated = domain_exc::validate_dismissal(
        &input.category,
        input.resource_type.as_deref(),
        input.resource_id,
        input.action,
        input.reason.as_deref(),
        input.snooze_until,
        today,
    )
    .map_err(|err| {
        if err.is_refusal() {
            CommandError::refused(err.code(), err.to_string())
        } else {
            CommandError::Invalid(err.to_string())
        }
    })?;

    let (actor_kind, actor_id) = match cx.actor {
        Actor::Person { person_id } => (ActorKind::Person, Some(*person_id)),
        Actor::Agent { key_id, .. } => (ActorKind::Agent, Some(*key_id)),
        Actor::System => (ActorKind::System, None),
    };

    let (saved, created) =
        store_exc::upsert_dismissal(&mut cx.tx, cx.company_id, &validated, actor_kind, actor_id, cx.now).await?;

    let event_kind = if created {
        "exception_dismissal.created"
    } else {
        "exception_dismissal.updated"
    };
    cx.emit(
        event_kind,
        Some(saved.id),
        json!({
            "id": saved.id,
            "category": saved.category,
            "resource_type": saved.resource_type,
            "resource_id": saved.resource_id,
            "action": saved.action,
            "reason": saved.reason,
            "snooze_until": saved.snooze_until,
        }),
    )
    .await?;

    Ok(json!({
        "dismissal": saved,
        "created": created,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DismissalDeleteInput {
    id: Uuid,
}

async fn dismissal_delete(cx: &mut Cx<'_>, input: DismissalDeleteInput) -> Result<Value, CommandError> {
    let deleted = store_exc::delete_dismissal(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("exception_dismissal"))?;

    cx.emit(
        "exception_dismissal.deleted",
        Some(deleted.id),
        json!({
            "id": deleted.id,
            "category": deleted.category,
            "resource_type": deleted.resource_type,
            "resource_id": deleted.resource_id,
            "action": deleted.action,
        }),
    )
    .await?;

    Ok(json!({
        "deleted": true,
        "id": deleted.id,
    }))
}

// ── health_snapshot.* handlers ───────────────────────────────────────────────

pub async fn run_health_snapshot(cx: &mut Cx<'_>, name: &str, input: Value) -> Result<Value, CommandError> {
    match name {
        "health_snapshot.capture" => snapshot_capture(cx, parse(input)?).await,
        "health_snapshot.list" => snapshot_list(cx, parse(input)?).await,
        _ => Err(CommandError::Unknown(name.to_owned())),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SnapshotCaptureInput {
    as_of: Option<NaiveDate>,
}

async fn snapshot_capture(cx: &mut Cx<'_>, input: SnapshotCaptureInput) -> Result<Value, CommandError> {
    let as_of = resolve_as_of(input.as_of, cx.now)?;
    let eff_now = effective_now_for_as_of(as_of, cx.now);

    let report = evaluate_exceptions_for_company(&mut cx.tx, cx.company_id, as_of, cx.now).await?;
    let sightings_recorded =
        store_exc::upsert_sightings(&mut cx.tx, cx.company_id, &report.items, eff_now, cx.now).await?;
    let snapshot_data = domain_exc::build_snapshot_data(&report, as_of);
    let (snapshot, created) =
        store_exc::upsert_health_snapshot(&mut cx.tx, cx.company_id, &snapshot_data, cx.now).await?;

    cx.emit(
        "health_snapshot.captured",
        Some(snapshot.id),
        json!({
            "id": snapshot.id,
            "snapshot_date": snapshot.snapshot_date,
            "health_score": snapshot.health_score,
            "critical_count": snapshot.critical_count,
            "warning_count": snapshot.warning_count,
            "info_count": snapshot.info_count,
            "total_count": snapshot.total_count,
            "overdue_ar_total_cents": snapshot.overdue_ar_total_cents,
            "sightings_recorded": sightings_recorded,
            "created": created,
        }),
    )
    .await?;

    Ok(json!({
        "snapshot": snapshot,
        "sightings_recorded": sightings_recorded,
        "created": created,
    }))
}

async fn snapshot_list(cx: &mut Cx<'_>, input: WindowedReportInput) -> Result<Value, CommandError> {
    let as_of = resolve_as_of(input.as_of, cx.now)?;
    let days = domain_exc::validate_trend_days(input.days).map_err(CommandError::Invalid)?;
    let from_date = as_of - Duration::days(days);
    let snapshots = store_exc::list_health_snapshots(&mut cx.tx, from_date, as_of).await?;

    Ok(json!({
        "snapshots": snapshots,
        "from": from_date,
        "to": as_of,
    }))
}
