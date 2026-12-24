//! Billing plan and scheduled invoice commands (issue #82).
//!
//! - `billing_plan.list`, `get`, `create`, `update`, `pause`, `resume`, `delete`
//! - `billing_plan.generate_schedule` (creates missing pending rows AND updates
//!   mismatched pending rows; never touches posted/skipped/failed rows)
//! - `billing_plan.post_due`, `billing_plan.extend_schedules`
//! - `scheduled_invoice.list`, `post`, `skip`, `delete`
//!
//! Posting a scheduled invoice always goes through the single existing invoice
//! pipeline (`invoice.create` + `invoice::post_invoice_in_tx` + optional
//! `invoice::auto_send_posted_invoice_by_id`) inside a savepoint so any
//! validation or ledger failure rolls back the draft and durably marks the
//! scheduled invoice `failed` with its reason.

use std::collections::{HashMap, HashSet};

use chrono::NaiveDate;
use serde::{Deserialize, Deserializer};
use serde_json::{Map, Value, json};
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::billing_plan::{
    self as domain, BillingFrequency, BillingPlanError, BillingPlanStatus, DEFAULT_BILLING_DAY,
    DEFAULT_ESCALATION_INTERVAL_MONTHS, DEFAULT_HORIZON_MONTHS, DEFAULT_NET_TERMS_DAYS, DueMode, EscalationPercentage,
    EscalationType, ExistingScheduledInvoice, MAX_FAILURE_REASON_CHARS, SchedulePlanInput, ScheduleSegmentInput,
    ScheduledInvoiceStatus, SegmentStatus,
};
use visibooks_domain::invoice as domain_invoice;
use visibooks_store::billing_plans::{
    self as store_bp, BillingPlan, BillingPlanSegment, NewBillingPlan, NewBillingPlanSegment,
    NewPendingScheduledInvoice, ScheduledInvoice,
};
use visibooks_store::events::ActorKind;
use visibooks_store::{access, accounts, contacts};

use super::invoice as invoice_cmd;
use super::{CommandError, Cx, parse};
use crate::Actor;

pub async fn run(cx: &mut Cx<'_>, name: &str, input: Value) -> Result<Value, CommandError> {
    match name {
        "billing_plan.list" => list(cx, parse(input)?).await,
        "billing_plan.get" => get(cx, parse(input)?).await,
        "billing_plan.create" => create(cx, parse(input)?).await,
        "billing_plan.update" => update(cx, parse(input)?).await,
        "billing_plan.pause" => pause(cx, parse(input)?).await,
        "billing_plan.resume" => resume(cx, parse(input)?).await,
        "billing_plan.delete" => delete(cx, parse(input)?).await,
        "billing_plan.generate_schedule" => generate_schedule(cx, parse(input)?).await,
        "billing_plan.post_due" => post_due(cx, parse(input)?).await,
        "billing_plan.extend_schedules" => extend_schedules(cx, parse(input)?).await,
        "scheduled_invoice.list" => list_scheduled(cx, parse(input)?).await,
        "scheduled_invoice.post" => post_scheduled(cx, parse(input)?).await,
        "scheduled_invoice.skip" => skip_scheduled(cx, parse(input)?).await,
        "scheduled_invoice.delete" => delete_scheduled(cx, parse(input)?).await,
        _ => Err(CommandError::Unknown(name.to_owned())),
    }
}

fn deserialize_patch<'de, T, D>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    T: Deserialize<'de>,
    D: Deserializer<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

fn domain_err(e: BillingPlanError) -> CommandError {
    match e {
        BillingPlanError::AmountOverflow => CommandError::refused("amount_overflow", e.to_string()),
        other => CommandError::Invalid(other.to_string()),
    }
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

fn caller_identity(actor: &Actor) -> (ActorKind, Option<Uuid>) {
    match actor {
        Actor::Person { person_id } => (ActorKind::Person, Some(*person_id)),
        Actor::Agent { key_id, .. } => (ActorKind::Agent, Some(*key_id)),
        Actor::System => (ActorKind::System, None),
    }
}

fn serialize_plan_summary(plan: &BillingPlan, segments_count: i64) -> Value {
    json!({
        "id": plan.id,
        "name": plan.name,
        "description": plan.description,
        "status": plan.status,
        "contact_id": plan.contact_id,
        "contact_name": plan.contact_name,
        "effective_start": plan.effective_start,
        "effective_end": plan.effective_end,
        "currency": plan.currency,
        "schedule_horizon_months": plan.schedule_horizon_months,
        "net_terms_days": plan.net_terms_days,
        "due_mode": plan.due_mode,
        "due_day_of_month": plan.due_day_of_month,
        "auto_post_due_invoices": plan.auto_post_due_invoices,
        "auto_send_posted_invoices": plan.auto_send_posted_invoices,
        "revenue_account_id": plan.revenue_account_id,
        "revenue_account_name": plan.revenue_account_name,
        "segments_count": segments_count,
        "created_at": plan.created_at,
        "updated_at": plan.updated_at,
    })
}

fn serialize_segment(seg: &BillingPlanSegment) -> Value {
    json!({
        "id": seg.id,
        "billing_plan_id": seg.billing_plan_id,
        "position": seg.position,
        "line_description": seg.line_description,
        "status": seg.status,
        "amount_cents": seg.amount_cents,
        "frequency": seg.frequency,
        "start_date": seg.start_date,
        "end_date": seg.end_date,
        "billing_day": seg.billing_day,
        "escalation_type": seg.escalation_type,
        "escalation_amount_cents": seg.escalation_amount_cents,
        "escalation_percentage": seg.escalation_percentage,
        "escalation_interval_months": seg.escalation_interval_months,
        "created_at": seg.created_at,
        "updated_at": seg.updated_at,
    })
}

fn serialize_scheduled_invoice(si: &ScheduledInvoice) -> Value {
    json!({
        "id": si.id,
        "billing_plan_id": si.billing_plan_id,
        "billing_plan_segment_id": si.billing_plan_segment_id,
        "invoice_id": si.invoice_id,
        "status": si.status,
        "scheduled_date": si.scheduled_date,
        "amount_cents": si.amount_cents,
        "line_description": si.line_description,
        "failure_reason": si.failure_reason,
        "created_at": si.created_at,
        "updated_at": si.updated_at,
    })
}

async fn load_plan_detail(cx: &mut Cx<'_>, plan: &BillingPlan) -> Result<Value, CommandError> {
    let segments = store_bp::list_segments_for_plan(&mut cx.tx, plan.id).await?;
    let scheduled = store_bp::list_scheduled_invoices(&mut cx.tx, Some(plan.id), None).await?;
    let mut obj = serialize_plan_summary(plan, segments.len() as i64);
    if let Some(map) = obj.as_object_mut() {
        map.insert(
            "segments".into(),
            Value::Array(segments.iter().map(serialize_segment).collect()),
        );
        map.insert(
            "scheduled_invoices".into(),
            Value::Array(scheduled.iter().map(serialize_scheduled_invoice).collect()),
        );
    }
    Ok(obj)
}

async fn ensure_contact(cx: &mut Cx<'_>, contact_id: Uuid, allow_archived: bool) -> Result<(), CommandError> {
    let Some(contact) = contacts::get_by_id(&mut cx.tx, contact_id).await? else {
        return Err(CommandError::refused("contact_not_found", "contact not found"));
    };
    if !allow_archived && contact.archived_at.is_some() {
        return Err(CommandError::refused(
            "contact_archived",
            format!("contact '{}' is archived", contact.name),
        ));
    }
    Ok(())
}

async fn ensure_revenue_account(cx: &mut Cx<'_>, account_id: Uuid, allow_inactive: bool) -> Result<(), CommandError> {
    let Some(acct) = accounts::get_by_id(&mut cx.tx, account_id).await? else {
        return Err(CommandError::refused("account_not_found", "revenue account not found"));
    };
    if !allow_inactive && !acct.active {
        return Err(CommandError::refused(
            "account_inactive",
            format!("account '{}' is inactive", acct.name),
        ));
    }
    Ok(())
}

// ── billing_plan.list ─────────────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListInput {
    status: Option<BillingPlanStatus>,
    contact_id: Option<Uuid>,
}

async fn list(cx: &mut Cx<'_>, input: ListInput) -> Result<Value, CommandError> {
    let rows = store_bp::list_plans(&mut cx.tx, input.status, input.contact_id).await?;
    let items: Vec<Value> = rows
        .iter()
        .map(|row| serialize_plan_summary(&row.plan, row.segments_count))
        .collect();
    Ok(json!({ "billing_plans": items }))
}

// ── billing_plan.get ──────────────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct IdInput {
    id: Uuid,
}

async fn get(cx: &mut Cx<'_>, input: IdInput) -> Result<Value, CommandError> {
    let plan = store_bp::get_plan_by_id(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("billing_plan"))?;
    let detail = load_plan_detail(cx, &plan).await?;
    Ok(json!({ "billing_plan": detail }))
}

// ── billing_plan.create ───────────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateSegmentInput {
    position: Option<i32>,
    line_description: String,
    amount_cents: Cents,
    #[serde(default)]
    frequency: BillingFrequency,
    start_date: NaiveDate,
    end_date: Option<NaiveDate>,
    billing_day: Option<u8>,
    #[serde(default)]
    status: SegmentStatus,
    #[serde(default)]
    escalation_type: EscalationType,
    #[serde(default)]
    escalation_amount_cents: Cents,
    #[serde(default)]
    escalation_percentage: EscalationPercentage,
    escalation_interval_months: Option<i32>,
}

struct PreparedSegment {
    position: i32,
    line_description: String,
    amount_cents: Cents,
    frequency: BillingFrequency,
    start_date: NaiveDate,
    end_date: Option<NaiveDate>,
    billing_day: u8,
    status: SegmentStatus,
    escalation_type: EscalationType,
    escalation_amount_cents: Cents,
    escalation_percentage: EscalationPercentage,
    escalation_interval_months: i32,
}

fn prepare_new_segment(
    idx: usize,
    raw: CreateSegmentInput,
    default_position: i32,
) -> Result<PreparedSegment, CommandError> {
    let seg_no = idx + 1;
    let position = raw.position.unwrap_or(default_position);
    let line_description = domain::normalize_segment_description(&raw.line_description)
        .map_err(|e| CommandError::Invalid(format!("segment {seg_no}: {e}")))?;
    let billing_day = raw.billing_day.unwrap_or(DEFAULT_BILLING_DAY);
    let escalation_interval_months = raw
        .escalation_interval_months
        .unwrap_or(DEFAULT_ESCALATION_INTERVAL_MONTHS);

    domain::validate_segment_fields(
        position,
        raw.amount_cents,
        billing_day,
        raw.start_date,
        raw.end_date,
        raw.escalation_amount_cents,
        escalation_interval_months,
    )
    .map_err(|e| CommandError::Invalid(format!("segment {seg_no}: {e}")))?;

    Ok(PreparedSegment {
        position,
        line_description,
        amount_cents: raw.amount_cents,
        frequency: raw.frequency,
        start_date: raw.start_date,
        end_date: raw.end_date,
        billing_day,
        status: raw.status,
        escalation_type: raw.escalation_type,
        escalation_amount_cents: raw.escalation_amount_cents,
        escalation_percentage: raw.escalation_percentage,
        escalation_interval_months,
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateInput {
    contact_id: Uuid,
    name: String,
    description: Option<String>,
    #[serde(default)]
    status: BillingPlanStatus,
    effective_start: NaiveDate,
    effective_end: Option<NaiveDate>,
    currency: Option<String>,
    revenue_account_id: Option<Uuid>,
    #[serde(default)]
    due_mode: DueMode,
    net_terms_days: Option<i32>,
    due_day_of_month: Option<u8>,
    schedule_horizon_months: Option<u8>,
    #[serde(default)]
    auto_post_due_invoices: bool,
    #[serde(default)]
    auto_send_posted_invoices: bool,
    #[serde(default)]
    segments: Vec<CreateSegmentInput>,
}

async fn create(cx: &mut Cx<'_>, input: CreateInput) -> Result<Value, CommandError> {
    let company = access::get_company(&mut cx.tx, cx.company_id)
        .await?
        .ok_or(CommandError::NotFound("company"))?;

    let name = domain::normalize_plan_name(&input.name).map_err(domain_err)?;
    let description = domain::normalize_plan_description(input.description.as_deref()).map_err(domain_err)?;
    domain::validate_effective_dates(input.effective_start, input.effective_end).map_err(domain_err)?;

    let currency = match input.currency.as_deref() {
        Some(raw) => domain_invoice::normalize_currency(Some(raw)).map_err(|e| CommandError::Invalid(e.to_string()))?,
        None => company.base_currency,
    };

    let net_terms_days = input.net_terms_days.unwrap_or(DEFAULT_NET_TERMS_DAYS);
    domain::validate_due_terms(input.due_mode, net_terms_days, input.due_day_of_month).map_err(domain_err)?;
    let schedule_horizon_months =
        domain::validate_horizon_months(input.schedule_horizon_months.unwrap_or(DEFAULT_HORIZON_MONTHS))
            .map_err(domain_err)?;

    ensure_contact(cx, input.contact_id, false).await?;
    if let Some(acct_id) = input.revenue_account_id {
        ensure_revenue_account(cx, acct_id, false).await?;
    }

    let mut prepared_segments = Vec::with_capacity(input.segments.len());
    for (idx, seg) in input.segments.into_iter().enumerate() {
        let default_pos = i32::try_from(idx + 1).map_err(|_| CommandError::Invalid("too many segments".into()))?;
        prepared_segments.push(prepare_new_segment(idx, seg, default_pos)?);
    }

    let new_segments: Vec<NewBillingPlanSegment<'_>> = prepared_segments
        .iter()
        .map(|s| NewBillingPlanSegment {
            position: s.position,
            line_description: &s.line_description,
            amount_cents: s.amount_cents,
            frequency: s.frequency,
            start_date: s.start_date,
            end_date: s.end_date,
            billing_day: s.billing_day,
            status: s.status,
            escalation_type: s.escalation_type,
            escalation_amount_cents: s.escalation_amount_cents,
            escalation_percentage: s.escalation_percentage,
            escalation_interval_months: s.escalation_interval_months,
        })
        .collect();

    let (created, stored_segments) = store_bp::create_plan(
        &mut cx.tx,
        cx.company_id,
        &NewBillingPlan {
            contact_id: input.contact_id,
            name: &name,
            description: description.as_deref(),
            status: input.status,
            effective_start: input.effective_start,
            effective_end: input.effective_end,
            currency: &currency,
            revenue_account_id: input.revenue_account_id,
            due_mode: input.due_mode,
            net_terms_days,
            due_day_of_month: input.due_day_of_month,
            schedule_horizon_months,
            auto_post_due_invoices: input.auto_post_due_invoices,
            auto_send_posted_invoices: input.auto_send_posted_invoices,
        },
        &new_segments,
        cx.now,
    )
    .await?;

    cx.emit(
        "billing_plan.created",
        Some(created.id),
        json!({
            "billing_plan_id": created.id,
            "contact_id": created.contact_id,
            "name": created.name,
            "status": created.status,
            "currency": created.currency,
            "segments_count": stored_segments.len(),
        }),
    )
    .await?;

    let detail = load_plan_detail(cx, &created).await?;
    Ok(json!({ "billing_plan": detail }))
}

// ── billing_plan.update ───────────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateSegmentInput {
    id: Option<Uuid>,
    #[serde(default)]
    destroy: bool,
    position: Option<i32>,
    line_description: Option<String>,
    amount_cents: Option<Cents>,
    frequency: Option<BillingFrequency>,
    start_date: Option<NaiveDate>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    end_date: Option<Option<NaiveDate>>,
    billing_day: Option<u8>,
    status: Option<SegmentStatus>,
    escalation_type: Option<EscalationType>,
    escalation_amount_cents: Option<Cents>,
    escalation_percentage: Option<EscalationPercentage>,
    escalation_interval_months: Option<i32>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateInput {
    id: Uuid,
    contact_id: Option<Uuid>,
    name: Option<String>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    description: Option<Option<String>>,
    status: Option<BillingPlanStatus>,
    effective_start: Option<NaiveDate>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    effective_end: Option<Option<NaiveDate>>,
    currency: Option<String>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    revenue_account_id: Option<Option<Uuid>>,
    due_mode: Option<DueMode>,
    net_terms_days: Option<i32>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    due_day_of_month: Option<Option<u8>>,
    schedule_horizon_months: Option<u8>,
    auto_post_due_invoices: Option<bool>,
    auto_send_posted_invoices: Option<bool>,
    segments: Option<Vec<UpdateSegmentInput>>,
}

async fn update(cx: &mut Cx<'_>, input: UpdateInput) -> Result<Value, CommandError> {
    let before = store_bp::get_plan_for_update(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("billing_plan"))?;

    if before.status.is_terminated() {
        return Err(CommandError::conflict_with(
            "billing_plan_terminated",
            "terminated billing plans cannot be modified",
            Map::new(),
        ));
    }

    let contact_id = input.contact_id.unwrap_or(before.contact_id);
    ensure_contact(cx, contact_id, contact_id == before.contact_id).await?;

    let name = match input.name {
        Some(ref raw) => domain::normalize_plan_name(raw).map_err(domain_err)?,
        None => before.name.clone(),
    };
    let description = match input.description {
        Some(raw) => domain::normalize_plan_description(raw.as_deref()).map_err(domain_err)?,
        None => before.description.clone(),
    };
    let status = input.status.unwrap_or(before.status);
    let effective_start = input.effective_start.unwrap_or(before.effective_start);
    let effective_end = input.effective_end.unwrap_or(before.effective_end);
    domain::validate_effective_dates(effective_start, effective_end).map_err(domain_err)?;

    let currency = match input.currency {
        Some(ref raw) => {
            domain_invoice::normalize_currency(Some(raw)).map_err(|e| CommandError::Invalid(e.to_string()))?
        }
        None => before.currency.clone(),
    };

    let revenue_account_id = input.revenue_account_id.unwrap_or(before.revenue_account_id);
    if let Some(acct_id) = revenue_account_id {
        ensure_revenue_account(cx, acct_id, before.revenue_account_id == Some(acct_id)).await?;
    }

    let due_mode = input.due_mode.unwrap_or(before.due_mode);
    let net_terms_days = input.net_terms_days.unwrap_or(before.net_terms_days);
    let due_day_of_month = input.due_day_of_month.unwrap_or(before.due_day_of_month);
    domain::validate_due_terms(due_mode, net_terms_days, due_day_of_month).map_err(domain_err)?;

    let schedule_horizon_months = match input.schedule_horizon_months {
        Some(h) => domain::validate_horizon_months(h).map_err(domain_err)?,
        None => before.schedule_horizon_months,
    };

    let auto_post_due_invoices = input.auto_post_due_invoices.unwrap_or(before.auto_post_due_invoices);
    let auto_send_posted_invoices = input
        .auto_send_posted_invoices
        .unwrap_or(before.auto_send_posted_invoices);

    let plan_changed = contact_id != before.contact_id
        || name != before.name
        || description != before.description
        || status != before.status
        || effective_start != before.effective_start
        || effective_end != before.effective_end
        || currency != before.currency
        || revenue_account_id != before.revenue_account_id
        || due_mode != before.due_mode
        || net_terms_days != before.net_terms_days
        || due_day_of_month != before.due_day_of_month
        || schedule_horizon_months != before.schedule_horizon_months
        || auto_post_due_invoices != before.auto_post_due_invoices
        || auto_send_posted_invoices != before.auto_send_posted_invoices;

    let mut segments_changed = false;
    if let Some(seg_updates) = input.segments {
        let existing_list = store_bp::list_segments_for_plan(&mut cx.tx, before.id).await?;
        let mut max_pos = existing_list.iter().map(|s| s.position).max().unwrap_or(0);
        let existing_by_id: HashMap<Uuid, BillingPlanSegment> = existing_list.into_iter().map(|s| (s.id, s)).collect();

        for (idx, seg_in) in seg_updates.into_iter().enumerate() {
            match seg_in.id {
                None => {
                    if seg_in.destroy {
                        return Err(CommandError::Invalid(format!(
                            "segment {}: destroy requires an existing segment id",
                            idx + 1
                        )));
                    }
                    let line_description = seg_in.line_description.ok_or_else(|| {
                        CommandError::Invalid(format!(
                            "segment {}: line_description is required for new segments",
                            idx + 1
                        ))
                    })?;
                    let amount_cents = seg_in.amount_cents.ok_or_else(|| {
                        CommandError::Invalid(format!(
                            "segment {}: amount_cents is required for new segments",
                            idx + 1
                        ))
                    })?;
                    let start_date = seg_in.start_date.ok_or_else(|| {
                        CommandError::Invalid(format!("segment {}: start_date is required for new segments", idx + 1))
                    })?;
                    max_pos += 1;
                    let prepared = prepare_new_segment(
                        idx,
                        CreateSegmentInput {
                            position: seg_in.position,
                            line_description,
                            amount_cents,
                            frequency: seg_in.frequency.unwrap_or_default(),
                            start_date,
                            end_date: seg_in.end_date.flatten(),
                            billing_day: seg_in.billing_day,
                            status: seg_in.status.unwrap_or_default(),
                            escalation_type: seg_in.escalation_type.unwrap_or_default(),
                            escalation_amount_cents: seg_in.escalation_amount_cents.unwrap_or(Cents::ZERO),
                            escalation_percentage: seg_in.escalation_percentage.unwrap_or(EscalationPercentage::ZERO),
                            escalation_interval_months: seg_in.escalation_interval_months,
                        },
                        max_pos,
                    )?;
                    store_bp::create_segment(
                        &mut cx.tx,
                        cx.company_id,
                        before.id,
                        &NewBillingPlanSegment {
                            position: prepared.position,
                            line_description: &prepared.line_description,
                            amount_cents: prepared.amount_cents,
                            frequency: prepared.frequency,
                            start_date: prepared.start_date,
                            end_date: prepared.end_date,
                            billing_day: prepared.billing_day,
                            status: prepared.status,
                            escalation_type: prepared.escalation_type,
                            escalation_amount_cents: prepared.escalation_amount_cents,
                            escalation_percentage: prepared.escalation_percentage,
                            escalation_interval_months: prepared.escalation_interval_months,
                        },
                        cx.now,
                    )
                    .await?;
                    segments_changed = true;
                }
                Some(seg_id) => {
                    let Some(existing) = existing_by_id.get(&seg_id) else {
                        return Err(CommandError::NotFound("billing_plan_segment"));
                    };
                    if seg_in.destroy {
                        if store_bp::segment_has_posted_scheduled_invoices(&mut cx.tx, seg_id).await? {
                            return Err(CommandError::conflict_with(
                                "segment_has_posted_invoices",
                                "cannot delete a segment with posted scheduled invoices",
                                Map::new(),
                            ));
                        }
                        store_bp::delete_segment(&mut cx.tx, seg_id).await?;
                        segments_changed = true;
                        continue;
                    }
                    let position = seg_in.position.unwrap_or(existing.position);
                    let line_description = match seg_in.line_description {
                        Some(ref raw) => domain::normalize_segment_description(raw)
                            .map_err(|e| CommandError::Invalid(format!("segment {}: {e}", idx + 1)))?,
                        None => existing.line_description.clone(),
                    };
                    let amount_cents = seg_in.amount_cents.unwrap_or(existing.amount_cents);
                    let frequency = seg_in.frequency.unwrap_or(existing.frequency);
                    let start_date = seg_in.start_date.unwrap_or(existing.start_date);
                    let end_date = seg_in.end_date.unwrap_or(existing.end_date);
                    let billing_day = seg_in.billing_day.unwrap_or(existing.billing_day);
                    let seg_status = seg_in.status.unwrap_or(existing.status);
                    let escalation_type = seg_in.escalation_type.unwrap_or(existing.escalation_type);
                    let escalation_amount_cents = seg_in
                        .escalation_amount_cents
                        .unwrap_or(existing.escalation_amount_cents);
                    let escalation_percentage = seg_in.escalation_percentage.unwrap_or(existing.escalation_percentage);
                    let escalation_interval_months = seg_in
                        .escalation_interval_months
                        .unwrap_or(existing.escalation_interval_months);

                    domain::validate_segment_fields(
                        position,
                        amount_cents,
                        billing_day,
                        start_date,
                        end_date,
                        escalation_amount_cents,
                        escalation_interval_months,
                    )
                    .map_err(|e| CommandError::Invalid(format!("segment {}: {e}", idx + 1)))?;

                    let changed = position != existing.position
                        || line_description != existing.line_description
                        || amount_cents != existing.amount_cents
                        || frequency != existing.frequency
                        || start_date != existing.start_date
                        || end_date != existing.end_date
                        || billing_day != existing.billing_day
                        || seg_status != existing.status
                        || escalation_type != existing.escalation_type
                        || escalation_amount_cents != existing.escalation_amount_cents
                        || escalation_percentage != existing.escalation_percentage
                        || escalation_interval_months != existing.escalation_interval_months;

                    if changed {
                        store_bp::update_segment(
                            &mut cx.tx,
                            seg_id,
                            &NewBillingPlanSegment {
                                position,
                                line_description: &line_description,
                                amount_cents,
                                frequency,
                                start_date,
                                end_date,
                                billing_day,
                                status: seg_status,
                                escalation_type,
                                escalation_amount_cents,
                                escalation_percentage,
                                escalation_interval_months,
                            },
                            cx.now,
                        )
                        .await?;
                        segments_changed = true;
                    }
                }
            }
        }
    }

    if !plan_changed && !segments_changed {
        let detail = load_plan_detail(cx, &before).await?;
        return Ok(json!({ "billing_plan": detail }));
    }

    let updated = if plan_changed {
        store_bp::update_plan(
            &mut cx.tx,
            before.id,
            &NewBillingPlan {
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
            },
            cx.now,
        )
        .await?
        .ok_or(CommandError::NotFound("billing_plan"))?
    } else {
        before.clone()
    };

    // Resuming from paused -> active: mark past-due pending rows
    // `skipped_while_paused` so they do not burst on resume.
    let mut skipped_while_paused_ids: Vec<Uuid> = Vec::new();
    let resumed = before.status.is_paused() && status.is_active();
    if resumed {
        let today = domain::company_today(cx.now, None);
        skipped_while_paused_ids = store_bp::skip_past_due_while_paused(&mut cx.tx, before.id, today, cx.now).await?;
    }

    cx.emit(
        "billing_plan.updated",
        Some(updated.id),
        json!({
            "billing_plan_id": updated.id,
            "status_from": before.status,
            "status_to": updated.status,
            "segments_changed": segments_changed,
            "skipped_while_paused_count": skipped_while_paused_ids.len(),
            "skipped_while_paused_ids": skipped_while_paused_ids,
        }),
    )
    .await?;

    let detail = load_plan_detail(cx, &updated).await?;
    let mut body = json!({ "billing_plan": detail });
    if resumed && let Some(map) = body.as_object_mut() {
        map.insert(
            "skipped_while_paused_count".into(),
            json!(skipped_while_paused_ids.len()),
        );
    }
    Ok(body)
}

// ── billing_plan.pause ────────────────────────────────────────────────────────

async fn pause(cx: &mut Cx<'_>, input: IdInput) -> Result<Value, CommandError> {
    let before = store_bp::get_plan_for_update(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("billing_plan"))?;

    if before.status.is_terminated() {
        return Err(CommandError::conflict_with(
            "billing_plan_terminated",
            "terminated billing plans cannot be paused",
            Map::new(),
        ));
    }
    if !before.status.is_active() {
        return Err(CommandError::conflict_with(
            "billing_plan_not_active",
            format!("billing plan is not active (current status: {})", before.status),
            Map::new(),
        ));
    }

    let updated = store_bp::set_plan_status(&mut cx.tx, before.id, BillingPlanStatus::Paused, cx.now)
        .await?
        .ok_or(CommandError::NotFound("billing_plan"))?;

    cx.emit(
        "billing_plan.paused",
        Some(updated.id),
        json!({ "billing_plan_id": updated.id }),
    )
    .await?;

    let detail = load_plan_detail(cx, &updated).await?;
    Ok(json!({ "billing_plan": detail }))
}

// ── billing_plan.resume ───────────────────────────────────────────────────────

async fn resume(cx: &mut Cx<'_>, input: IdInput) -> Result<Value, CommandError> {
    let before = store_bp::get_plan_for_update(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("billing_plan"))?;

    if before.status.is_terminated() {
        return Err(CommandError::conflict_with(
            "billing_plan_terminated",
            "terminated billing plans cannot be resumed",
            Map::new(),
        ));
    }
    if !before.status.is_paused() {
        return Err(CommandError::conflict_with(
            "billing_plan_not_paused",
            format!("billing plan is not paused (current status: {})", before.status),
            Map::new(),
        ));
    }

    let today = domain::company_today(cx.now, None);
    let updated = store_bp::set_plan_status(&mut cx.tx, before.id, BillingPlanStatus::Active, cx.now)
        .await?
        .ok_or(CommandError::NotFound("billing_plan"))?;

    let skipped_ids = store_bp::skip_past_due_while_paused(&mut cx.tx, updated.id, today, cx.now).await?;

    cx.emit(
        "billing_plan.resumed",
        Some(updated.id),
        json!({
            "billing_plan_id": updated.id,
            "resumed_on": today,
            "skipped_while_paused_count": skipped_ids.len(),
            "skipped_while_paused_ids": skipped_ids,
        }),
    )
    .await?;

    let detail = load_plan_detail(cx, &updated).await?;
    Ok(json!({
        "billing_plan": detail,
        "skipped_while_paused_count": skipped_ids.len(),
    }))
}

// ── billing_plan.delete ───────────────────────────────────────────────────────

async fn delete(cx: &mut Cx<'_>, input: IdInput) -> Result<Value, CommandError> {
    let before = store_bp::get_plan_for_update(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("billing_plan"))?;

    if store_bp::plan_has_posted_scheduled_invoices(&mut cx.tx, before.id).await? {
        return Err(CommandError::conflict_with(
            "billing_plan_has_posted_invoices",
            "cannot delete a billing plan with posted invoices",
            Map::new(),
        ));
    }

    store_bp::delete_plan(&mut cx.tx, before.id).await?;

    cx.emit(
        "billing_plan.deleted",
        Some(before.id),
        json!({
            "billing_plan_id": before.id,
            "name": before.name,
            "contact_id": before.contact_id,
        }),
    )
    .await?;

    Ok(json!({
        "deleted": true,
        "billing_plan_id": before.id,
    }))
}

// ── billing_plan.generate_schedule ────────────────────────────────────────────

struct ScheduleGenerationOutcome {
    horizon_end: NaiveDate,
    generated_count: usize,
    updated_count: usize,
    removed_count: usize,
}

async fn generate_schedule_for_plan_in_tx(
    cx: &mut Cx<'_>,
    plan: &BillingPlan,
    as_of: NaiveDate,
) -> Result<ScheduleGenerationOutcome, CommandError> {
    let segments = store_bp::list_segments_for_plan(&mut cx.tx, plan.id).await?;
    let existing = store_bp::list_scheduled_invoices(&mut cx.tx, Some(plan.id), None).await?;

    let plan_input = SchedulePlanInput {
        effective_start: plan.effective_start,
        effective_end: plan.effective_end,
        schedule_horizon_months: plan.schedule_horizon_months,
    };
    let seg_inputs: Vec<ScheduleSegmentInput> = segments
        .iter()
        .map(|s| ScheduleSegmentInput {
            id: s.id,
            line_description: s.line_description.clone(),
            amount_cents: s.amount_cents,
            frequency: s.frequency,
            start_date: s.start_date,
            end_date: s.end_date,
            billing_day: s.billing_day,
            status: s.status,
            escalation_type: s.escalation_type,
            escalation_amount_cents: s.escalation_amount_cents,
            escalation_percentage: s.escalation_percentage,
            escalation_interval_months: s.escalation_interval_months,
        })
        .collect();

    let generated = domain::generate_schedule(&plan_input, &seg_inputs, as_of).map_err(domain_err)?;

    let existing_snapshots: Vec<ExistingScheduledInvoice> = existing
        .iter()
        .map(|row| ExistingScheduledInvoice {
            id: row.id,
            segment_id: row.billing_plan_segment_id,
            scheduled_date: row.scheduled_date,
            status: row.status,
            amount_cents: row.amount_cents,
            line_description: row.line_description.clone(),
        })
        .collect();

    let diff = domain::reconcile_schedule(&generated.items, &existing_snapshots);
    let stale_ids = domain::stale_pending_ids(&plan_input, &seg_inputs, &existing_snapshots);

    let mut generated_count = 0usize;
    for item in diff.to_create {
        store_bp::create_pending_scheduled_invoice(
            &mut cx.tx,
            cx.company_id,
            &NewPendingScheduledInvoice {
                billing_plan_id: plan.id,
                billing_plan_segment_id: item.segment_id,
                scheduled_date: item.scheduled_date,
                amount_cents: item.amount_cents,
                line_description: &item.line_description,
            },
            cx.now,
        )
        .await
        .map_err(|e| CommandError::Internal(e.into()))?;
        generated_count += 1;
    }

    let mut updated_count = 0usize;
    for upd in diff.to_update {
        if store_bp::update_pending_scheduled_invoice(
            &mut cx.tx,
            upd.id,
            upd.amount_cents,
            &upd.line_description,
            cx.now,
        )
        .await?
        .is_some()
        {
            updated_count += 1;
        }
    }

    // Pending rows the plan no longer generates (segment deactivated or
    // deleted, dates or end changed) have no invoice yet: remove them so they
    // never post.
    let mut removed_count = 0usize;
    for id in stale_ids {
        if store_bp::delete_pending_scheduled_invoice(&mut cx.tx, id).await? {
            removed_count += 1;
        }
    }

    Ok(ScheduleGenerationOutcome {
        horizon_end: generated.horizon_end,
        generated_count,
        updated_count,
        removed_count,
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GenerateScheduleInput {
    id: Uuid,
    as_of: Option<NaiveDate>,
}

async fn generate_schedule(cx: &mut Cx<'_>, input: GenerateScheduleInput) -> Result<Value, CommandError> {
    let plan = store_bp::get_plan_for_update(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("billing_plan"))?;

    let as_of = input.as_of.unwrap_or_else(|| domain::company_today(cx.now, None));
    let outcome = generate_schedule_for_plan_in_tx(cx, &plan, as_of).await?;

    cx.emit(
        "billing_plan.schedule_generated",
        Some(plan.id),
        json!({
            "billing_plan_id": plan.id,
            "as_of": as_of,
            "horizon_end": outcome.horizon_end,
            "generated_count": outcome.generated_count,
            "updated_count": outcome.updated_count,
            "removed_count": outcome.removed_count,
        }),
    )
    .await?;

    let detail = load_plan_detail(cx, &plan).await?;
    Ok(json!({
        "billing_plan": detail,
        "generated_count": outcome.generated_count,
        "updated_count": outcome.updated_count,
        "removed_count": outcome.removed_count,
        "horizon_end": outcome.horizon_end,
    }))
}

// ── billing_plan.extend_schedules ─────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ExtendSchedulesInput {
    as_of: Option<NaiveDate>,
}

async fn extend_schedules(cx: &mut Cx<'_>, input: ExtendSchedulesInput) -> Result<Value, CommandError> {
    let as_of = input.as_of.unwrap_or_else(|| domain::company_today(cx.now, None));
    let (triggered_by_kind, triggered_by_id) = caller_identity(cx.actor);
    let plan_ids = store_bp::list_open_ended_active_plan_ids(&mut cx.tx).await?;

    let mut plans_extended = 0usize;
    let mut generated_count = 0usize;
    let mut updated_count = 0usize;
    let mut removed_count = 0usize;
    let mut errors: Vec<Value> = Vec::new();

    for plan_id in &plan_ids {
        let pid = *plan_id;
        let sp = cx
            .in_savepoint("extend_billing_plan_schedule", move |cx| {
                Box::pin(async move {
                    let Some(plan) = store_bp::get_plan_for_update(&mut cx.tx, pid).await? else {
                        return Ok(None);
                    };
                    if !plan.status.is_active() || plan.effective_end.is_some() {
                        return Ok(None);
                    }
                    let outcome = generate_schedule_for_plan_in_tx(cx, &plan, as_of).await?;
                    Ok(Some(outcome))
                })
            })
            .await;

        match sp {
            Ok(Some(outcome)) => {
                if outcome.generated_count > 0 || outcome.updated_count > 0 || outcome.removed_count > 0 {
                    plans_extended += 1;
                }
                generated_count += outcome.generated_count;
                updated_count += outcome.updated_count;
                removed_count += outcome.removed_count;
            }
            Ok(None) => {}
            Err(err) => {
                errors.push(json!({
                    "billing_plan_id": pid,
                    "code": err.code(),
                    "message": truncate_chars(&err.to_string(), MAX_FAILURE_REASON_CHARS),
                }));
            }
        }
    }

    cx.emit(
        "billing_plan.schedules_extended",
        None,
        json!({
            "as_of": as_of,
            "plans_checked": plan_ids.len(),
            "plans_extended": plans_extended,
            "generated_count": generated_count,
            "updated_count": updated_count,
            "removed_count": removed_count,
            "error_count": errors.len(),
            "triggered_by_kind": triggered_by_kind,
            "triggered_by_id": triggered_by_id,
        }),
    )
    .await?;

    Ok(json!({
        "as_of": as_of,
        "plans_checked": plan_ids.len(),
        "plans_extended": plans_extended,
        "generated_count": generated_count,
        "updated_count": updated_count,
        "removed_count": removed_count,
        "errors": errors,
        "error_count": errors.len(),
    }))
}

// ── Shared scheduled invoice posting pipeline ─────────────────────────────────

enum PostAttemptOutcome {
    Posted {
        scheduled_invoice: ScheduledInvoice,
        invoice_id: Uuid,
        auto_send: Option<Value>,
    },
    Failed {
        scheduled_invoice: ScheduledInvoice,
        code: &'static str,
        message: String,
    },
}

/// Posts a locked `pending` scheduled invoice for an `active` billing plan
/// through the single existing invoice pipeline (`invoice.create` +
/// `invoice::post_invoice_in_tx` + optional auto-send).
///
/// Runs creation and posting inside a savepoint so any failure leaves zero
/// dangling draft invoices and durably marks the scheduled invoice `failed`
/// with its reason.
async fn post_locked_scheduled_invoice_in_tx(
    cx: &mut Cx<'_>,
    plan: &BillingPlan,
    si: &ScheduledInvoice,
) -> Result<PostAttemptOutcome, CommandError> {
    let due_date = domain::compute_due_date(
        si.scheduled_date,
        plan.due_mode,
        plan.net_terms_days,
        plan.due_day_of_month,
    )
    .map_err(domain_err)?;

    let create_payload = json!({
        "contact_id": plan.contact_id,
        "issue_date": si.scheduled_date,
        "due_date": due_date,
        "currency": plan.currency,
        "lines": [
            {
                "position": 1,
                "description": si.line_description,
                "quantity": "1",
                "unit_price_cents": si.amount_cents,
                "revenue_account_id": plan.revenue_account_id,
            }
        ]
    });

    let post_res = cx
        .in_savepoint("post_scheduled_invoice", move |cx| {
            Box::pin(async move {
                let created = cx.run_subcommand("invoice.create", create_payload).await?;
                let inv_id_str = created["invoice"]["id"]
                    .as_str()
                    .ok_or_else(|| CommandError::Internal(anyhow::anyhow!("invoice.create missing invoice.id")))?;
                let invoice_id: Uuid = inv_id_str
                    .parse()
                    .map_err(|e| CommandError::Internal(anyhow::anyhow!("invalid invoice.id: {e}")))?;
                let outcome = invoice_cmd::post_invoice_in_tx(cx, invoice_id).await?;
                Ok(outcome)
            })
        })
        .await;

    match post_res {
        Ok(outcome) => {
            let invoice_id = outcome.invoice.id;
            let invoice_number = outcome.invoice.invoice_number.clone();
            let auto_send = if plan.auto_send_posted_invoices && outcome.auto_send.is_none() {
                Some(invoice_cmd::auto_send_posted_invoice_by_id(cx, invoice_id).await?)
            } else {
                outcome.auto_send
            };

            let updated = store_bp::mark_scheduled_invoice_posted(&mut cx.tx, si.id, invoice_id, cx.now)
                .await?
                .ok_or_else(|| {
                    CommandError::conflict_with(
                        "scheduled_invoice_not_pending",
                        "scheduled invoice is no longer pending",
                        Map::new(),
                    )
                })?;

            cx.emit(
                "scheduled_invoice_posted",
                Some(updated.id),
                json!({
                    "scheduled_invoice_id": updated.id,
                    "invoice_id": invoice_id,
                    "invoice_number": invoice_number,
                    "billing_plan_id": plan.id,
                    "billing_plan_segment_id": updated.billing_plan_segment_id,
                    "scheduled_date": updated.scheduled_date,
                    "amount_cents": updated.amount_cents,
                }),
            )
            .await?;

            Ok(PostAttemptOutcome::Posted {
                scheduled_invoice: updated,
                invoice_id,
                auto_send,
            })
        }
        Err(err) => {
            let err_code = err.code();
            let reason = truncate_chars(&err.to_string(), MAX_FAILURE_REASON_CHARS);

            let updated = store_bp::mark_scheduled_invoice_failed(&mut cx.tx, si.id, &reason, cx.now)
                .await?
                .ok_or_else(|| {
                    CommandError::conflict_with(
                        "scheduled_invoice_not_pending",
                        "scheduled invoice is no longer pending",
                        Map::new(),
                    )
                })?;

            cx.emit(
                "scheduled_invoice_failed",
                Some(updated.id),
                json!({
                    "scheduled_invoice_id": updated.id,
                    "billing_plan_id": plan.id,
                    "billing_plan_segment_id": updated.billing_plan_segment_id,
                    "scheduled_date": updated.scheduled_date,
                    "error_code": err_code,
                    "reason": reason,
                }),
            )
            .await?;

            Ok(PostAttemptOutcome::Failed {
                scheduled_invoice: updated,
                code: err_code,
                message: reason,
            })
        }
    }
}

// ── billing_plan.post_due ─────────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PostDueInput {
    billing_plan_id: Option<Uuid>,
    as_of: Option<NaiveDate>,
    #[serde(default)]
    auto_post_only: bool,
}

async fn post_due(cx: &mut Cx<'_>, input: PostDueInput) -> Result<Value, CommandError> {
    let today = domain::company_today(cx.now, None);
    let as_of = input.as_of.unwrap_or(today);
    // Agents can call this command: a future `as_of` would post (and maybe
    // email) invoices before their scheduled date.
    if as_of > today {
        return Err(CommandError::refused(
            "as_of_in_future",
            "as_of may not be later than today",
        ));
    }
    let (triggered_by_kind, triggered_by_id) = caller_identity(cx.actor);

    if let Some(pid) = input.billing_plan_id
        && store_bp::get_plan_by_id(&mut cx.tx, pid).await?.is_none()
    {
        return Err(CommandError::NotFound("billing_plan"));
    }

    let due_rows =
        store_bp::list_due_pending_for_active_plans(&mut cx.tx, as_of, input.billing_plan_id, input.auto_post_only)
            .await?;

    let mut plan_cache: HashMap<Uuid, BillingPlan> = HashMap::new();
    let mut plans_seen: HashSet<Uuid> = HashSet::new();
    let mut posted_ids: Vec<Uuid> = Vec::new();
    let mut errors: Vec<Value> = Vec::new();

    for row in due_rows {
        let Some(locked_si) = store_bp::get_scheduled_invoice_for_update(&mut cx.tx, row.id).await? else {
            continue;
        };
        if !locked_si.status.is_pending() {
            continue;
        }
        let plan = if let Some(p) = plan_cache.get(&locked_si.billing_plan_id) {
            p.clone()
        } else {
            let Some(p) = store_bp::get_plan_by_id(&mut cx.tx, locked_si.billing_plan_id).await? else {
                continue;
            };
            plan_cache.insert(p.id, p.clone());
            p
        };
        if !plan.status.is_active() || (input.auto_post_only && !plan.auto_post_due_invoices) {
            continue;
        }

        plans_seen.insert(plan.id);
        match post_locked_scheduled_invoice_in_tx(cx, &plan, &locked_si).await? {
            PostAttemptOutcome::Posted { scheduled_invoice, .. } => {
                posted_ids.push(scheduled_invoice.id);
            }
            PostAttemptOutcome::Failed {
                scheduled_invoice,
                code,
                message,
            } => {
                errors.push(json!({
                    "scheduled_invoice_id": scheduled_invoice.id,
                    "billing_plan_id": plan.id,
                    "code": code,
                    "message": message,
                }));
            }
        }
    }

    cx.emit(
        "billing_plan.post_due_completed",
        input.billing_plan_id,
        json!({
            "as_of": as_of,
            "billing_plan_id": input.billing_plan_id,
            "auto_post_only": input.auto_post_only,
            "plans_processed": plans_seen.len(),
            "posted_count": posted_ids.len(),
            "error_count": errors.len(),
            "triggered_by_kind": triggered_by_kind,
            "triggered_by_id": triggered_by_id,
        }),
    )
    .await?;

    Ok(json!({
        "as_of": as_of,
        "plans_processed": plans_seen.len(),
        "posted": posted_ids,
        "posted_count": posted_ids.len(),
        "errors": errors,
        "error_count": errors.len(),
    }))
}

// ── scheduled_invoice.list ────────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListScheduledInput {
    billing_plan_id: Option<Uuid>,
    status: Option<ScheduledInvoiceStatus>,
}

async fn list_scheduled(cx: &mut Cx<'_>, input: ListScheduledInput) -> Result<Value, CommandError> {
    if let Some(pid) = input.billing_plan_id
        && store_bp::get_plan_by_id(&mut cx.tx, pid).await?.is_none()
    {
        return Err(CommandError::NotFound("billing_plan"));
    }
    let rows = store_bp::list_scheduled_invoices(&mut cx.tx, input.billing_plan_id, input.status).await?;
    let items: Vec<Value> = rows.iter().map(serialize_scheduled_invoice).collect();
    Ok(json!({ "scheduled_invoices": items }))
}

// ── scheduled_invoice.post ────────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ScheduledInvoiceIdInput {
    id: Uuid,
    billing_plan_id: Option<Uuid>,
}

async fn load_locked_scheduled_with_guard(
    cx: &mut Cx<'_>,
    input: &ScheduledInvoiceIdInput,
) -> Result<ScheduledInvoice, CommandError> {
    let si = store_bp::get_scheduled_invoice_for_update(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("scheduled_invoice"))?;
    if let Some(expected_plan_id) = input.billing_plan_id
        && si.billing_plan_id != expected_plan_id
    {
        return Err(CommandError::NotFound("scheduled_invoice"));
    }
    Ok(si)
}

async fn post_scheduled(cx: &mut Cx<'_>, input: ScheduledInvoiceIdInput) -> Result<Value, CommandError> {
    let si = load_locked_scheduled_with_guard(cx, &input).await?;

    if !si.status.is_pending() {
        return Err(CommandError::conflict_with(
            "scheduled_invoice_not_pending",
            format!("scheduled invoice is not pending (current status: {})", si.status),
            Map::new(),
        ));
    }

    let plan = store_bp::get_plan_by_id(&mut cx.tx, si.billing_plan_id)
        .await?
        .ok_or(CommandError::NotFound("billing_plan"))?;

    if !plan.status.is_active() {
        return Err(CommandError::conflict_with(
            "billing_plan_not_active",
            format!("billing plan is not active (current status: {})", plan.status),
            Map::new(),
        ));
    }

    match post_locked_scheduled_invoice_in_tx(cx, &plan, &si).await? {
        PostAttemptOutcome::Posted {
            scheduled_invoice,
            invoice_id,
            auto_send,
        } => {
            let mut body = json!({
                "posted": true,
                "invoice_id": invoice_id,
                "scheduled_invoice": serialize_scheduled_invoice(&scheduled_invoice),
            });
            if let Some(auto_send) = auto_send
                && let Some(map) = body.as_object_mut()
            {
                map.insert("auto_send".into(), auto_send);
            }
            Ok(body)
        }
        PostAttemptOutcome::Failed {
            scheduled_invoice,
            code,
            message,
        } => Ok(json!({
            "posted": false,
            "scheduled_invoice": serialize_scheduled_invoice(&scheduled_invoice),
            "error": {
                "code": code,
                "message": message,
            },
        })),
    }
}

// ── scheduled_invoice.skip ────────────────────────────────────────────────────

async fn skip_scheduled(cx: &mut Cx<'_>, input: ScheduledInvoiceIdInput) -> Result<Value, CommandError> {
    let si = load_locked_scheduled_with_guard(cx, &input).await?;

    if !si.status.is_pending() {
        return Err(CommandError::conflict_with(
            "scheduled_invoice_not_pending",
            format!(
                "only pending scheduled invoices can be skipped (current status: {})",
                si.status
            ),
            Map::new(),
        ));
    }

    let updated = store_bp::mark_scheduled_invoice_skipped(&mut cx.tx, si.id, cx.now)
        .await?
        .ok_or_else(|| {
            CommandError::conflict_with(
                "scheduled_invoice_not_pending",
                "scheduled invoice is no longer pending",
                Map::new(),
            )
        })?;

    cx.emit(
        "scheduled_invoice.skipped",
        Some(updated.id),
        json!({
            "scheduled_invoice_id": updated.id,
            "billing_plan_id": updated.billing_plan_id,
            "scheduled_date": updated.scheduled_date,
        }),
    )
    .await?;

    Ok(json!({ "scheduled_invoice": serialize_scheduled_invoice(&updated) }))
}

// ── scheduled_invoice.delete ──────────────────────────────────────────────────

async fn delete_scheduled(cx: &mut Cx<'_>, input: ScheduledInvoiceIdInput) -> Result<Value, CommandError> {
    let si = load_locked_scheduled_with_guard(cx, &input).await?;

    if !si.status.is_pending() {
        return Err(CommandError::conflict_with(
            "scheduled_invoice_not_pending",
            format!(
                "only pending scheduled invoices can be deleted (current status: {})",
                si.status
            ),
            Map::new(),
        ));
    }

    if !store_bp::delete_pending_scheduled_invoice(&mut cx.tx, si.id).await? {
        return Err(CommandError::conflict_with(
            "scheduled_invoice_not_pending",
            "scheduled invoice is no longer pending",
            Map::new(),
        ));
    }

    cx.emit(
        "scheduled_invoice.deleted",
        Some(si.id),
        json!({
            "scheduled_invoice_id": si.id,
            "billing_plan_id": si.billing_plan_id,
            "scheduled_date": si.scheduled_date,
        }),
    )
    .await?;

    Ok(json!({
        "deleted": true,
        "scheduled_invoice_id": si.id,
    }))
}
