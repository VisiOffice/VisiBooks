//! Storage for scheduled customer statements (`statement_schedules`) and run
//! history (`statement_schedule_runs`) (issue #81).
//!
//! Every company-scoped query runs inside a [`Tx`] protected by forced
//! row-level security. Cross-company discovery of companies with due schedules
//! ([`list_due_company_ids`]) uses the narrow SELECT-only
//! `statement_schedules_due_worker_lookup` policy via transaction-local
//! `set_config(...)` and resets the GUC immediately before returning.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, NaiveDate, Utc};
use serde_json::Value;
use sqlx::Row;
use uuid::Uuid;
use visibooks_domain::statement_schedule::{
    DayOfMonth, ScheduleDeliverySummary, ScheduleFrequency, ScheduleRunStatus, ScheduleStatus,
};

use crate::import::UpsertOutcome;
use crate::{Tx, new_id};

/// One persisted row in `statement_schedules`, enriched with creator display name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatementSchedule {
    pub id: Uuid,
    pub company_id: Uuid,
    pub name: String,
    pub status: ScheduleStatus,
    pub frequency: ScheduleFrequency,
    pub day_of_week: Option<u8>,
    pub day_of_month: Option<DayOfMonth>,
    pub start_on: NaiveDate,
    pub lookback_days: i32,
    pub subject_template: String,
    pub body_template: String,
    pub cc_emails: Vec<String>,
    pub excluded_contact_ids: Vec<Uuid>,
    pub next_run_on: Option<NaiveDate>,
    pub last_run_at: Option<DateTime<Utc>>,
    pub created_by_person_id: Option<Uuid>,
    pub created_by_name: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// One persisted row in `statement_schedule_runs`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatementScheduleRun {
    pub id: Uuid,
    pub company_id: Uuid,
    pub schedule_id: Option<Uuid>,
    pub schedule_name: String,
    pub run_key: String,
    pub run_on: NaiveDate,
    pub from_date: NaiveDate,
    pub to_date: NaiveDate,
    pub currency: String,
    pub status: ScheduleRunStatus,
    pub sent_count: i32,
    pub skipped_count: i32,
    pub skipped: Value,
    pub error: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

const SCHEDULE_SELECT: &str = "s.id, s.company_id, s.name, s.status, s.frequency, \
    s.day_of_week, s.day_of_month, s.day_of_month_last, s.start_on, s.lookback_days, \
    s.subject_template, s.body_template, s.cc_emails, s.excluded_contact_ids, \
    s.next_run_on, s.last_run_at, s.created_by_person_id, \
    COALESCE(NULLIF(btrim(p.name), ''), p.email) AS created_by_name, \
    s.created_at, s.updated_at";

const RUN_SELECT: &str = "id, company_id, schedule_id, schedule_name, run_key, run_on, \
    from_date, to_date, currency, status, sent_count, skipped_count, skipped, error, \
    created_at, updated_at";

fn schedule_from_row(r: &sqlx::postgres::PgRow) -> anyhow::Result<StatementSchedule> {
    let raw_status: &str = r.get("status");
    let status = ScheduleStatus::parse(raw_status)
        .ok_or_else(|| anyhow::anyhow!("invalid statement_schedules.status: {raw_status:?}"))?;
    let raw_freq: &str = r.get("frequency");
    let frequency = ScheduleFrequency::parse(raw_freq)
        .ok_or_else(|| anyhow::anyhow!("invalid statement_schedules.frequency: {raw_freq:?}"))?;
    let raw_dow: Option<i16> = r.get("day_of_week");
    let day_of_week = match raw_dow {
        Some(d) if (0..=6).contains(&d) => Some(d as u8),
        Some(other) => anyhow::bail!("invalid statement_schedules.day_of_week: {other}"),
        None => None,
    };
    let raw_dom: Option<i16> = r.get("day_of_month");
    let dom_last: bool = r.get("day_of_month_last");
    let day_of_month = match frequency {
        ScheduleFrequency::Monthly => Some(
            DayOfMonth::from_db(raw_dom, dom_last)
                .ok_or_else(|| anyhow::anyhow!("invalid monthly day_of_month ({raw_dom:?}, last={dom_last})"))?,
        ),
        ScheduleFrequency::Weekly => None,
    };

    Ok(StatementSchedule {
        id: r.get("id"),
        company_id: r.get("company_id"),
        name: r.get("name"),
        status,
        frequency,
        day_of_week,
        day_of_month,
        start_on: r.get("start_on"),
        lookback_days: r.get("lookback_days"),
        subject_template: r.get("subject_template"),
        body_template: r.get("body_template"),
        cc_emails: r.get("cc_emails"),
        excluded_contact_ids: r.get("excluded_contact_ids"),
        next_run_on: r.get("next_run_on"),
        last_run_at: r.get("last_run_at"),
        created_by_person_id: r.get("created_by_person_id"),
        created_by_name: r.get("created_by_name"),
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
    })
}

fn run_from_row(r: &sqlx::postgres::PgRow) -> anyhow::Result<StatementScheduleRun> {
    let raw_status: &str = r.get("status");
    let status = ScheduleRunStatus::parse(raw_status)
        .ok_or_else(|| anyhow::anyhow!("invalid statement_schedule_runs.status: {raw_status:?}"))?;
    Ok(StatementScheduleRun {
        id: r.get("id"),
        company_id: r.get("company_id"),
        schedule_id: r.get("schedule_id"),
        schedule_name: r.get("schedule_name"),
        run_key: r.get("run_key"),
        run_on: r.get("run_on"),
        from_date: r.get("from_date"),
        to_date: r.get("to_date"),
        currency: r.get("currency"),
        status,
        sent_count: r.get("sent_count"),
        skipped_count: r.get("skipped_count"),
        skipped: r.get("skipped"),
        error: r.get("error"),
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
    })
}

pub struct NewStatementSchedule<'a> {
    pub name: &'a str,
    pub status: ScheduleStatus,
    pub frequency: ScheduleFrequency,
    pub day_of_week: Option<u8>,
    pub day_of_month: Option<DayOfMonth>,
    pub start_on: NaiveDate,
    pub lookback_days: i32,
    pub subject_template: &'a str,
    pub body_template: &'a str,
    pub cc_emails: &'a [String],
    pub excluded_contact_ids: &'a [Uuid],
    pub next_run_on: Option<NaiveDate>,
    pub created_by_person_id: Option<Uuid>,
}

pub struct UpdateStatementSchedule<'a> {
    pub name: &'a str,
    pub frequency: ScheduleFrequency,
    pub day_of_week: Option<u8>,
    pub day_of_month: Option<DayOfMonth>,
    pub start_on: NaiveDate,
    pub lookback_days: i32,
    pub subject_template: &'a str,
    pub body_template: &'a str,
    pub cc_emails: &'a [String],
    pub excluded_contact_ids: &'a [Uuid],
    pub next_run_on: Option<NaiveDate>,
}

pub struct ImportStatementSchedule<'a> {
    pub name: &'a str,
    pub status: ScheduleStatus,
    pub frequency: ScheduleFrequency,
    pub day_of_week: Option<u8>,
    pub day_of_month: Option<DayOfMonth>,
    pub start_on: NaiveDate,
    pub lookback_days: i32,
    pub subject_template: &'a str,
    pub body_template: &'a str,
    pub cc_emails: &'a [String],
    pub excluded_contact_ids: &'a [Uuid],
    pub next_run_on: Option<NaiveDate>,
    pub last_run_at: Option<DateTime<Utc>>,
    pub created_by_person_id: Option<Uuid>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

pub struct NewStatementScheduleRun<'a> {
    pub id: Uuid,
    pub schedule_id: Option<Uuid>,
    pub schedule_name: &'a str,
    pub run_key: &'a str,
    pub run_on: NaiveDate,
    pub from_date: NaiveDate,
    pub to_date: NaiveDate,
    pub currency: &'a str,
    pub status: ScheduleRunStatus,
    pub sent_count: i32,
    pub skipped_count: i32,
    pub skipped: &'a Value,
    pub error: Option<&'a str>,
}

/// Lists all statement schedules for the company newest first, optionally
/// filtered by status.
pub async fn list(tx: &mut Tx, status: Option<ScheduleStatus>) -> anyhow::Result<Vec<StatementSchedule>> {
    let sql = format!(
        "SELECT {SCHEDULE_SELECT} \
         FROM statement_schedules s \
         LEFT JOIN people p ON p.id = s.created_by_person_id \
         WHERE ($1::text IS NULL OR s.status = $1) \
         ORDER BY s.created_at DESC, s.id DESC"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(status.map(ScheduleStatus::as_str))
        .fetch_all(&mut **tx)
        .await?;
    rows.iter().map(schedule_from_row).collect()
}

/// Fetches one statement schedule by id inside the company scope.
pub async fn get_by_id(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<StatementSchedule>> {
    let sql = format!(
        "SELECT {SCHEDULE_SELECT} \
         FROM statement_schedules s \
         LEFT JOIN people p ON p.id = s.created_by_person_id \
         WHERE s.id = $1"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(schedule_from_row).transpose()
}

/// Creates a new statement schedule and returns the persisted row.
pub async fn create(
    tx: &mut Tx,
    company_id: Uuid,
    new: NewStatementSchedule<'_>,
    now: DateTime<Utc>,
) -> anyhow::Result<StatementSchedule> {
    let id = new_id();
    let (dom_int, dom_last) = new.day_of_month.map(DayOfMonth::to_db).unwrap_or((None, false));
    sqlx::query(
        "INSERT INTO statement_schedules (
             id, company_id, name, status, frequency,
             day_of_week, day_of_month, day_of_month_last,
             start_on, lookback_days, subject_template, body_template,
             cc_emails, excluded_contact_ids, next_run_on, last_run_at,
             created_by_person_id, created_at, updated_at
         ) VALUES (
             $1, $2, $3, $4, $5,
             $6, $7, $8,
             $9, $10, $11, $12,
             $13, $14, $15, NULL,
             $16, $17, $17
         )",
    )
    .bind(id)
    .bind(company_id)
    .bind(new.name)
    .bind(new.status.as_str())
    .bind(new.frequency.as_str())
    .bind(new.day_of_week.map(i16::from))
    .bind(dom_int)
    .bind(dom_last)
    .bind(new.start_on)
    .bind(new.lookback_days)
    .bind(new.subject_template)
    .bind(new.body_template)
    .bind(new.cc_emails)
    .bind(new.excluded_contact_ids)
    .bind(new.next_run_on)
    .bind(new.created_by_person_id)
    .bind(now)
    .execute(&mut **tx)
    .await?;

    get_by_id(tx, id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("inserted statement_schedule {id} disappeared"))
}

/// Updates an existing statement schedule's configuration and next run date.
pub async fn update(
    tx: &mut Tx,
    id: Uuid,
    upd: UpdateStatementSchedule<'_>,
    now: DateTime<Utc>,
) -> anyhow::Result<Option<StatementSchedule>> {
    let (dom_int, dom_last) = upd.day_of_month.map(DayOfMonth::to_db).unwrap_or((None, false));
    let done = sqlx::query(
        "UPDATE statement_schedules
         SET name = $2,
             frequency = $3,
             day_of_week = $4,
             day_of_month = $5,
             day_of_month_last = $6,
             start_on = $7,
             lookback_days = $8,
             subject_template = $9,
             body_template = $10,
             cc_emails = $11,
             excluded_contact_ids = $12,
             next_run_on = $13,
             updated_at = $14
         WHERE id = $1",
    )
    .bind(id)
    .bind(upd.name)
    .bind(upd.frequency.as_str())
    .bind(upd.day_of_week.map(i16::from))
    .bind(dom_int)
    .bind(dom_last)
    .bind(upd.start_on)
    .bind(upd.lookback_days)
    .bind(upd.subject_template)
    .bind(upd.body_template)
    .bind(upd.cc_emails)
    .bind(upd.excluded_contact_ids)
    .bind(upd.next_run_on)
    .bind(now)
    .execute(&mut **tx)
    .await?;

    if done.rows_affected() == 0 {
        return Ok(None);
    }
    get_by_id(tx, id).await
}

/// Transitions a schedule's status (`active` <-> `paused`) and updates `next_run_on`.
pub async fn set_status_and_next_run(
    tx: &mut Tx,
    id: Uuid,
    status: ScheduleStatus,
    next_run_on: Option<NaiveDate>,
    now: DateTime<Utc>,
) -> anyhow::Result<Option<StatementSchedule>> {
    let done = sqlx::query(
        "UPDATE statement_schedules
         SET status = $2,
             next_run_on = $3,
             updated_at = $4
         WHERE id = $1",
    )
    .bind(id)
    .bind(status.as_str())
    .bind(next_run_on)
    .bind(now)
    .execute(&mut **tx)
    .await?;

    if done.rows_affected() == 0 {
        return Ok(None);
    }
    get_by_id(tx, id).await
}

/// Advances a schedule's `next_run_on` and records `last_run_at` after a
/// completed scheduled run.
pub async fn advance_after_run(
    tx: &mut Tx,
    id: Uuid,
    next_run_on: NaiveDate,
    ran_at: DateTime<Utc>,
) -> anyhow::Result<Option<StatementSchedule>> {
    let done = sqlx::query(
        "UPDATE statement_schedules
         SET next_run_on = $2,
             last_run_at = $3,
             updated_at = $3
         WHERE id = $1",
    )
    .bind(id)
    .bind(next_run_on)
    .bind(ran_at)
    .execute(&mut **tx)
    .await?;

    if done.rows_affected() == 0 {
        return Ok(None);
    }
    get_by_id(tx, id).await
}

/// Permanently deletes a statement schedule (`statement_schedule_runs.schedule_id`
/// becomes NULL so run history is preserved).
pub async fn delete(tx: &mut Tx, id: Uuid) -> anyhow::Result<bool> {
    let done = sqlx::query("DELETE FROM statement_schedules WHERE id = $1")
        .bind(id)
        .execute(&mut **tx)
        .await?;
    Ok(done.rows_affected() > 0)
}

/// Locks and returns all active schedules due on or before `run_on` for this
/// company, ordered deterministically by `next_run_on ASC, id ASC`.
pub async fn list_due_for_update(tx: &mut Tx, run_on: NaiveDate) -> anyhow::Result<Vec<StatementSchedule>> {
    let sql = format!(
        "SELECT {SCHEDULE_SELECT} \
         FROM statement_schedules s \
         LEFT JOIN people p ON p.id = s.created_by_person_id \
         WHERE s.status = 'active' \
           AND s.next_run_on IS NOT NULL \
           AND s.next_run_on <= $1 \
         ORDER BY s.next_run_on ASC, s.id ASC \
         FOR UPDATE OF s"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(run_on)
        .fetch_all(&mut **tx)
        .await?;
    rows.iter().map(schedule_from_row).collect()
}

/// Lists active (`archived_at IS NULL`) customer / both contact IDs not in
/// `excluded_contact_ids`, ordered deterministically by name and id.
pub async fn list_eligible_customer_ids(tx: &mut Tx, excluded_contact_ids: &[Uuid]) -> anyhow::Result<Vec<Uuid>> {
    let rows: Vec<Uuid> = sqlx::query_scalar(
        "SELECT id
         FROM contacts
         WHERE archived_at IS NULL
           AND contact_type IN ('customer', 'both')
           AND NOT (id = ANY($1))
         ORDER BY lower(name) ASC, name ASC, id ASC",
    )
    .bind(excluded_contact_ids)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows)
}

/// Returns contact IDs that already had a `contact_statement_email_sent` event
/// emitted for `schedule_run_key`, so a same-day rerun never sends a duplicate
/// statement to the same customer.
pub async fn already_sent_contacts_for_run_key(tx: &mut Tx, schedule_run_key: &str) -> anyhow::Result<HashSet<Uuid>> {
    let ids: Vec<Uuid> = sqlx::query_scalar(
        "SELECT DISTINCT entity_id
         FROM events
         WHERE kind = 'contact_statement_email_sent'
           AND entity_id IS NOT NULL
           AND payload->>'schedule_run_key' = $1",
    )
    .bind(schedule_run_key)
    .fetch_all(&mut **tx)
    .await?;
    Ok(ids.into_iter().collect())
}

/// Records one row in `statement_schedule_runs`.
pub async fn record_run(
    tx: &mut Tx,
    company_id: Uuid,
    run: NewStatementScheduleRun<'_>,
    now: DateTime<Utc>,
) -> anyhow::Result<StatementScheduleRun> {
    let sql = format!(
        "INSERT INTO statement_schedule_runs ( \
             id, company_id, schedule_id, schedule_name, run_key, run_on, \
             from_date, to_date, currency, status, sent_count, skipped_count, \
             skipped, error, created_at, updated_at \
         ) VALUES ( \
             $1, $2, $3, $4, $5, $6, \
             $7, $8, $9, $10, $11, $12, \
             $13, $14, $15, $15 \
         ) RETURNING {RUN_SELECT}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(run.id)
        .bind(company_id)
        .bind(run.schedule_id)
        .bind(run.schedule_name)
        .bind(run.run_key)
        .bind(run.run_on)
        .bind(run.from_date)
        .bind(run.to_date)
        .bind(run.currency)
        .bind(run.status.as_str())
        .bind(run.sent_count)
        .bind(run.skipped_count)
        .bind(run.skipped)
        .bind(run.error)
        .bind(now)
        .fetch_one(&mut **tx)
        .await?;
    run_from_row(&row)
}

/// Adjusts a persisted `statement_schedule_runs` row if an enqueued statement
/// email fails permanently during post-commit delivery (decrements `sent_count`,
/// increments `skipped_count`, and appends `skipped_entry` to `skipped`).
pub async fn record_post_commit_delivery_failure(
    tx: &mut Tx,
    run_id: Uuid,
    skipped_entry: &Value,
    now: DateTime<Utc>,
) -> anyhow::Result<Option<StatementScheduleRun>> {
    let sql = format!(
        "UPDATE statement_schedule_runs \
         SET sent_count = GREATEST(0, sent_count - 1), \
             skipped_count = skipped_count + 1, \
             skipped = skipped || jsonb_build_array($2::jsonb), \
             updated_at = $3 \
         WHERE id = $1 \
         RETURNING {RUN_SELECT}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(run_id)
        .bind(skipped_entry)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(run_from_row).transpose()
}

/// Lists run history newest first, optionally filtered by `schedule_id`.
pub async fn list_runs(
    tx: &mut Tx,
    schedule_id: Option<Uuid>,
    limit: i64,
) -> anyhow::Result<Vec<StatementScheduleRun>> {
    let clamped = limit.clamp(1, 100);
    let sql = format!(
        "SELECT {RUN_SELECT} \
         FROM statement_schedule_runs \
         WHERE ($1::uuid IS NULL OR schedule_id = $1) \
         ORDER BY created_at DESC, id DESC \
         LIMIT $2"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(schedule_id)
        .bind(clamped)
        .fetch_all(&mut **tx)
        .await?;
    rows.iter().map(run_from_row).collect()
}

/// Aggregates SES delivery tracking events (`statement_email_delivered`,
/// `statement_email_opened`, `statement_email_link_clicked`,
/// `statement_email_bounced`, `statement_email_complaint`) grouped by
/// `schedule_run_key`.
pub async fn delivery_summaries_for_run_keys(
    tx: &mut Tx,
    run_keys: &[String],
) -> anyhow::Result<HashMap<String, ScheduleDeliverySummary>> {
    let mut out: HashMap<String, ScheduleDeliverySummary> = HashMap::new();
    if run_keys.is_empty() {
        return Ok(out);
    }

    let rows = sqlx::query(
        "SELECT payload->>'schedule_run_key' AS run_key,
                kind,
                COUNT(*)::bigint AS n
         FROM events
         WHERE kind IN (
             'statement_email_delivered',
             'statement_email_opened',
             'statement_email_link_clicked',
             'statement_email_bounced',
             'statement_email_complaint'
         )
           AND payload->>'schedule_run_key' = ANY($1)
         GROUP BY payload->>'schedule_run_key', kind",
    )
    .bind(run_keys)
    .fetch_all(&mut **tx)
    .await?;

    for row in rows {
        let Some(run_key) = row.get::<Option<String>, _>("run_key") else {
            continue;
        };
        let kind: &str = row.get("kind");
        let n: i64 = row.get("n");
        let entry = out.entry(run_key).or_default();
        match kind {
            "statement_email_delivered" => entry.delivered += n,
            "statement_email_opened" => entry.opened += n,
            "statement_email_link_clicked" => entry.clicked += n,
            "statement_email_bounced" => entry.bounced += n,
            "statement_email_complaint" => entry.complaints += n,
            _ => {}
        }
    }

    Ok(out)
}

/// Lists distinct `company_id`s that have at least one active statement
/// schedule due on or before `run_on`. Runs in an unscoped transaction via the
/// narrow `statement_schedules_due_worker_lookup` SELECT policy and resets the
/// GUC immediately before returning.
pub async fn list_due_company_ids(tx: &mut Tx, run_on: NaiveDate) -> anyhow::Result<Vec<Uuid>> {
    sqlx::query("SELECT set_config('visibooks.statement_schedule_worker', '1', true)")
        .execute(&mut **tx)
        .await?;

    let rows: Result<Vec<Uuid>, _> = sqlx::query_scalar(
        "SELECT DISTINCT company_id
         FROM statement_schedules
         WHERE status = 'active'
           AND next_run_on IS NOT NULL
           AND next_run_on <= $1
         ORDER BY company_id ASC",
    )
    .bind(run_on)
    .fetch_all(&mut **tx)
    .await;

    if rows.is_ok() {
        sqlx::query("SELECT set_config('visibooks.statement_schedule_worker', '', true)")
            .execute(&mut **tx)
            .await?;
    }

    Ok(rows?)
}

/// Idempotently inserts or updates an imported Rails `books_statement_schedules`
/// row inside the company's transaction.
pub async fn upsert_for_import(
    tx: &mut Tx,
    company_id: Uuid,
    existing_id: Option<Uuid>,
    import: &ImportStatementSchedule<'_>,
) -> anyhow::Result<(StatementSchedule, UpsertOutcome)> {
    let (dom_int, dom_last) = import.day_of_month.map(DayOfMonth::to_db).unwrap_or((None, false));

    if let Some(id) = existing_id
        && let Some(current) = get_by_id(tx, id).await?
    {
        let unchanged = current.name == import.name
            && current.status == import.status
            && current.frequency == import.frequency
            && current.day_of_week == import.day_of_week
            && current.day_of_month == import.day_of_month
            && current.start_on == import.start_on
            && current.lookback_days == import.lookback_days
            && current.subject_template == import.subject_template
            && current.body_template == import.body_template
            && current.cc_emails == import.cc_emails
            && current.excluded_contact_ids == import.excluded_contact_ids
            && current.next_run_on == import.next_run_on
            && current.last_run_at == import.last_run_at
            && current.created_by_person_id == import.created_by_person_id;
        if unchanged {
            return Ok((current, UpsertOutcome::Unchanged));
        }

        sqlx::query(
            "UPDATE statement_schedules
             SET name = $2,
                 status = $3,
                 frequency = $4,
                 day_of_week = $5,
                 day_of_month = $6,
                 day_of_month_last = $7,
                 start_on = $8,
                 lookback_days = $9,
                 subject_template = $10,
                 body_template = $11,
                 cc_emails = $12,
                 excluded_contact_ids = $13,
                 next_run_on = $14,
                 last_run_at = $15,
                 created_by_person_id = $16,
                 updated_at = $17
             WHERE id = $1",
        )
        .bind(id)
        .bind(import.name)
        .bind(import.status.as_str())
        .bind(import.frequency.as_str())
        .bind(import.day_of_week.map(i16::from))
        .bind(dom_int)
        .bind(dom_last)
        .bind(import.start_on)
        .bind(import.lookback_days)
        .bind(import.subject_template)
        .bind(import.body_template)
        .bind(import.cc_emails)
        .bind(import.excluded_contact_ids)
        .bind(import.next_run_on)
        .bind(import.last_run_at)
        .bind(import.created_by_person_id)
        .bind(import.updated_at)
        .execute(&mut **tx)
        .await?;

        let updated = get_by_id(tx, id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("updated statement_schedule {id} disappeared"))?;
        return Ok((updated, UpsertOutcome::Updated));
    }

    let id = existing_id.unwrap_or_else(new_id);
    sqlx::query(
        "INSERT INTO statement_schedules (
             id, company_id, name, status, frequency,
             day_of_week, day_of_month, day_of_month_last,
             start_on, lookback_days, subject_template, body_template,
             cc_emails, excluded_contact_ids, next_run_on, last_run_at,
             created_by_person_id, created_at, updated_at
         ) VALUES (
             $1, $2, $3, $4, $5,
             $6, $7, $8,
             $9, $10, $11, $12,
             $13, $14, $15, $16,
             $17, $18, $19
         )",
    )
    .bind(id)
    .bind(company_id)
    .bind(import.name)
    .bind(import.status.as_str())
    .bind(import.frequency.as_str())
    .bind(import.day_of_week.map(i16::from))
    .bind(dom_int)
    .bind(dom_last)
    .bind(import.start_on)
    .bind(import.lookback_days)
    .bind(import.subject_template)
    .bind(import.body_template)
    .bind(import.cc_emails)
    .bind(import.excluded_contact_ids)
    .bind(import.next_run_on)
    .bind(import.last_run_at)
    .bind(import.created_by_person_id)
    .bind(import.created_at)
    .bind(import.updated_at)
    .execute(&mut **tx)
    .await?;

    let created = get_by_id(tx, id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("imported statement_schedule {id} disappeared"))?;
    Ok((created, UpsertOutcome::Inserted))
}
