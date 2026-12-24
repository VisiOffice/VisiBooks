//! Imports Rails `books_billing_plans`, `books_billing_plan_segments`, and
//! `books_scheduled_invoices` for a company into VisiBooks `billing_plans`,
//! `billing_plan_segments`, and `scheduled_invoices` (issue #82).
//!
//! - Maps `contact_id` through `books_contacts`, `revenue_account_id` through
//!   `books_accounts`, and `invoice_id` through `books_invoices`.
//! - Parses Rails `numeric(8, 4)` `escalation_percentage` as exact text via
//!   `EscalationPercentage::from_str` (zero floats).
//! - Runs every row in its own savepoint and flags/skips bad or unresolvable
//!   rows without aborting the company import.
//! - Records ID mappings in `import_id_map` for idempotent re-runs.

use chrono::{DateTime, NaiveDate, Utc};
use sqlx::Row;
use visibooks_domain::Cents;
use visibooks_domain::billing_plan::{
    BillingFrequency, BillingPlanStatus, DEFAULT_ESCALATION_INTERVAL_MONTHS, DueMode, EscalationPercentage,
    EscalationType, MAX_BILLING_DAY, MAX_HORIZON_MONTHS, MAX_PLAN_DESCRIPTION_CHARS, MAX_PLAN_NAME_CHARS,
    MAX_SEGMENT_DESCRIPTION_CHARS, MIN_BILLING_DAY, MIN_HORIZON_MONTHS, ScheduledInvoiceStatus, SegmentStatus,
};
use visibooks_domain::invoice as domain_invoice;
use visibooks_store::billing_plans::{
    self as store_bp, ImportBillingPlan, ImportBillingPlanSegment, ImportScheduledInvoice, WriteError,
};

use crate::ImportContext;
use crate::importers::accounts::RAILS_TABLE_ACCOUNTS;
use crate::importers::contacts::RAILS_TABLE_CONTACTS;
use crate::importers::invoices::RAILS_TABLE_INVOICES;
use crate::importers::{BoxFuture, TableImporter};
use crate::report::TableOutcome;

pub const RAILS_TABLE_BILLING_PLANS: &str = "books_billing_plans";
pub const RAILS_TABLE_BILLING_PLAN_SEGMENTS: &str = "books_billing_plan_segments";
pub const RAILS_TABLE_SCHEDULED_INVOICES: &str = "books_scheduled_invoices";

pub struct BillingPlansImporter;
pub struct BillingPlanSegmentsImporter;
pub struct ScheduledInvoicesImporter;

impl TableImporter for BillingPlansImporter {
    fn table_name(&self) -> &'static str {
        RAILS_TABLE_BILLING_PLANS
    }

    fn import<'a>(&'a self, cx: &'a mut ImportContext) -> BoxFuture<'a, anyhow::Result<TableOutcome>> {
        Box::pin(async move {
            let mut outcome = TableOutcome::new(RAILS_TABLE_BILLING_PLANS);
            if !cx.rails_table_exists(RAILS_TABLE_BILLING_PLANS).await? {
                return Ok(outcome);
            }

            let rows = sqlx::query(
                "SELECT id, contact_id, name, description, status,
                        effective_start, effective_end, currency, revenue_account_id,
                        due_mode, net_terms_days, due_day_of_month, schedule_horizon_months,
                        auto_post_due_invoices, auto_send_posted_invoices,
                        created_at::timestamptz AS created_at,
                        updated_at::timestamptz AS updated_at
                 FROM books_billing_plans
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

            let existing_map = cx.load_id_map(RAILS_TABLE_BILLING_PLANS).await?;
            let contacts_map = cx.load_id_map(RAILS_TABLE_CONTACTS).await?;
            let accounts_map = cx.load_id_map(RAILS_TABLE_ACCOUNTS).await?;

            for row in rows {
                let rails_id: i64 = row.get("id");
                let rails_contact_id: i64 = row.get("contact_id");
                let raw_name: Option<String> = row.get("name");
                let raw_description: Option<String> = row.get("description");
                let raw_status: i32 = row.get("status");
                let effective_start: NaiveDate = row.get("effective_start");
                let effective_end: Option<NaiveDate> = row.get("effective_end");
                let raw_currency: Option<String> = row.get("currency");
                let rails_revenue_account_id: Option<i64> = row.get("revenue_account_id");
                let raw_due_mode: String = row.get("due_mode");
                let net_terms_days: i32 = row.get("net_terms_days");
                let raw_due_day: Option<i32> = row.get("due_day_of_month");
                let raw_horizon: i32 = row.get("schedule_horizon_months");
                let auto_post_due_invoices: bool = row.get("auto_post_due_invoices");
                let auto_send_posted_invoices: bool = row.get("auto_send_posted_invoices");
                let created_at: DateTime<Utc> = row.get("created_at");
                let updated_at: DateTime<Utc> = row.get("updated_at");

                let Some(&contact_id) = contacts_map.get(&rails_contact_id) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "missing_contact",
                        format!(
                            "Rails billing_plan {rails_id} references unmapped contact {rails_contact_id}; skipped"
                        ),
                    );
                    continue;
                };

                let Some(trimmed_name) = raw_name.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "empty_name",
                        format!("Rails billing_plan {rails_id} has blank name; skipped"),
                    );
                    continue;
                };
                let name = if trimmed_name.chars().count() > MAX_PLAN_NAME_CHARS {
                    outcome.flag(
                        rails_id,
                        "field_too_long",
                        format!(
                            "Rails billing_plan {rails_id} name exceeds {MAX_PLAN_NAME_CHARS} chars; truncated"
                        ),
                    );
                    trimmed_name.chars().take(MAX_PLAN_NAME_CHARS).collect::<String>()
                } else {
                    trimmed_name.to_owned()
                };

                let description = raw_description
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|s| {
                        if s.chars().count() > MAX_PLAN_DESCRIPTION_CHARS {
                            outcome.flag(
                                rails_id,
                                "field_too_long",
                                format!(
                                    "Rails billing_plan {rails_id} description exceeds {MAX_PLAN_DESCRIPTION_CHARS} chars; truncated"
                                ),
                            );
                            s.chars().take(MAX_PLAN_DESCRIPTION_CHARS).collect::<String>()
                        } else {
                            s.to_owned()
                        }
                    });

                let Some(status) = BillingPlanStatus::from_rails_enum(raw_status) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "unknown_status",
                        format!("Rails billing_plan {rails_id} has unknown status {raw_status}; skipped"),
                    );
                    continue;
                };

                if let Some(end) = effective_end
                    && end < effective_start
                {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "invalid_effective_dates",
                        format!(
                            "Rails billing_plan {rails_id} has effective_end ({end}) before effective_start ({effective_start}); skipped"
                        ),
                    );
                    continue;
                }

                let Ok(currency) = domain_invoice::normalize_currency(raw_currency.as_deref()) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "invalid_currency",
                        format!("Rails billing_plan {rails_id} has invalid currency {raw_currency:?}; skipped"),
                    );
                    continue;
                };

                let revenue_account_id = match rails_revenue_account_id {
                    Some(aid) => match accounts_map.get(&aid).copied() {
                        Some(mapped) => Some(mapped),
                        None => {
                            outcome.flag(
                                rails_id,
                                "missing_revenue_account",
                                format!(
                                    "Rails billing_plan {rails_id} references unmapped revenue_account {aid}; cleared"
                                ),
                            );
                            None
                        }
                    },
                    None => None,
                };

                let Some(due_mode) = DueMode::parse(raw_due_mode.trim()) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "unknown_due_mode",
                        format!("Rails billing_plan {rails_id} has unknown due_mode {raw_due_mode:?}; skipped"),
                    );
                    continue;
                };

                if net_terms_days < 0 {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "invalid_net_terms_days",
                        format!("Rails billing_plan {rails_id} has negative net_terms_days {net_terms_days}; skipped"),
                    );
                    continue;
                }

                let due_day_of_month = match due_mode {
                    DueMode::NetTerms => {
                        if raw_due_day.is_some() {
                            outcome.flag(
                                rails_id,
                                "due_day_cleared_for_net_terms",
                                format!(
                                    "Rails net_terms billing_plan {rails_id} had due_day_of_month {raw_due_day:?}; cleared"
                                ),
                            );
                        }
                        None
                    }
                    DueMode::DayOfMonth => match raw_due_day {
                        Some(d) if (1..=31).contains(&d) => Some(d as u8),
                        other => {
                            outcome.record_skipped();
                            outcome.flag(
                                rails_id,
                                "invalid_due_day_of_month",
                                format!(
                                    "Rails day_of_month billing_plan {rails_id} has invalid due_day_of_month {other:?}; skipped"
                                ),
                            );
                            continue;
                        }
                    },
                };

                if !(i32::from(MIN_HORIZON_MONTHS)..=i32::from(MAX_HORIZON_MONTHS)).contains(&raw_horizon) {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "invalid_schedule_horizon_months",
                        format!(
                            "Rails billing_plan {rails_id} has invalid schedule_horizon_months {raw_horizon}; skipped"
                        ),
                    );
                    continue;
                }
                let schedule_horizon_months = raw_horizon as u8;

                let existing_id = existing_map.get(&rails_id).copied();
                let imp = ImportBillingPlan {
                    contact_id,
                    name: &name,
                    description: description.as_deref(),
                    status,
                    effective_start,
                    effective_end,
                    currency: &currency,
                    revenue_account_id,
                    due_mode,
                    net_terms_days,
                    due_day_of_month,
                    schedule_horizon_months,
                    auto_post_due_invoices,
                    auto_send_posted_invoices,
                    created_at,
                    updated_at,
                };

                match store_bp::import_upsert_plan_in_savepoint(&mut cx.target_tx, cx.company_id, existing_id, &imp)
                    .await
                {
                    Ok((id, upsert)) => {
                        cx.record_id(RAILS_TABLE_BILLING_PLANS, rails_id, id).await?;
                        outcome.record_upsert(upsert);
                    }
                    Err(WriteError::Db(err)) => return Err(err),
                    Err(other) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "import_conflict",
                            format!("Rails billing_plan {rails_id} failed import: {other}"),
                        );
                    }
                }
            }

            Ok(outcome)
        })
    }
}

impl TableImporter for BillingPlanSegmentsImporter {
    fn table_name(&self) -> &'static str {
        RAILS_TABLE_BILLING_PLAN_SEGMENTS
    }

    fn import<'a>(&'a self, cx: &'a mut ImportContext) -> BoxFuture<'a, anyhow::Result<TableOutcome>> {
        Box::pin(async move {
            let mut outcome = TableOutcome::new(RAILS_TABLE_BILLING_PLAN_SEGMENTS);
            if !cx.rails_table_exists(RAILS_TABLE_BILLING_PLAN_SEGMENTS).await?
                || !cx.rails_table_exists(RAILS_TABLE_BILLING_PLANS).await?
            {
                return Ok(outcome);
            }

            let rows = sqlx::query(
                "SELECT s.id, s.billing_plan_id, s.position, s.line_description,
                        s.amount_cents, s.frequency, s.start_date, s.end_date,
                        s.billing_day, s.status, s.escalation_type,
                        s.escalation_amount_cents,
                        s.escalation_percentage::text AS escalation_percentage,
                        s.escalation_interval_months,
                        s.created_at::timestamptz AS created_at,
                        s.updated_at::timestamptz AS updated_at
                 FROM books_billing_plan_segments s
                 JOIN books_billing_plans p ON p.id = s.billing_plan_id
                 WHERE p.owner_type = $1 AND p.owner_id = $2
                 ORDER BY s.id",
            )
            .bind(cx.rails_owner_type)
            .bind(cx.rails_company_id)
            .fetch_all(&mut *cx.rails_tx)
            .await?;

            if rows.is_empty() {
                return Ok(outcome);
            }

            let existing_map = cx.load_id_map(RAILS_TABLE_BILLING_PLAN_SEGMENTS).await?;
            let plans_map = cx.load_id_map(RAILS_TABLE_BILLING_PLANS).await?;

            for row in rows {
                let rails_id: i64 = row.get("id");
                let rails_plan_id: i64 = row.get("billing_plan_id");
                let position: i32 = row.get("position");
                let raw_desc: Option<String> = row.get("line_description");
                let amount_cents: i64 = row.get("amount_cents");
                let raw_frequency: i32 = row.get("frequency");
                let start_date: NaiveDate = row.get("start_date");
                let end_date: Option<NaiveDate> = row.get("end_date");
                let raw_billing_day: i32 = row.get("billing_day");
                let raw_status: i32 = row.get("status");
                let raw_esc_type: i32 = row.get("escalation_type");
                let escalation_amount_cents: i64 = row.get("escalation_amount_cents");
                let raw_esc_pct: String = row.get("escalation_percentage");
                let raw_esc_interval: i32 = row.get("escalation_interval_months");
                let created_at: DateTime<Utc> = row.get("created_at");
                let updated_at: DateTime<Utc> = row.get("updated_at");

                let Some(&billing_plan_id) = plans_map.get(&rails_plan_id) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "missing_billing_plan",
                        format!(
                            "Rails billing_plan_segment {rails_id} references unmapped billing_plan {rails_plan_id}; skipped"
                        ),
                    );
                    continue;
                };

                if position <= 0 {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "invalid_position",
                        format!("Rails billing_plan_segment {rails_id} has non-positive position {position}; skipped"),
                    );
                    continue;
                }

                let Some(trimmed_desc) = raw_desc.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "empty_line_description",
                        format!("Rails billing_plan_segment {rails_id} has blank line_description; skipped"),
                    );
                    continue;
                };
                let line_description = if trimmed_desc.chars().count() > MAX_SEGMENT_DESCRIPTION_CHARS {
                    outcome.flag(
                        rails_id,
                        "field_too_long",
                        format!(
                            "Rails billing_plan_segment {rails_id} line_description exceeds {MAX_SEGMENT_DESCRIPTION_CHARS} chars; truncated"
                        ),
                    );
                    trimmed_desc
                        .chars()
                        .take(MAX_SEGMENT_DESCRIPTION_CHARS)
                        .collect::<String>()
                } else {
                    trimmed_desc.to_owned()
                };

                if amount_cents <= 0 {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "invalid_amount_cents",
                        format!(
                            "Rails billing_plan_segment {rails_id} has non-positive amount_cents {amount_cents}; skipped"
                        ),
                    );
                    continue;
                }

                let Some(frequency) = BillingFrequency::from_rails_enum(raw_frequency) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "unknown_frequency",
                        format!(
                            "Rails billing_plan_segment {rails_id} has unknown frequency {raw_frequency}; skipped"
                        ),
                    );
                    continue;
                };

                if let Some(end) = end_date
                    && end < start_date
                {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "invalid_dates",
                        format!(
                            "Rails billing_plan_segment {rails_id} has end_date ({end}) before start_date ({start_date}); skipped"
                        ),
                    );
                    continue;
                }

                if !(i32::from(MIN_BILLING_DAY)..=i32::from(MAX_BILLING_DAY)).contains(&raw_billing_day) {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "invalid_billing_day",
                        format!(
                            "Rails billing_plan_segment {rails_id} has invalid billing_day {raw_billing_day}; skipped"
                        ),
                    );
                    continue;
                }
                let billing_day = raw_billing_day as u8;

                let Some(status) = SegmentStatus::from_rails_enum(raw_status) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "unknown_status",
                        format!("Rails billing_plan_segment {rails_id} has unknown status {raw_status}; skipped"),
                    );
                    continue;
                };

                let Some(escalation_type) = EscalationType::from_rails_enum(raw_esc_type) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "unknown_escalation_type",
                        format!(
                            "Rails billing_plan_segment {rails_id} has unknown escalation_type {raw_esc_type}; skipped"
                        ),
                    );
                    continue;
                };

                if escalation_amount_cents < 0 {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "invalid_escalation_amount",
                        format!(
                            "Rails billing_plan_segment {rails_id} has negative escalation_amount_cents {escalation_amount_cents}; skipped"
                        ),
                    );
                    continue;
                }

                let Ok(escalation_percentage) = raw_esc_pct.trim().parse::<EscalationPercentage>() else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "invalid_escalation_percentage",
                        format!(
                            "Rails billing_plan_segment {rails_id} has invalid escalation_percentage {raw_esc_pct:?}; skipped"
                        ),
                    );
                    continue;
                };

                let escalation_interval_months = if raw_esc_interval >= 1 {
                    raw_esc_interval
                } else if escalation_type == EscalationType::None {
                    outcome.flag(
                        rails_id,
                        "invalid_escalation_interval_defaulted",
                        format!(
                            "Rails unescalated billing_plan_segment {rails_id} had escalation_interval_months {raw_esc_interval}; defaulted to {DEFAULT_ESCALATION_INTERVAL_MONTHS}"
                        ),
                    );
                    DEFAULT_ESCALATION_INTERVAL_MONTHS
                } else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "invalid_escalation_interval",
                        format!(
                            "Rails billing_plan_segment {rails_id} has invalid escalation_interval_months {raw_esc_interval}; skipped"
                        ),
                    );
                    continue;
                };

                let existing_id = existing_map.get(&rails_id).copied();
                let imp = ImportBillingPlanSegment {
                    billing_plan_id,
                    position,
                    line_description: &line_description,
                    amount_cents: Cents(amount_cents),
                    frequency,
                    start_date,
                    end_date,
                    billing_day,
                    status,
                    escalation_type,
                    escalation_amount_cents: Cents(escalation_amount_cents),
                    escalation_percentage,
                    escalation_interval_months,
                    created_at,
                    updated_at,
                };

                match store_bp::import_upsert_segment_in_savepoint(&mut cx.target_tx, cx.company_id, existing_id, &imp)
                    .await
                {
                    Ok((id, upsert)) => {
                        cx.record_id(RAILS_TABLE_BILLING_PLAN_SEGMENTS, rails_id, id).await?;
                        outcome.record_upsert(upsert);
                    }
                    Err(WriteError::Db(err)) => return Err(err),
                    Err(other) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "import_conflict",
                            format!("Rails billing_plan_segment {rails_id} failed import: {other}"),
                        );
                    }
                }
            }

            Ok(outcome)
        })
    }
}

impl TableImporter for ScheduledInvoicesImporter {
    fn table_name(&self) -> &'static str {
        RAILS_TABLE_SCHEDULED_INVOICES
    }

    fn import<'a>(&'a self, cx: &'a mut ImportContext) -> BoxFuture<'a, anyhow::Result<TableOutcome>> {
        Box::pin(async move {
            let mut outcome = TableOutcome::new(RAILS_TABLE_SCHEDULED_INVOICES);
            if !cx.rails_table_exists(RAILS_TABLE_SCHEDULED_INVOICES).await?
                || !cx.rails_table_exists(RAILS_TABLE_BILLING_PLANS).await?
            {
                return Ok(outcome);
            }

            let rows = sqlx::query(
                "SELECT si.id, si.billing_plan_id, si.billing_plan_segment_id,
                        si.invoice_id, si.status, si.scheduled_date,
                        si.amount_cents, si.line_description,
                        si.created_at::timestamptz AS created_at,
                        si.updated_at::timestamptz AS updated_at
                 FROM books_scheduled_invoices si
                 JOIN books_billing_plans p ON p.id = si.billing_plan_id
                 WHERE p.owner_type = $1 AND p.owner_id = $2
                 ORDER BY si.id",
            )
            .bind(cx.rails_owner_type)
            .bind(cx.rails_company_id)
            .fetch_all(&mut *cx.rails_tx)
            .await?;

            if rows.is_empty() {
                return Ok(outcome);
            }

            let existing_map = cx.load_id_map(RAILS_TABLE_SCHEDULED_INVOICES).await?;
            let plans_map = cx.load_id_map(RAILS_TABLE_BILLING_PLANS).await?;
            let segments_map = cx.load_id_map(RAILS_TABLE_BILLING_PLAN_SEGMENTS).await?;
            let invoices_map = cx.load_id_map(RAILS_TABLE_INVOICES).await?;

            for row in rows {
                let rails_id: i64 = row.get("id");
                let rails_plan_id: i64 = row.get("billing_plan_id");
                let rails_segment_id: i64 = row.get("billing_plan_segment_id");
                let rails_invoice_id: Option<i64> = row.get("invoice_id");
                let raw_status: i32 = row.get("status");
                let scheduled_date: NaiveDate = row.get("scheduled_date");
                let amount_cents: i64 = row.get("amount_cents");
                let raw_desc: Option<String> = row.get("line_description");
                let created_at: DateTime<Utc> = row.get("created_at");
                let updated_at: DateTime<Utc> = row.get("updated_at");

                let Some(&billing_plan_id) = plans_map.get(&rails_plan_id) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "missing_billing_plan",
                        format!(
                            "Rails scheduled_invoice {rails_id} references unmapped billing_plan {rails_plan_id}; skipped"
                        ),
                    );
                    continue;
                };

                let Some(&billing_plan_segment_id) = segments_map.get(&rails_segment_id) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "missing_billing_plan_segment",
                        format!(
                            "Rails scheduled_invoice {rails_id} references unmapped billing_plan_segment {rails_segment_id}; skipped"
                        ),
                    );
                    continue;
                };

                let invoice_id = match rails_invoice_id {
                    Some(iid) => match invoices_map.get(&iid).copied() {
                        Some(mapped) => Some(mapped),
                        None => {
                            outcome.flag(
                                rails_id,
                                "missing_invoice",
                                format!("Rails scheduled_invoice {rails_id} references unmapped invoice {iid}; cleared"),
                            );
                            None
                        }
                    },
                    None => None,
                };

                let Some(status) = ScheduledInvoiceStatus::from_rails_enum(raw_status) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "unknown_status",
                        format!("Rails scheduled_invoice {rails_id} has unknown status {raw_status}; skipped"),
                    );
                    continue;
                };

                if amount_cents <= 0 {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "invalid_amount_cents",
                        format!(
                            "Rails scheduled_invoice {rails_id} has non-positive amount_cents {amount_cents}; skipped"
                        ),
                    );
                    continue;
                }

                let Some(trimmed_desc) = raw_desc.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "empty_line_description",
                        format!("Rails scheduled_invoice {rails_id} has blank line_description; skipped"),
                    );
                    continue;
                };
                let line_description = if trimmed_desc.chars().count() > MAX_SEGMENT_DESCRIPTION_CHARS {
                    outcome.flag(
                        rails_id,
                        "field_too_long",
                        format!(
                            "Rails scheduled_invoice {rails_id} line_description exceeds {MAX_SEGMENT_DESCRIPTION_CHARS} chars; truncated"
                        ),
                    );
                    trimmed_desc
                        .chars()
                        .take(MAX_SEGMENT_DESCRIPTION_CHARS)
                        .collect::<String>()
                } else {
                    trimmed_desc.to_owned()
                };

                let existing_id = existing_map.get(&rails_id).copied();
                let imp = ImportScheduledInvoice {
                    billing_plan_id,
                    billing_plan_segment_id,
                    invoice_id,
                    status,
                    scheduled_date,
                    amount_cents: Cents(amount_cents),
                    line_description: &line_description,
                    created_at,
                    updated_at,
                };

                match store_bp::import_upsert_scheduled_invoice_in_savepoint(
                    &mut cx.target_tx,
                    cx.company_id,
                    existing_id,
                    &imp,
                )
                .await
                {
                    Ok((id, upsert)) => {
                        cx.record_id(RAILS_TABLE_SCHEDULED_INVOICES, rails_id, id).await?;
                        outcome.record_upsert(upsert);
                    }
                    Err(WriteError::DuplicateScheduledDate) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "duplicate_scheduled_date",
                            format!(
                                "Rails scheduled_invoice {rails_id} duplicates (segment {rails_segment_id}, date {scheduled_date}); skipped"
                            ),
                        );
                    }
                    Err(WriteError::Db(err)) => return Err(err),
                }
            }

            Ok(outcome)
        })
    }
}
