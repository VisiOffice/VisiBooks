//! Imports Rails `books_reminder_policies`, `books_reminder_steps`, and
//! `books_invoice_reminders` (team-owned rows) into VisiBooks
//! `reminder_policies`, `reminder_steps`, and `invoice_reminders`, recording
//! ID mappings in `import_id_map`.
//!
//! Never aborts on one bad or colliding row: every row runs in its own
//! savepoint and bad/unresolvable rows are flagged and skipped.

use chrono::{DateTime, NaiveDate, Utc};
use sqlx::Row;
use visibooks_domain::reminder::{
    MAX_BODY_TEMPLATE_CHARS, MAX_POLICY_NAME_CHARS, MAX_SUBJECT_TEMPLATE_CHARS, ReminderSeverity, ReminderStatus,
};
use visibooks_store::reminders::{
    self as store_rem, ImportInvoiceReminder, ImportReminderPolicy, ImportReminderStep, WriteError,
};

use crate::ImportContext;
use crate::importers::invoices::RAILS_TABLE_INVOICES;
use crate::importers::{BoxFuture, TableImporter};
use crate::report::TableOutcome;

pub const RAILS_TABLE_REMINDER_POLICIES: &str = "books_reminder_policies";
pub const RAILS_TABLE_REMINDER_STEPS: &str = "books_reminder_steps";
pub const RAILS_TABLE_INVOICE_REMINDERS: &str = "books_invoice_reminders";

pub struct ReminderPoliciesImporter;
pub struct ReminderStepsImporter;
pub struct InvoiceRemindersImporter;

impl TableImporter for ReminderPoliciesImporter {
    fn table_name(&self) -> &'static str {
        RAILS_TABLE_REMINDER_POLICIES
    }

    fn import<'a>(&'a self, cx: &'a mut ImportContext) -> BoxFuture<'a, anyhow::Result<TableOutcome>> {
        Box::pin(async move {
            let mut outcome = TableOutcome::new(RAILS_TABLE_REMINDER_POLICIES);
            if !cx.rails_table_exists(RAILS_TABLE_REMINDER_POLICIES).await? {
                return Ok(outcome);
            }

            let rows = sqlx::query(
                "SELECT id, name, is_default, active,
                        created_at::timestamptz AS created_at,
                        updated_at::timestamptz AS updated_at
                 FROM books_reminder_policies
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

            let existing_map = cx.load_id_map(RAILS_TABLE_REMINDER_POLICIES).await?;

            for row in rows {
                let rails_id: i64 = row.get("id");
                let raw_name: Option<String> = row.get("name");
                let is_default: bool = row.get("is_default");
                let active: bool = row.get("active");
                let created_at: DateTime<Utc> = row.get("created_at");
                let updated_at: DateTime<Utc> = row.get("updated_at");

                let Some(trimmed) = raw_name.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "empty_name",
                        format!("Rails reminder_policy {rails_id} has blank name; skipped"),
                    );
                    continue;
                };
                let name = if trimmed.chars().count() > MAX_POLICY_NAME_CHARS {
                    outcome.flag(
                        rails_id,
                        "field_too_long",
                        format!(
                            "Rails reminder_policy {rails_id} name exceeds {MAX_POLICY_NAME_CHARS} chars; truncated"
                        ),
                    );
                    trimmed.chars().take(MAX_POLICY_NAME_CHARS).collect::<String>()
                } else {
                    trimmed.to_owned()
                };

                let existing_id = existing_map.get(&rails_id).copied();
                let imp = ImportReminderPolicy {
                    name: &name,
                    is_default,
                    active,
                    created_at,
                    updated_at,
                };

                match store_rem::import_upsert_policy_in_savepoint(&mut cx.target_tx, cx.company_id, existing_id, &imp)
                    .await
                {
                    Ok((policy, upsert)) => {
                        cx.record_id(RAILS_TABLE_REMINDER_POLICIES, rails_id, policy.id).await?;
                        outcome.record_upsert(upsert);
                    }
                    Err(WriteError::DuplicateDefaultPolicy) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "duplicate_default_policy",
                            format!(
                                "Rails reminder_policy {rails_id} ({name:?}) conflicts with an existing default policy; skipped"
                            ),
                        );
                    }
                    Err(WriteError::Db(err)) => return Err(err),
                    Err(other) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "import_conflict",
                            format!("Rails reminder_policy {rails_id} could not be imported: {other}"),
                        );
                    }
                }
            }

            Ok(outcome)
        })
    }
}

impl TableImporter for ReminderStepsImporter {
    fn table_name(&self) -> &'static str {
        RAILS_TABLE_REMINDER_STEPS
    }

    fn import<'a>(&'a self, cx: &'a mut ImportContext) -> BoxFuture<'a, anyhow::Result<TableOutcome>> {
        Box::pin(async move {
            let mut outcome = TableOutcome::new(RAILS_TABLE_REMINDER_STEPS);
            if !cx.rails_table_exists(RAILS_TABLE_REMINDER_STEPS).await?
                || !cx.rails_table_exists(RAILS_TABLE_REMINDER_POLICIES).await?
            {
                return Ok(outcome);
            }

            let rows = sqlx::query(
                "SELECT s.id, s.reminder_policy_id, s.position, s.offset_days,
                        s.severity, s.subject_template, s.body_template,
                        s.created_at::timestamptz AS created_at,
                        s.updated_at::timestamptz AS updated_at
                 FROM books_reminder_steps s
                 JOIN books_reminder_policies p ON p.id = s.reminder_policy_id
                 WHERE p.owner_type = $1 AND p.owner_id = $2
                 ORDER BY s.reminder_policy_id, s.position, s.id",
            )
            .bind(cx.rails_owner_type)
            .bind(cx.rails_company_id)
            .fetch_all(&mut *cx.rails_tx)
            .await?;

            if rows.is_empty() {
                return Ok(outcome);
            }

            let existing_map = cx.load_id_map(RAILS_TABLE_REMINDER_STEPS).await?;
            let policy_map = cx.load_id_map(RAILS_TABLE_REMINDER_POLICIES).await?;

            for row in rows {
                let rails_id: i64 = row.get("id");
                let rails_policy_id: i64 = row.get("reminder_policy_id");
                let position: i32 = row.get("position");
                let offset_days: i32 = row.get("offset_days");
                let raw_severity: i32 = row.get("severity");
                let raw_subject: Option<String> = row.get("subject_template");
                let raw_body: Option<String> = row.get("body_template");
                let created_at: DateTime<Utc> = row.get("created_at");
                let updated_at: DateTime<Utc> = row.get("updated_at");

                let Some(&reminder_policy_id) = policy_map.get(&rails_policy_id) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "missing_policy",
                        format!(
                            "Rails reminder_step {rails_id} references unimported reminder_policy_id {rails_policy_id}; skipped"
                        ),
                    );
                    continue;
                };

                if position < 0 {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "negative_position",
                        format!("Rails reminder_step {rails_id} has negative position {position}; skipped"),
                    );
                    continue;
                }

                let Some(severity) = ReminderSeverity::from_rails_enum(raw_severity) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "unknown_severity",
                        format!("Rails reminder_step {rails_id} has unknown severity value {raw_severity}; skipped"),
                    );
                    continue;
                };

                let Some(trimmed_subj) = raw_subject.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "empty_subject_template",
                        format!("Rails reminder_step {rails_id} has blank subject_template; skipped"),
                    );
                    continue;
                };
                let subject_template = if trimmed_subj.chars().count() > MAX_SUBJECT_TEMPLATE_CHARS {
                    outcome.flag(
                        rails_id,
                        "field_too_long",
                        format!(
                            "Rails reminder_step {rails_id} subject_template exceeds {MAX_SUBJECT_TEMPLATE_CHARS} chars; truncated"
                        ),
                    );
                    trimmed_subj
                        .chars()
                        .take(MAX_SUBJECT_TEMPLATE_CHARS)
                        .collect::<String>()
                } else {
                    trimmed_subj.to_owned()
                };

                let body_template = raw_body
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|s| {
                        if s.chars().count() > MAX_BODY_TEMPLATE_CHARS {
                            outcome.flag(
                                rails_id,
                                "field_too_long",
                                format!(
                                    "Rails reminder_step {rails_id} body_template exceeds {MAX_BODY_TEMPLATE_CHARS} chars; truncated"
                                ),
                            );
                            s.chars().take(MAX_BODY_TEMPLATE_CHARS).collect::<String>()
                        } else {
                            s.to_owned()
                        }
                    });

                let existing_id = existing_map.get(&rails_id).copied();
                let imp = ImportReminderStep {
                    reminder_policy_id,
                    position,
                    offset_days,
                    severity,
                    subject_template: &subject_template,
                    body_template: body_template.as_deref(),
                    created_at,
                    updated_at,
                };

                match store_rem::import_upsert_step_in_savepoint(&mut cx.target_tx, cx.company_id, existing_id, &imp)
                    .await
                {
                    Ok((step, upsert)) => {
                        cx.record_id(RAILS_TABLE_REMINDER_STEPS, rails_id, step.id).await?;
                        outcome.record_upsert(upsert);
                    }
                    Err(WriteError::DuplicateStepPosition) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "duplicate_step_position",
                            format!(
                                "Rails reminder_step {rails_id} collides on position {position} within policy {rails_policy_id}; skipped"
                            ),
                        );
                    }
                    Err(WriteError::Db(err)) => return Err(err),
                    Err(other) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "import_conflict",
                            format!("Rails reminder_step {rails_id} could not be imported: {other}"),
                        );
                    }
                }
            }

            Ok(outcome)
        })
    }
}

impl TableImporter for InvoiceRemindersImporter {
    fn table_name(&self) -> &'static str {
        RAILS_TABLE_INVOICE_REMINDERS
    }

    fn import<'a>(&'a self, cx: &'a mut ImportContext) -> BoxFuture<'a, anyhow::Result<TableOutcome>> {
        Box::pin(async move {
            let mut outcome = TableOutcome::new(RAILS_TABLE_INVOICE_REMINDERS);
            if !cx.rails_table_exists(RAILS_TABLE_INVOICE_REMINDERS).await?
                || !cx.rails_table_exists(RAILS_TABLE_INVOICES).await?
            {
                return Ok(outcome);
            }

            let rows = sqlx::query(
                "SELECT r.id, r.invoice_id, r.reminder_step_id, r.scheduled_date,
                        r.status, r.sent_at::timestamptz AS sent_at, r.suppression_reason,
                        r.created_at::timestamptz AS created_at,
                        r.updated_at::timestamptz AS updated_at
                 FROM books_invoice_reminders r
                 JOIN books_invoices i ON i.id = r.invoice_id
                 WHERE i.owner_type = $1 AND i.owner_id = $2
                 ORDER BY r.id",
            )
            .bind(cx.rails_owner_type)
            .bind(cx.rails_company_id)
            .fetch_all(&mut *cx.rails_tx)
            .await?;

            if rows.is_empty() {
                return Ok(outcome);
            }

            let existing_map = cx.load_id_map(RAILS_TABLE_INVOICE_REMINDERS).await?;
            let invoice_map = cx.load_id_map(RAILS_TABLE_INVOICES).await?;
            let step_map = cx.load_id_map(RAILS_TABLE_REMINDER_STEPS).await?;

            for row in rows {
                let rails_id: i64 = row.get("id");
                let rails_invoice_id: i64 = row.get("invoice_id");
                let rails_step_id: i64 = row.get("reminder_step_id");
                let scheduled_date: NaiveDate = row.get("scheduled_date");
                let raw_status: i32 = row.get("status");
                let sent_at: Option<DateTime<Utc>> = row.get("sent_at");
                let raw_reason: Option<String> = row.get("suppression_reason");
                let created_at: DateTime<Utc> = row.get("created_at");
                let updated_at: DateTime<Utc> = row.get("updated_at");

                let Some(&invoice_id) = invoice_map.get(&rails_invoice_id) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "missing_invoice",
                        format!(
                            "Rails invoice_reminder {rails_id} references unimported invoice_id {rails_invoice_id}; skipped"
                        ),
                    );
                    continue;
                };

                let Some(&reminder_step_id) = step_map.get(&rails_step_id) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "missing_reminder_step",
                        format!(
                            "Rails invoice_reminder {rails_id} references unimported reminder_step_id {rails_step_id}; skipped"
                        ),
                    );
                    continue;
                };

                let Some(status) = ReminderStatus::from_rails_enum(raw_status) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "unknown_status",
                        format!("Rails invoice_reminder {rails_id} has unknown status value {raw_status}; skipped"),
                    );
                    continue;
                };

                let suppression_reason = raw_reason
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|s| s.chars().take(200).collect::<String>());

                let existing_id = existing_map.get(&rails_id).copied();
                let imp = ImportInvoiceReminder {
                    invoice_id,
                    reminder_step_id,
                    scheduled_date,
                    status,
                    sent_at,
                    suppression_reason: suppression_reason.as_deref(),
                    created_at,
                    updated_at,
                };

                match store_rem::import_upsert_reminder_in_savepoint(
                    &mut cx.target_tx,
                    cx.company_id,
                    existing_id,
                    &imp,
                )
                .await
                {
                    Ok((rem, upsert)) => {
                        cx.record_id(RAILS_TABLE_INVOICE_REMINDERS, rails_id, rem.id).await?;
                        outcome.record_upsert(upsert);
                    }
                    Err(WriteError::DuplicateInvoiceStep) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "duplicate_invoice_step",
                            format!(
                                "Rails invoice_reminder {rails_id} duplicates (invoice {rails_invoice_id}, step {rails_step_id}); skipped"
                            ),
                        );
                    }
                    Err(WriteError::Db(err)) => return Err(err),
                    Err(other) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "import_conflict",
                            format!("Rails invoice_reminder {rails_id} could not be imported: {other}"),
                        );
                    }
                }
            }

            Ok(outcome)
        })
    }
}
