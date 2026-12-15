use std::future::Future;
use std::pin::Pin;

use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;
use visibooks_domain::invariants::Severity;
use visibooks_domain::period::{self, PeriodStatus};
use visibooks_store::Tx;
use visibooks_store::periods::{self, Period, PeriodError};
use visibooks_store::{access, journal};

use super::{CommandError, Cx, parse};

/// A blocker returned by a [`CloseCheck`] that refuses closing a period.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CloseBlocker {
    /// Stable error code (e.g. `"reconciliation_incomplete"`, `"pending_transactions"`,
    /// `"draft_entries"`, `"ledger_invariant_failed"`).
    pub code: &'static str,
    /// Human-readable explanation of why the period cannot be closed.
    pub detail: String,
}

/// A gate checked before `period.close` transitions a period to `closed`.
///
/// Future areas that depend on features not built yet (reconciliations, bank
/// feeds, draft journal entries, ledger invariants) implement this trait and
/// register themselves in [`close_checks`].
pub trait CloseCheck: Send + Sync {
    fn name(&self) -> &'static str;

    fn check<'a>(
        &'a self,
        tx: &'a mut Tx,
        company_id: Uuid,
        period: &'a Period,
        now: DateTime<Utc>,
    ) -> Pin<Box<dyn Future<Output = Result<Option<CloseBlocker>, anyhow::Error>> + Send + 'a>>;
}

/// Refuses period close when any critical ledger invariant fails (or errors).
/// Warning-level invariant findings do not block close.
struct LedgerInvariantsCheck;

impl CloseCheck for LedgerInvariantsCheck {
    fn name(&self) -> &'static str {
        "ledger_invariants"
    }

    fn check<'a>(
        &'a self,
        tx: &'a mut Tx,
        company_id: Uuid,
        _period: &'a Period,
        now: DateTime<Utc>,
    ) -> Pin<Box<dyn Future<Output = Result<Option<CloseBlocker>, anyhow::Error>> + Send + 'a>> {
        Box::pin(async move {
            let entity_name = access::get_company(tx, company_id)
                .await?
                .map(|c| c.name)
                .unwrap_or_default();
            let report = crate::invariants::run_default_checks(tx, company_id, entity_name, now).await?;
            let critical: Vec<String> = report
                .failures
                .iter()
                .filter(|f| f.severity == Severity::Critical)
                .map(|f| format!("{}: {}", f.check, f.summary))
                .collect();
            if !critical.is_empty() {
                return Ok(Some(CloseBlocker {
                    code: "ledger_invariant_failed",
                    detail: format!("ledger invariant check(s) failed: {}", critical.join("; ")),
                }));
            }
            if !report.errored.is_empty() {
                let errored: Vec<String> = report
                    .errored
                    .iter()
                    .map(|e| format!("{}: {}", e.check, e.error))
                    .collect();
                return Ok(Some(CloseBlocker {
                    code: "ledger_invariant_failed",
                    detail: format!("ledger invariant check(s) could not run: {}", errored.join("; ")),
                }));
            }
            Ok(None)
        })
    }
}

/// Refuses period close while draft journal entries remain in the period.
struct DraftEntriesCheck;

impl CloseCheck for DraftEntriesCheck {
    fn name(&self) -> &'static str {
        "draft_entries"
    }

    fn check<'a>(
        &'a self,
        tx: &'a mut Tx,
        _company_id: Uuid,
        period: &'a Period,
        _now: DateTime<Utc>,
    ) -> Pin<Box<dyn Future<Output = Result<Option<CloseBlocker>, anyhow::Error>> + Send + 'a>> {
        Box::pin(async move {
            let count = journal::count_drafts_in_period(tx, period.id, period.start_date, period.end_date).await?;
            if count > 0 {
                let noun = if count == 1 { "entry" } else { "entries" };
                return Ok(Some(CloseBlocker {
                    code: "draft_entries",
                    detail: format!(
                        "{count} draft journal {noun} in period '{}' must be posted or deleted before closing",
                        period.name
                    ),
                }));
            }
            Ok(None)
        })
    }
}

/// Ordered list of close gates run by `period.close`.
///
/// Ledger invariants run first (books correctness before chores), followed by
/// open draft journal entries in the period. Reconciliations (#60) and pending
/// transactions (#50) will register here as they land.
pub fn close_checks() -> Vec<Box<dyn CloseCheck>> {
    vec![Box::new(LedgerInvariantsCheck), Box::new(DraftEntriesCheck)]
}

/// Runs `checks` in order and returns the first refusal, if any.
pub async fn run_close_checks(
    checks: &[Box<dyn CloseCheck>],
    tx: &mut Tx,
    company_id: Uuid,
    period: &Period,
    now: DateTime<Utc>,
) -> Result<(), CommandError> {
    for check in checks {
        if let Some(blocker) = check.check(tx, company_id, period, now).await? {
            return Err(CommandError::refused(blocker.code, blocker.detail));
        }
    }
    Ok(())
}

pub async fn run(cx: &mut Cx<'_>, name: &str, input: Value) -> Result<Value, CommandError> {
    match name {
        "period.list" => list(cx, parse(input)?).await,
        "period.get" => get(cx, parse(input)?).await,
        "period.create" => create(cx, parse(input)?).await,
        "period.update" => update(cx, parse(input)?).await,
        "period.delete" => delete(cx, parse(input)?).await,
        "period.close" => close(cx, parse(input)?).await,
        "period.reopen_impact" => reopen_impact(cx, parse(input)?).await,
        "period.reopen" => reopen(cx, parse(input)?).await,
        _ => Err(CommandError::Unknown(name.to_owned())),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct List {
    status: Option<PeriodStatus>,
}

async fn list(cx: &mut Cx<'_>, input: List) -> Result<Value, CommandError> {
    let rows = periods::list(&mut cx.tx, input.status).await?;
    Ok(json!({ "periods": rows }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ById {
    id: Uuid,
}

async fn get(cx: &mut Cx<'_>, input: ById) -> Result<Value, CommandError> {
    let period = periods::get(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("period"))?;
    Ok(json!({ "period": period }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Create {
    name: String,
    start_date: NaiveDate,
    end_date: NaiveDate,
}

async fn create(cx: &mut Cx<'_>, input: Create) -> Result<Value, CommandError> {
    let name = period::validate_name(&input.name).map_err(|e| CommandError::Invalid(e.to_string()))?;
    period::validate_dates(input.start_date, input.end_date).map_err(|e| CommandError::Invalid(e.to_string()))?;

    let created = periods::create(
        &mut cx.tx,
        cx.company_id,
        name,
        input.start_date,
        input.end_date,
        cx.now,
    )
    .await
    .map_err(map_period_error)?;

    cx.emit(
        "period.created",
        Some(created.id),
        json!({
            "name": created.name,
            "start_date": created.start_date,
            "end_date": created.end_date,
        }),
    )
    .await?;

    Ok(json!({ "period": created }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Update {
    id: Uuid,
    name: Option<String>,
    start_date: Option<NaiveDate>,
    end_date: Option<NaiveDate>,
}

async fn update(cx: &mut Cx<'_>, input: Update) -> Result<Value, CommandError> {
    let before = periods::get_for_update(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("period"))?;

    let name = match &input.name {
        Some(raw) => period::validate_name(raw).map_err(|e| CommandError::Invalid(e.to_string()))?,
        None => before.name.as_str(),
    };
    let start_date = input.start_date.unwrap_or(before.start_date);
    let end_date = input.end_date.unwrap_or(before.end_date);

    period::validate_dates(start_date, end_date).map_err(|e| CommandError::Invalid(e.to_string()))?;

    let dates_changed = start_date != before.start_date || end_date != before.end_date;
    if dates_changed {
        period::can_update_dates(before.status).map_err(|e| CommandError::refused("period_closed", e.to_string()))?;
        let outside = journal::count_entries_outside_range(&mut cx.tx, before.id, start_date, end_date).await?;
        if outside > 0 {
            let noun = if outside == 1 { "entry" } else { "entries" };
            return Err(CommandError::refused(
                "period_entries_outside_range",
                format!(
                    "cannot resize period '{}' to {}..={}: {outside} journal {noun} would fall outside the new range",
                    before.name, start_date, end_date
                ),
            ));
        }
    }

    if name == before.name && !dates_changed {
        return Err(CommandError::NoChange("period.update"));
    }

    let updated = periods::update(&mut cx.tx, before.id, name, start_date, end_date, cx.now)
        .await
        .map_err(map_period_error)?
        .ok_or(CommandError::NotFound("period"))?;

    cx.emit(
        "period.updated",
        Some(updated.id),
        json!({
            "from": {
                "name": before.name,
                "start_date": before.start_date,
                "end_date": before.end_date,
            },
            "to": {
                "name": updated.name,
                "start_date": updated.start_date,
                "end_date": updated.end_date,
            },
        }),
    )
    .await?;

    Ok(json!({ "period": updated }))
}

async fn delete(cx: &mut Cx<'_>, input: ById) -> Result<Value, CommandError> {
    let before = periods::get_for_update(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("period"))?;

    period::can_delete(before.status).map_err(|e| CommandError::refused("period_closed", e.to_string()))?;

    let deleted = periods::delete(&mut cx.tx, before.id).await.map_err(map_period_error)?;
    if !deleted {
        return Err(CommandError::NotFound("period"));
    }

    cx.emit(
        "period.deleted",
        Some(before.id),
        json!({
            "name": before.name,
            "start_date": before.start_date,
            "end_date": before.end_date,
        }),
    )
    .await?;

    Ok(json!({ "period": before, "deleted": true }))
}

async fn close(cx: &mut Cx<'_>, input: ById) -> Result<Value, CommandError> {
    close_with_checks(cx, input.id, &close_checks()).await
}

async fn close_with_checks(cx: &mut Cx<'_>, id: Uuid, checks: &[Box<dyn CloseCheck>]) -> Result<Value, CommandError> {
    let before = periods::get_for_update(&mut cx.tx, id)
        .await?
        .ok_or(CommandError::NotFound("period"))?;

    period::can_close(before.status).map_err(|e| CommandError::Conflict(e.to_string()))?;

    run_close_checks(checks, &mut cx.tx, cx.company_id, &before, cx.now).await?;

    let closed = periods::set_status(&mut cx.tx, before.id, PeriodStatus::Closed, cx.now)
        .await?
        .ok_or(CommandError::NotFound("period"))?;

    cx.emit(
        "period.closed",
        Some(closed.id),
        json!({
            "name": closed.name,
            "start_date": closed.start_date,
            "end_date": closed.end_date,
        }),
    )
    .await?;

    Ok(json!({ "period": closed }))
}

async fn reopen_impact(cx: &mut Cx<'_>, input: ById) -> Result<Value, CommandError> {
    let period = periods::get(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("period"))?;

    period::can_reopen(period.status).map_err(|e| CommandError::Conflict(e.to_string()))?;

    let downstream_periods = periods::list_downstream_closed(&mut cx.tx, period.end_date).await?;

    Ok(json!({
        "period": period,
        // Reconciliations are not built yet; once they exist, completed
        // reconciliations of this period will be listed here.
        "affected_reconciliations": Vec::<Value>::new(),
        "downstream_periods": downstream_periods,
    }))
}

async fn reopen(cx: &mut Cx<'_>, input: ById) -> Result<Value, CommandError> {
    let before = periods::get_for_update(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("period"))?;

    period::can_reopen(before.status).map_err(|e| CommandError::Conflict(e.to_string()))?;

    let downstream_periods = periods::list_downstream_closed(&mut cx.tx, before.end_date).await?;

    // Reconciliations are not built yet; once they exist, completed
    // reconciliations of this period will be invalidated here with
    // stale_reason = "period_reopened".
    let affected_reconciliations: Vec<Value> = Vec::new();
    let invalidated_reconciliation_count = affected_reconciliations.len();

    let reopened = periods::set_status(&mut cx.tx, before.id, PeriodStatus::Open, cx.now)
        .await?
        .ok_or(CommandError::NotFound("period"))?;

    cx.emit(
        "period.reopened",
        Some(reopened.id),
        json!({
            "name": reopened.name,
            "start_date": reopened.start_date,
            "end_date": reopened.end_date,
            "invalidated_reconciliation_count": invalidated_reconciliation_count,
            "downstream_closed_period_count": downstream_periods.len(),
        }),
    )
    .await?;

    Ok(json!({
        "period": reopened,
        "affected_reconciliations": affected_reconciliations,
        "downstream_periods": downstream_periods,
    }))
}

fn map_period_error(err: PeriodError) -> CommandError {
    match err {
        PeriodError::Overlap => CommandError::refused("period_overlap", "period overlaps an existing period"),
        PeriodError::Referenced => CommandError::refused(
            "period_has_entries",
            "cannot delete a period that is referenced by ledger records",
        ),
        PeriodError::Closed(p) => CommandError::refused(
            "period_closed",
            format!("period '{}' ({} to {}) is closed", p.name, p.start_date, p.end_date),
        ),
        PeriodError::Db(e) => CommandError::from(e),
    }
}
