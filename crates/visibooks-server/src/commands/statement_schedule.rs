//! Scheduled customer statement commands (issue #81).
//!
//! - CRUD + pause/resume (`statement_schedule.list`, `get`, `runs`, `create`,
//!   `update`, `pause`, `resume`, `delete`) using the company's explicit
//!   `base_currency`
//! - `statement_schedule.run_due`: runs all active schedules due on or before
//!   today for one company as `Actor::System` through the shared statement
//!   batch sender (`contact_statement::send_statement_batch`), recording run
//!   history in `statement_schedule_runs` and `statement_schedule_run` events.

use std::collections::{HashMap, HashSet};

use chrono::NaiveDate;
use serde::{Deserialize, Deserializer};
use serde_json::{Value, json};
use uuid::Uuid;
use visibooks_domain::mail;
use visibooks_domain::statement_schedule::{
    self as domain, DEFAULT_LOOKBACK_DAYS, DayOfMonth, RawScheduleFields, ScheduleDeliverySummary, ScheduleFrequency,
    ScheduleRunStatus, ScheduleStatus,
};
use visibooks_store::events::ActorKind;
use visibooks_store::statement_schedules::{
    self as store_schedules, NewStatementSchedule, NewStatementScheduleRun, StatementSchedule, StatementScheduleRun,
    UpdateStatementSchedule,
};
use visibooks_store::{access, new_id};

use super::contact_statement::{StatementBatchRequest, send_statement_batch};
use super::{CommandError, Cx, parse};
use crate::Actor;

static SYSTEM_ACTOR: Actor = Actor::System;

const DEFAULT_RUNS_LIMIT: i64 = 20;
const MAX_ERROR_CHARS: usize = 500;

pub async fn run(cx: &mut Cx<'_>, name: &str, input: Value) -> Result<Value, CommandError> {
    match name {
        "statement_schedule.list" => list(cx, parse(input)?).await,
        "statement_schedule.get" => get(cx, parse(input)?).await,
        "statement_schedule.runs" => runs(cx, parse(input)?).await,
        "statement_schedule.create" => create(cx, parse(input)?).await,
        "statement_schedule.update" => update(cx, parse(input)?).await,
        "statement_schedule.pause" => pause(cx, parse(input)?).await,
        "statement_schedule.resume" => resume(cx, parse(input)?).await,
        "statement_schedule.delete" => delete(cx, parse(input)?).await,
        "statement_schedule.run_due" => run_due(cx, parse(input)?).await,
        _ => Err(CommandError::Unknown(name.to_owned())),
    }
}

fn deserialize_double_option<'de, T, D>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    T: Deserialize<'de>,
    D: Deserializer<'de>,
{
    Deserialize::deserialize(deserializer).map(Some)
}

fn caller_identity(actor: &Actor) -> (ActorKind, Option<Uuid>) {
    match actor {
        Actor::Person { person_id } => (ActorKind::Person, Some(*person_id)),
        Actor::Agent { key_id, .. } => (ActorKind::Agent, Some(*key_id)),
        Actor::System => (ActorKind::System, None),
    }
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let mut chars = s.chars();
    let truncated: String = chars.by_ref().take(max_chars).collect();
    truncated
}

fn serialize_schedule(schedule: &StatementSchedule, company_currency: &str) -> Value {
    json!({
        "id": schedule.id,
        "name": schedule.name,
        "status": schedule.status,
        "frequency": schedule.frequency,
        "day_of_week": schedule.day_of_week,
        "day_of_month": schedule.day_of_month,
        "start_on": schedule.start_on,
        "next_run_on": schedule.next_run_on,
        "last_run_at": schedule.last_run_at,
        "lookback_days": schedule.lookback_days,
        "currency": company_currency,
        "subject_template": schedule.subject_template,
        "body_template": schedule.body_template,
        "cc_emails": schedule.cc_emails,
        "excluded_contact_ids": schedule.excluded_contact_ids,
        "created_by_person_id": schedule.created_by_person_id,
        "created_by_name": schedule.created_by_name,
        "created_at": schedule.created_at,
        "updated_at": schedule.updated_at,
    })
}

fn serialize_run(run: &StatementScheduleRun, delivery_summary: Option<ScheduleDeliverySummary>) -> Value {
    json!({
        "id": run.id,
        "schedule_id": run.schedule_id,
        "schedule_name": run.schedule_name,
        "run_key": run.run_key,
        "run_on": run.run_on,
        "from": run.from_date,
        "to": run.to_date,
        "currency": run.currency,
        "status": run.status,
        "sent_count": run.sent_count,
        "skipped_count": run.skipped_count,
        "skipped": run.skipped,
        "error": run.error,
        "delivery_summary": delivery_summary.unwrap_or_default(),
        "created_at": run.created_at,
        "updated_at": run.updated_at,
    })
}

async fn load_runs_serialized(
    cx: &mut Cx<'_>,
    schedule_id: Option<Uuid>,
    limit: i64,
) -> Result<Vec<Value>, CommandError> {
    let rows = store_schedules::list_runs(&mut cx.tx, schedule_id, limit).await?;
    let mut seen = HashSet::new();
    let run_keys: Vec<String> = rows
        .iter()
        .map(|r| r.run_key.clone())
        .filter(|k| seen.insert(k.clone()))
        .collect();
    let summaries: HashMap<String, ScheduleDeliverySummary> =
        store_schedules::delivery_summaries_for_run_keys(&mut cx.tx, &run_keys).await?;
    Ok(rows
        .iter()
        .map(|r| serialize_run(r, summaries.get(&r.run_key).copied()))
        .collect())
}

// ── statement_schedule.list ───────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListInput {
    status: Option<ScheduleStatus>,
}

async fn list(cx: &mut Cx<'_>, input: ListInput) -> Result<Value, CommandError> {
    let company = access::get_company(&mut cx.tx, cx.company_id)
        .await?
        .ok_or(CommandError::NotFound("company"))?;
    let rows = store_schedules::list(&mut cx.tx, input.status).await?;
    let items: Vec<Value> = rows
        .iter()
        .map(|s| serialize_schedule(s, &company.base_currency))
        .collect();
    Ok(json!({ "statement_schedules": items }))
}

// ── statement_schedule.get ────────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GetInput {
    id: Uuid,
    runs_limit: Option<i64>,
}

async fn get(cx: &mut Cx<'_>, input: GetInput) -> Result<Value, CommandError> {
    let company = access::get_company(&mut cx.tx, cx.company_id)
        .await?
        .ok_or(CommandError::NotFound("company"))?;
    let schedule = store_schedules::get_by_id(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("statement_schedule"))?;
    let limit = input.runs_limit.unwrap_or(DEFAULT_RUNS_LIMIT);
    if !(1..=100).contains(&limit) {
        return Err(CommandError::Invalid("runs_limit must be between 1 and 100".into()));
    }
    let runs = load_runs_serialized(cx, Some(schedule.id), limit).await?;
    Ok(json!({
        "statement_schedule": serialize_schedule(&schedule, &company.base_currency),
        "runs": runs,
    }))
}

// ── statement_schedule.runs ───────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RunsInput {
    schedule_id: Option<Uuid>,
    limit: Option<i64>,
}

async fn runs(cx: &mut Cx<'_>, input: RunsInput) -> Result<Value, CommandError> {
    let limit = input.limit.unwrap_or(DEFAULT_RUNS_LIMIT);
    if !(1..=100).contains(&limit) {
        return Err(CommandError::Invalid("limit must be between 1 and 100".into()));
    }
    let items = load_runs_serialized(cx, input.schedule_id, limit).await?;
    Ok(json!({ "runs": items }))
}

// ── statement_schedule.create ─────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateInput {
    name: String,
    frequency: ScheduleFrequency,
    day_of_week: Option<i16>,
    day_of_month: Option<DayOfMonth>,
    start_on: NaiveDate,
    lookback_days: Option<i32>,
    subject_template: Option<String>,
    body_template: Option<String>,
    #[serde(default)]
    cc_emails: Vec<String>,
    #[serde(default)]
    excluded_contact_ids: Vec<Uuid>,
    status: Option<ScheduleStatus>,
}

async fn create(cx: &mut Cx<'_>, input: CreateInput) -> Result<Value, CommandError> {
    let company = access::get_company(&mut cx.tx, cx.company_id)
        .await?
        .ok_or(CommandError::NotFound("company"))?;

    let validated = domain::validate_schedule_fields(RawScheduleFields {
        name: &input.name,
        frequency: input.frequency,
        day_of_week: input.day_of_week,
        day_of_month: input.day_of_month,
        start_on: input.start_on,
        lookback_days: input.lookback_days.unwrap_or(DEFAULT_LOOKBACK_DAYS),
        subject_template: input.subject_template.as_deref(),
        body_template: input.body_template.as_deref(),
        cc_emails: &input.cc_emails,
        excluded_contact_ids: &input.excluded_contact_ids,
    })
    .map_err(|e| CommandError::Invalid(e.to_string()))?;

    let status = input.status.unwrap_or(ScheduleStatus::Active);
    let next_run_on = match status {
        ScheduleStatus::Active => Some(
            domain::compute_next_run_on(
                validated.frequency,
                validated.day_of_week,
                validated.day_of_month,
                validated.start_on,
                cx.now.date_naive(),
            )
            .map_err(|e| CommandError::Invalid(e.to_string()))?,
        ),
        ScheduleStatus::Paused => None,
    };

    let created_by_person_id = match cx.actor {
        Actor::Person { person_id } => Some(*person_id),
        _ => None,
    };

    let created = store_schedules::create(
        &mut cx.tx,
        cx.company_id,
        NewStatementSchedule {
            name: &validated.name,
            status,
            frequency: validated.frequency,
            day_of_week: validated.day_of_week,
            day_of_month: validated.day_of_month,
            start_on: validated.start_on,
            lookback_days: validated.lookback_days,
            subject_template: &validated.subject_template,
            body_template: &validated.body_template,
            cc_emails: &validated.cc_emails,
            excluded_contact_ids: &validated.excluded_contact_ids,
            next_run_on,
            created_by_person_id,
        },
        cx.now,
    )
    .await?;

    let serialized = serialize_schedule(&created, &company.base_currency);
    cx.emit("statement_schedule.created", Some(created.id), serialized.clone())
        .await?;

    Ok(json!({ "statement_schedule": serialized }))
}

// ── statement_schedule.update ─────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateInput {
    id: Uuid,
    name: Option<String>,
    frequency: Option<ScheduleFrequency>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    day_of_week: Option<Option<i16>>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    day_of_month: Option<Option<DayOfMonth>>,
    start_on: Option<NaiveDate>,
    lookback_days: Option<i32>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    subject_template: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    body_template: Option<Option<String>>,
    cc_emails: Option<Vec<String>>,
    excluded_contact_ids: Option<Vec<Uuid>>,
}

async fn update(cx: &mut Cx<'_>, input: UpdateInput) -> Result<Value, CommandError> {
    let company = access::get_company(&mut cx.tx, cx.company_id)
        .await?
        .ok_or(CommandError::NotFound("company"))?;
    let existing = store_schedules::get_by_id(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("statement_schedule"))?;

    let timing_changed = input.frequency.is_some()
        || input.day_of_week.is_some()
        || input.day_of_month.is_some()
        || input.start_on.is_some();

    let next_frequency = input.frequency.unwrap_or(existing.frequency);
    let freq_switched = next_frequency != existing.frequency;

    // When switching frequency, clear the opposite cadence's stored day unless
    // the caller explicitly passed a conflicting non-null value.
    let raw_day_of_week = match input.day_of_week {
        Some(explicit) => explicit,
        None if freq_switched && next_frequency == ScheduleFrequency::Monthly => None,
        None => existing.day_of_week.map(i16::from),
    };
    let raw_day_of_month = match input.day_of_month {
        Some(explicit) => explicit,
        None if freq_switched && next_frequency == ScheduleFrequency::Weekly => None,
        None => existing.day_of_month,
    };

    let raw_name = input.name.as_deref().unwrap_or(&existing.name);
    let raw_start_on = input.start_on.unwrap_or(existing.start_on);
    let raw_lookback = input.lookback_days.unwrap_or(existing.lookback_days);
    let raw_subject = match &input.subject_template {
        Some(opt) => opt.as_deref(),
        None => Some(existing.subject_template.as_str()),
    };
    let raw_body = match &input.body_template {
        Some(opt) => opt.as_deref(),
        None => Some(existing.body_template.as_str()),
    };
    let raw_cc = input.cc_emails.as_deref().unwrap_or(&existing.cc_emails);
    let raw_excluded = input
        .excluded_contact_ids
        .as_deref()
        .unwrap_or(&existing.excluded_contact_ids);

    let validated = domain::validate_schedule_fields(RawScheduleFields {
        name: raw_name,
        frequency: next_frequency,
        day_of_week: raw_day_of_week,
        day_of_month: raw_day_of_month,
        start_on: raw_start_on,
        lookback_days: raw_lookback,
        subject_template: raw_subject,
        body_template: raw_body,
        cc_emails: raw_cc,
        excluded_contact_ids: raw_excluded,
    })
    .map_err(|e| CommandError::Invalid(e.to_string()))?;

    let next_run_on = if timing_changed {
        match existing.status {
            ScheduleStatus::Active => Some(
                domain::compute_next_run_on(
                    validated.frequency,
                    validated.day_of_week,
                    validated.day_of_month,
                    validated.start_on,
                    cx.now.date_naive(),
                )
                .map_err(|e| CommandError::Invalid(e.to_string()))?,
            ),
            ScheduleStatus::Paused => None,
        }
    } else {
        existing.next_run_on
    };

    let updated = store_schedules::update(
        &mut cx.tx,
        existing.id,
        UpdateStatementSchedule {
            name: &validated.name,
            frequency: validated.frequency,
            day_of_week: validated.day_of_week,
            day_of_month: validated.day_of_month,
            start_on: validated.start_on,
            lookback_days: validated.lookback_days,
            subject_template: &validated.subject_template,
            body_template: &validated.body_template,
            cc_emails: &validated.cc_emails,
            excluded_contact_ids: &validated.excluded_contact_ids,
            next_run_on,
        },
        cx.now,
    )
    .await?
    .ok_or(CommandError::NotFound("statement_schedule"))?;

    let serialized = serialize_schedule(&updated, &company.base_currency);
    cx.emit("statement_schedule.updated", Some(updated.id), serialized.clone())
        .await?;

    Ok(json!({ "statement_schedule": serialized }))
}

// ── statement_schedule.pause ──────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct IdInput {
    id: Uuid,
}

async fn pause(cx: &mut Cx<'_>, input: IdInput) -> Result<Value, CommandError> {
    let company = access::get_company(&mut cx.tx, cx.company_id)
        .await?
        .ok_or(CommandError::NotFound("company"))?;
    let existing = store_schedules::get_by_id(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("statement_schedule"))?;

    if existing.status == ScheduleStatus::Paused {
        return Err(CommandError::conflict_with(
            "already_paused",
            "Schedule is already paused",
            serde_json::Map::new(),
        ));
    }

    let updated =
        store_schedules::set_status_and_next_run(&mut cx.tx, existing.id, ScheduleStatus::Paused, None, cx.now)
            .await?
            .ok_or(CommandError::NotFound("statement_schedule"))?;

    let serialized = serialize_schedule(&updated, &company.base_currency);
    cx.emit("statement_schedule.paused", Some(updated.id), serialized.clone())
        .await?;

    Ok(json!({ "statement_schedule": serialized }))
}

// ── statement_schedule.resume ─────────────────────────────────────────────────

async fn resume(cx: &mut Cx<'_>, input: IdInput) -> Result<Value, CommandError> {
    let company = access::get_company(&mut cx.tx, cx.company_id)
        .await?
        .ok_or(CommandError::NotFound("company"))?;
    let existing = store_schedules::get_by_id(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("statement_schedule"))?;

    if existing.status == ScheduleStatus::Active {
        return Err(CommandError::conflict_with(
            "already_active",
            "Schedule is already active",
            serde_json::Map::new(),
        ));
    }

    let next_run_on = domain::compute_next_run_on(
        existing.frequency,
        existing.day_of_week,
        existing.day_of_month,
        existing.start_on,
        cx.now.date_naive(),
    )
    .map_err(|e| CommandError::Invalid(e.to_string()))?;

    let updated = store_schedules::set_status_and_next_run(
        &mut cx.tx,
        existing.id,
        ScheduleStatus::Active,
        Some(next_run_on),
        cx.now,
    )
    .await?
    .ok_or(CommandError::NotFound("statement_schedule"))?;

    let serialized = serialize_schedule(&updated, &company.base_currency);
    cx.emit("statement_schedule.resumed", Some(updated.id), serialized.clone())
        .await?;

    Ok(json!({ "statement_schedule": serialized }))
}

// ── statement_schedule.delete ─────────────────────────────────────────────────

async fn delete(cx: &mut Cx<'_>, input: IdInput) -> Result<Value, CommandError> {
    let existing = store_schedules::get_by_id(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("statement_schedule"))?;

    let deleted = store_schedules::delete(&mut cx.tx, existing.id).await?;
    if !deleted {
        return Err(CommandError::NotFound("statement_schedule"));
    }

    cx.emit(
        "statement_schedule.deleted",
        Some(existing.id),
        json!({
            "id": existing.id,
            "name": existing.name,
        }),
    )
    .await?;

    Ok(json!({
        "deleted": true,
        "id": existing.id,
    }))
}

// ── statement_schedule.run_due ────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RunDueInput {
    run_on: Option<NaiveDate>,
}

fn sanitize_cc_for_run(cc_emails: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut valid = Vec::with_capacity(cc_emails.len());
    for raw in cc_emails {
        for part in raw.split(',') {
            if let Ok(addr) = mail::validate_email_address(part) {
                let key = addr.to_ascii_lowercase();
                if seen.insert(key) {
                    valid.push(addr);
                }
            }
        }
    }
    valid
}

async fn run_due(cx: &mut Cx<'_>, input: RunDueInput) -> Result<Value, CommandError> {
    let (triggered_by_kind, triggered_by_id) = caller_identity(cx.actor);
    let prev_actor = cx.actor;
    let prev_role = cx.role;
    let prev_decision = cx.mutation_decision_id;

    cx.actor = &SYSTEM_ACTOR;
    cx.role = None;
    cx.mutation_decision_id = None;

    let res = run_due_as_system(cx, input.run_on, triggered_by_kind, triggered_by_id).await;

    cx.actor = prev_actor;
    cx.role = prev_role;
    cx.mutation_decision_id = prev_decision;

    res
}

async fn run_due_as_system(
    cx: &mut Cx<'_>,
    run_on_override: Option<NaiveDate>,
    triggered_by_kind: ActorKind,
    triggered_by_id: Option<Uuid>,
) -> Result<Value, CommandError> {
    let company = access::get_company(&mut cx.tx, cx.company_id)
        .await?
        .ok_or(CommandError::NotFound("company"))?;
    let currency = company.base_currency.clone();
    let today = cx.now.date_naive();
    let run_on = run_on_override.unwrap_or(today);
    // A future `run_on` would fire schedules early and advance them past
    // periods that have not happened yet.
    if run_on > today {
        return Err(CommandError::Invalid(format!(
            "run_on ({run_on}) cannot be after today ({today})"
        )));
    }

    let due_schedules = store_schedules::list_due_for_update(&mut cx.tx, run_on).await?;

    let mut run_results: Vec<Value> = Vec::with_capacity(due_schedules.len());
    let mut total_sent = 0usize;
    let mut total_skipped = 0usize;
    let mut completed_count = 0usize;
    let mut skipped_daily_cap_count = 0usize;
    let mut failed_count = 0usize;

    for schedule in due_schedules {
        let (from_date, to_date) = match domain::statement_window(run_on, schedule.lookback_days) {
            Ok(w) => w,
            Err(err) => {
                let err_msg = truncate_chars(&err.to_string(), MAX_ERROR_CHARS);
                let run_key = domain::schedule_run_key(schedule.id, run_on);
                let run_id = new_id();
                let run_row = store_schedules::record_run(
                    &mut cx.tx,
                    cx.company_id,
                    NewStatementScheduleRun {
                        id: run_id,
                        schedule_id: Some(schedule.id),
                        schedule_name: &schedule.name,
                        run_key: &run_key,
                        run_on,
                        from_date: run_on,
                        to_date: run_on,
                        currency: &currency,
                        status: ScheduleRunStatus::Failed,
                        sent_count: 0,
                        skipped_count: 0,
                        skipped: &json!([]),
                        error: Some(&err_msg),
                    },
                    cx.now,
                )
                .await?;
                emit_schedule_run_event(cx, &schedule, &run_row).await?;
                failed_count += 1;
                run_results.push(json!({
                    "id": run_row.id,
                    "schedule_id": schedule.id,
                    "schedule_name": schedule.name,
                    "run_key": run_key,
                    "run_on": run_on,
                    "from": run_on,
                    "to": run_on,
                    "currency": currency,
                    "status": ScheduleRunStatus::Failed,
                    "sent_count": 0,
                    "skipped_count": 0,
                    "sent": [],
                    "skipped": [],
                    "error": err_msg,
                    "next_run_on": schedule.next_run_on,
                }));
                continue;
            }
        };

        // Key the run on the occurrence being sent (`next_run_on`), not the day
        // the run happens: a run cut short by the daily cap is not advanced and
        // resumes under the same key the next day, so already-sent customers
        // are skipped rather than emailed twice.
        let occurrence = schedule.next_run_on.unwrap_or(run_on);
        let run_key = domain::schedule_run_key(schedule.id, occurrence);
        let run_id = new_id();
        let contact_ids =
            store_schedules::list_eligible_customer_ids(&mut cx.tx, &schedule.excluded_contact_ids).await?;
        let cc_emails = sanitize_cc_for_run(&schedule.cc_emails);

        let sched_clone = schedule.clone();
        let currency_clone = currency.clone();
        let run_key_clone = run_key.clone();
        let cc_clone = cc_emails.clone();

        let sp_outcome = cx
            .in_savepoint("statement_schedule_run_item", move |cx| {
                Box::pin(async move {
                    let batch = send_statement_batch(
                        cx,
                        StatementBatchRequest {
                            contact_ids,
                            from: Some(from_date),
                            to: to_date,
                            currency: &currency_clone,
                            cc: &cc_clone,
                            subject: Some(&sched_clone.subject_template),
                            message: Some(&sched_clone.body_template),
                            source: "schedule",
                            schedule_id: Some(sched_clone.id),
                            schedule_run_key: Some(&run_key_clone),
                            schedule_run_id: Some(run_id),
                        },
                    )
                    .await?;

                    // The daily cap can stop a batch part-way: those customers
                    // were skipped, so the occurrence is not finished and must
                    // not be advanced.
                    let capped = batch
                        .skipped
                        .iter()
                        .any(|item| item.get("code").and_then(Value::as_str) == Some("daily_email_cap_reached"));
                    if capped {
                        return Ok((batch, None));
                    }

                    let next_run_on = domain::advance_next_run_on(
                        sched_clone.frequency,
                        sched_clone.day_of_week,
                        sched_clone.day_of_month,
                        sched_clone.start_on,
                        run_on,
                    )
                    .map_err(|e| CommandError::Invalid(e.to_string()))?;

                    store_schedules::advance_after_run(&mut cx.tx, sched_clone.id, next_run_on, cx.now).await?;
                    Ok((batch, Some(next_run_on)))
                })
            })
            .await;

        match sp_outcome {
            Ok((batch, advanced_to)) => {
                let status = if advanced_to.is_some() {
                    ScheduleRunStatus::Completed
                } else {
                    ScheduleRunStatus::SkippedDailyCap
                };
                let next_run_on = advanced_to.or(schedule.next_run_on);
                let cap_note = advanced_to.is_none().then_some(
                    "daily email limit reached part-way through the run; the rest will be sent on the next run",
                );
                for dispatch in batch.dispatches {
                    cx.defer_outbox_delivery_after_commit(dispatch);
                }

                let sent_count = i32::try_from(batch.sent.len()).unwrap_or(i32::MAX);
                let skipped_count = i32::try_from(batch.skipped.len()).unwrap_or(i32::MAX);
                let skipped_val = Value::Array(batch.skipped.clone());

                let run_row = store_schedules::record_run(
                    &mut cx.tx,
                    cx.company_id,
                    NewStatementScheduleRun {
                        id: run_id,
                        schedule_id: Some(schedule.id),
                        schedule_name: &schedule.name,
                        run_key: &run_key,
                        run_on,
                        from_date,
                        to_date,
                        currency: &currency,
                        status,
                        sent_count,
                        skipped_count,
                        skipped: &skipped_val,
                        error: cap_note,
                    },
                    cx.now,
                )
                .await?;

                emit_schedule_run_event(cx, &schedule, &run_row).await?;
                if advanced_to.is_some() {
                    completed_count += 1;
                } else {
                    skipped_daily_cap_count += 1;
                }
                total_sent += batch.sent.len();
                total_skipped += batch.skipped.len();

                run_results.push(json!({
                    "id": run_row.id,
                    "schedule_id": schedule.id,
                    "schedule_name": schedule.name,
                    "run_key": run_key,
                    "run_on": run_on,
                    "from": from_date,
                    "to": to_date,
                    "currency": currency,
                    "status": status,
                    "sent_count": batch.sent.len(),
                    "skipped_count": batch.skipped.len(),
                    "sent": batch.sent,
                    "skipped": batch.skipped,
                    "error": cap_note,
                    "next_run_on": next_run_on,
                }));
            }
            Err(CommandError::Refused {
                code: "daily_email_cap_reached",
                detail,
            }) => {
                // Daily cap reached before sending: record `skipped_daily_cap`
                // and do NOT advance `next_run_on` or `last_run_at`.
                let err_msg = truncate_chars(&detail, MAX_ERROR_CHARS);
                let run_row = store_schedules::record_run(
                    &mut cx.tx,
                    cx.company_id,
                    NewStatementScheduleRun {
                        id: run_id,
                        schedule_id: Some(schedule.id),
                        schedule_name: &schedule.name,
                        run_key: &run_key,
                        run_on,
                        from_date,
                        to_date,
                        currency: &currency,
                        status: ScheduleRunStatus::SkippedDailyCap,
                        sent_count: 0,
                        skipped_count: 0,
                        skipped: &json!([]),
                        error: Some(&err_msg),
                    },
                    cx.now,
                )
                .await?;

                emit_schedule_run_event(cx, &schedule, &run_row).await?;
                skipped_daily_cap_count += 1;

                run_results.push(json!({
                    "id": run_row.id,
                    "schedule_id": schedule.id,
                    "schedule_name": schedule.name,
                    "run_key": run_key,
                    "run_on": run_on,
                    "from": from_date,
                    "to": to_date,
                    "currency": currency,
                    "status": ScheduleRunStatus::SkippedDailyCap,
                    "sent_count": 0,
                    "skipped_count": 0,
                    "sent": [],
                    "skipped": [],
                    "error": err_msg,
                    "next_run_on": schedule.next_run_on,
                }));
            }
            Err(err) => {
                // Record error on the schedule run and continue processing other schedules.
                let err_msg = truncate_chars(&err.to_string(), MAX_ERROR_CHARS);
                tracing::error!(
                    schedule_id = %schedule.id,
                    company_id = %cx.company_id,
                    error = %err_msg,
                    "statement schedule run failed"
                );
                let run_row = store_schedules::record_run(
                    &mut cx.tx,
                    cx.company_id,
                    NewStatementScheduleRun {
                        id: run_id,
                        schedule_id: Some(schedule.id),
                        schedule_name: &schedule.name,
                        run_key: &run_key,
                        run_on,
                        from_date,
                        to_date,
                        currency: &currency,
                        status: ScheduleRunStatus::Failed,
                        sent_count: 0,
                        skipped_count: 0,
                        skipped: &json!([]),
                        error: Some(&err_msg),
                    },
                    cx.now,
                )
                .await?;

                emit_schedule_run_event(cx, &schedule, &run_row).await?;
                failed_count += 1;

                run_results.push(json!({
                    "id": run_row.id,
                    "schedule_id": schedule.id,
                    "schedule_name": schedule.name,
                    "run_key": run_key,
                    "run_on": run_on,
                    "from": from_date,
                    "to": to_date,
                    "currency": currency,
                    "status": ScheduleRunStatus::Failed,
                    "sent_count": 0,
                    "skipped_count": 0,
                    "sent": [],
                    "skipped": [],
                    "error": err_msg,
                    "next_run_on": schedule.next_run_on,
                }));
            }
        }
    }

    cx.emit(
        "statement_schedule.run_due_completed",
        None,
        json!({
            "run_on": run_on,
            "currency": currency,
            "schedules_processed": run_results.len(),
            "completed_count": completed_count,
            "skipped_daily_cap_count": skipped_daily_cap_count,
            "failed_count": failed_count,
            "sent_count": total_sent,
            "skipped_count": total_skipped,
            "triggered_by_kind": triggered_by_kind,
            "triggered_by_id": triggered_by_id,
        }),
    )
    .await?;

    Ok(json!({
        "run_on": run_on,
        "currency": currency,
        "schedules_processed": run_results.len(),
        "completed_count": completed_count,
        "skipped_daily_cap_count": skipped_daily_cap_count,
        "failed_count": failed_count,
        "sent_count": total_sent,
        "skipped_count": total_skipped,
        "runs": run_results,
    }))
}

async fn emit_schedule_run_event(
    cx: &mut Cx<'_>,
    schedule: &StatementSchedule,
    run: &StatementScheduleRun,
) -> Result<i64, CommandError> {
    let skipped_preview: Vec<Value> = run
        .skipped
        .as_array()
        .map(|arr| arr.iter().take(10).cloned().collect())
        .unwrap_or_default();

    cx.emit(
        "statement_schedule_run",
        Some(schedule.id),
        json!({
            "run_id": run.id,
            "schedule_id": schedule.id,
            "schedule_name": schedule.name,
            "schedule_run_key": run.run_key,
            "run_on": run.run_on,
            "from": run.from_date,
            "to": run.to_date,
            "currency": run.currency,
            "status": run.status,
            "sent_count": run.sent_count,
            "skipped_count": run.skipped_count,
            "skipped": skipped_preview,
            "error": run.error,
        }),
    )
    .await
}
