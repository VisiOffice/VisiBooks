//! Imports Rails `books_statement_schedules` rows for a company into VisiBooks
//! `statement_schedules` (issue #81).
//!
//! - Maps `created_by_user_id` through `users` (clears and flags if absent)
//! - Maps `excluded_contact_ids` through `books_contacts` (drops and flags
//!   unmapped contact IDs while preserving mapped ones)
//! - Strips and flags invalid `cc_emails` rather than aborting a schedule
//! - Preserves `last_run_at`, `next_run_on`, `created_at`, `updated_at`
//! - Records `(company_id, "books_statement_schedules", rails_id) -> id` in
//!   `import_id_map` for idempotent re-runs.

use std::collections::HashSet;

use chrono::{DateTime, NaiveDate, Utc};
use sqlx::Row;
use uuid::Uuid;
use visibooks_domain::mail;
use visibooks_domain::statement_schedule::{
    self as domain, DEFAULT_SCHEDULE_BODY_TEMPLATE, DEFAULT_SCHEDULE_SUBJECT_TEMPLATE, DayOfMonth,
    MAX_BODY_TEMPLATE_CHARS, MAX_LOOKBACK_DAYS, MAX_NAME_CHARS, MAX_SUBJECT_TEMPLATE_CHARS, MIN_LOOKBACK_DAYS,
    ScheduleFrequency, ScheduleStatus,
};
use visibooks_store::statement_schedules::{self as store_schedules, ImportStatementSchedule};

use crate::ImportContext;
use crate::importers::contacts::RAILS_TABLE_CONTACTS;
use crate::importers::people::RAILS_TABLE_USERS;
use crate::importers::{BoxFuture, TableImporter};
use crate::report::TableOutcome;

pub const RAILS_TABLE_STATEMENT_SCHEDULES: &str = "books_statement_schedules";

pub struct StatementSchedulesImporter;

impl TableImporter for StatementSchedulesImporter {
    fn table_name(&self) -> &'static str {
        RAILS_TABLE_STATEMENT_SCHEDULES
    }

    fn import<'a>(&'a self, cx: &'a mut ImportContext) -> BoxFuture<'a, anyhow::Result<TableOutcome>> {
        Box::pin(async move {
            let mut outcome = TableOutcome::new(RAILS_TABLE_STATEMENT_SCHEDULES);
            if !cx.rails_table_exists(RAILS_TABLE_STATEMENT_SCHEDULES).await? {
                return Ok(outcome);
            }

            let rows = sqlx::query(
                "SELECT id,
                        name,
                        status,
                        frequency,
                        day_of_week,
                        day_of_month,
                        start_on,
                        lookback_days,
                        subject_template,
                        body_template,
                        cc_emails,
                        excluded_contact_ids,
                        next_run_on,
                        last_run_at::timestamptz AS last_run_at,
                        created_by_user_id,
                        created_at::timestamptz AS created_at,
                        updated_at::timestamptz AS updated_at
                 FROM books_statement_schedules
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

            let existing_map = cx.load_id_map(RAILS_TABLE_STATEMENT_SCHEDULES).await?;
            let contacts_map = cx.load_id_map(RAILS_TABLE_CONTACTS).await?;
            let users_map = cx.load_id_map(RAILS_TABLE_USERS).await?;

            for row in rows {
                let rails_id: i64 = row.get("id");
                let raw_name: String = row.get("name");
                let raw_status: i32 = row.get("status");
                let raw_frequency: i32 = row.get("frequency");
                let raw_dow: Option<i32> = row.get("day_of_week");
                let raw_dom: Option<i32> = row.get("day_of_month");
                let start_on: NaiveDate = row.get("start_on");
                let lookback_days: i32 = row.get("lookback_days");
                let raw_subject: String = row.get("subject_template");
                let raw_body: String = row.get("body_template");
                let raw_cc: Option<Vec<String>> = row.get("cc_emails");
                let raw_excluded: Option<Vec<i64>> = row.get("excluded_contact_ids");
                let raw_next_run_on: Option<NaiveDate> = row.get("next_run_on");
                let last_run_at: Option<DateTime<Utc>> = row.get("last_run_at");
                let rails_created_by: i64 = row.get("created_by_user_id");
                let created_at: DateTime<Utc> = row.get("created_at");
                let updated_at: DateTime<Utc> = row.get("updated_at");

                let name = raw_name.trim();
                if name.is_empty() || name.chars().count() > MAX_NAME_CHARS {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "invalid_name",
                        format!("Rails statement_schedule {rails_id} has invalid name {raw_name:?}; skipped"),
                    );
                    continue;
                }

                let Some(status) = ScheduleStatus::from_rails_enum(raw_status) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "unknown_status",
                        format!("Rails statement_schedule {rails_id} has unknown status {raw_status}; skipped"),
                    );
                    continue;
                };

                let Some(frequency) = ScheduleFrequency::from_rails_enum(raw_frequency) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "unknown_frequency",
                        format!("Rails statement_schedule {rails_id} has unknown frequency {raw_frequency}; skipped"),
                    );
                    continue;
                };

                if !(MIN_LOOKBACK_DAYS..=MAX_LOOKBACK_DAYS).contains(&lookback_days) {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "invalid_lookback_days",
                        format!(
                            "Rails statement_schedule {rails_id} has invalid lookback_days {lookback_days}; skipped"
                        ),
                    );
                    continue;
                }

                let (day_of_week, day_of_month) = match frequency {
                    ScheduleFrequency::Weekly => {
                        let dow = match raw_dow {
                            Some(d) if (0..=6).contains(&d) => d as u8,
                            Some(bad) => {
                                outcome.record_skipped();
                                outcome.flag(
                                    rails_id,
                                    "invalid_day_of_week",
                                    format!(
                                        "Rails statement_schedule {rails_id} has invalid day_of_week {bad}; skipped"
                                    ),
                                );
                                continue;
                            }
                            None => {
                                let d = domain::default_day_of_week(start_on);
                                outcome.flag(
                                    rails_id,
                                    "missing_day_of_week_defaulted",
                                    format!(
                                        "Rails weekly statement_schedule {rails_id} had null day_of_week; defaulted to {d} from start_on"
                                    ),
                                );
                                d
                            }
                        };
                        (Some(dow), None)
                    }
                    ScheduleFrequency::Monthly => {
                        let dom = match raw_dom {
                            Some(d) if (1..=28).contains(&d) => DayOfMonth::Day(d as u8),
                            Some(d) if (29..=31).contains(&d) => {
                                outcome.flag(
                                    rails_id,
                                    "day_of_month_mapped_to_last",
                                    format!(
                                        "Rails monthly statement_schedule {rails_id} had day_of_month {d}; mapped to \"last\""
                                    ),
                                );
                                DayOfMonth::Last
                            }
                            Some(bad) => {
                                outcome.record_skipped();
                                outcome.flag(
                                    rails_id,
                                    "invalid_day_of_month",
                                    format!(
                                        "Rails statement_schedule {rails_id} has invalid day_of_month {bad}; skipped"
                                    ),
                                );
                                continue;
                            }
                            None => {
                                let d = DayOfMonth::default_from_date(start_on);
                                outcome.flag(
                                    rails_id,
                                    "missing_day_of_month_defaulted",
                                    format!(
                                        "Rails monthly statement_schedule {rails_id} had null day_of_month; defaulted to {d} from start_on"
                                    ),
                                );
                                d
                            }
                        };
                        (None, Some(dom))
                    }
                };

                let subject_trimmed = raw_subject.trim();
                let subject_template = if subject_trimmed.is_empty() {
                    outcome.flag(
                        rails_id,
                        "blank_template_defaulted",
                        format!("Rails statement_schedule {rails_id} had blank subject_template; defaulted"),
                    );
                    DEFAULT_SCHEDULE_SUBJECT_TEMPLATE.to_owned()
                } else if subject_trimmed.chars().count() > MAX_SUBJECT_TEMPLATE_CHARS {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "template_too_long",
                        format!(
                            "Rails statement_schedule {rails_id} subject_template exceeds {MAX_SUBJECT_TEMPLATE_CHARS} chars; skipped"
                        ),
                    );
                    continue;
                } else {
                    subject_trimmed.to_owned()
                };

                let body_trimmed = raw_body.trim();
                let body_template = if body_trimmed.is_empty() {
                    outcome.flag(
                        rails_id,
                        "blank_template_defaulted",
                        format!("Rails statement_schedule {rails_id} had blank body_template; defaulted"),
                    );
                    DEFAULT_SCHEDULE_BODY_TEMPLATE.to_owned()
                } else if body_trimmed.chars().count() > MAX_BODY_TEMPLATE_CHARS {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "template_too_long",
                        format!(
                            "Rails statement_schedule {rails_id} body_template exceeds {MAX_BODY_TEMPLATE_CHARS} chars; skipped"
                        ),
                    );
                    continue;
                } else {
                    body_trimmed.to_owned()
                };

                // Normalize CC emails individually so one bad CC address does not drop the schedule.
                let mut seen_cc = HashSet::new();
                let mut cc_emails = Vec::new();
                for entry in raw_cc.unwrap_or_default() {
                    for part in entry.split(',') {
                        let trimmed = part.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        match mail::validate_email_address(trimmed) {
                            Ok(valid) => {
                                if seen_cc.insert(valid.to_ascii_lowercase()) {
                                    cc_emails.push(valid);
                                }
                            }
                            Err(_) => {
                                outcome.flag(
                                    rails_id,
                                    "invalid_cc_email",
                                    format!(
                                        "Rails statement_schedule {rails_id} has invalid cc_email {trimmed:?}; omitted"
                                    ),
                                );
                            }
                        }
                    }
                }

                // Map excluded_contact_ids through books_contacts; flag missing contacts without dropping the schedule.
                let mut seen_excluded = HashSet::new();
                let mut excluded_contact_ids: Vec<Uuid> = Vec::new();
                for rails_contact_id in raw_excluded.unwrap_or_default() {
                    match contacts_map.get(&rails_contact_id).copied() {
                        Some(cid) => {
                            if seen_excluded.insert(cid) {
                                excluded_contact_ids.push(cid);
                            }
                        }
                        None => {
                            outcome.flag(
                                rails_id,
                                "missing_excluded_contact",
                                format!(
                                    "Rails statement_schedule {rails_id} excludes unimported contact_id {rails_contact_id}; omitted"
                                ),
                            );
                        }
                    }
                }

                let created_by_person_id = match users_map.get(&rails_created_by).copied() {
                    Some(pid) => Some(pid),
                    None => {
                        outcome.flag(
                            rails_id,
                            "missing_created_by_user",
                            format!(
                                "Rails statement_schedule {rails_id} references unimported created_by_user_id {rails_created_by}; imported with null creator"
                            ),
                        );
                        None
                    }
                };

                let next_run_on = match status {
                    ScheduleStatus::Paused => {
                        if raw_next_run_on.is_some() {
                            outcome.flag(
                                rails_id,
                                "paused_schedule_had_next_run_on",
                                format!(
                                    "Rails paused statement_schedule {rails_id} had non-null next_run_on; cleared"
                                ),
                            );
                        }
                        None
                    }
                    ScheduleStatus::Active => match raw_next_run_on {
                        Some(d) => Some(d),
                        None => {
                            let recomputed = domain::compute_next_run_on(
                                frequency,
                                day_of_week,
                                day_of_month,
                                start_on,
                                updated_at.date_naive(),
                            )?;
                            outcome.flag(
                                rails_id,
                                "missing_next_run_on_recomputed",
                                format!(
                                    "Rails active statement_schedule {rails_id} had null next_run_on; recomputed {recomputed}"
                                ),
                            );
                            Some(recomputed)
                        }
                    },
                };

                let existing_id = existing_map.get(&rails_id).copied();
                let imported = ImportStatementSchedule {
                    name,
                    status,
                    frequency,
                    day_of_week,
                    day_of_month,
                    start_on,
                    lookback_days,
                    subject_template: &subject_template,
                    body_template: &body_template,
                    cc_emails: &cc_emails,
                    excluded_contact_ids: &excluded_contact_ids,
                    next_run_on,
                    last_run_at,
                    created_by_person_id,
                    created_at,
                    updated_at,
                };

                let (stored, upsert) =
                    store_schedules::upsert_for_import(&mut cx.target_tx, cx.company_id, existing_id, &imported).await?;
                cx.record_id(RAILS_TABLE_STATEMENT_SCHEDULES, rails_id, stored.id)
                    .await?;
                outcome.record_upsert(upsert);
            }

            Ok(outcome)
        })
    }
}
