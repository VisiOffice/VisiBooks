//! Reminder policy CRUD commands (`reminder_policy.*`, issue #79).

use std::collections::HashSet;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use uuid::Uuid;
use visibooks_domain::reminder::{self, ReminderSeverity, ReminderValidationError};
use visibooks_store::reminders::{
    self as store_rem, NewReminderStep, ReminderPolicy, ReminderStep, UpsertReminderStep, WriteError,
};

use super::{CommandError, Cx, parse};

pub async fn run(cx: &mut Cx<'_>, name: &str, input: Value) -> Result<Value, CommandError> {
    match name {
        "reminder_policy.list" => list(cx, parse(input)?).await,
        "reminder_policy.get" => get(cx, parse(input)?).await,
        "reminder_policy.create" => create(cx, parse(input)?).await,
        "reminder_policy.update" => update(cx, parse(input)?).await,
        "reminder_policy.delete" => delete(cx, parse(input)?).await,
        _ => Err(CommandError::Unknown(name.to_owned())),
    }
}

fn validation_err(e: ReminderValidationError) -> CommandError {
    CommandError::Invalid(e.to_string())
}

fn write_err(e: WriteError) -> CommandError {
    match e {
        WriteError::DuplicateDefaultPolicy => CommandError::refused(
            "default_policy_already_exists",
            "a default reminder policy already exists for this company",
        ),
        WriteError::DuplicateStepPosition => CommandError::Invalid("duplicate step position within policy".into()),
        WriteError::DuplicateInvoiceStep => CommandError::refused(
            "duplicate_invoice_reminder",
            "a reminder already exists for this invoice and step",
        ),
        WriteError::PolicyInUse => CommandError::conflict_with(
            "policy_in_use",
            "policy is assigned to invoices or has scheduled reminders",
            Map::new(),
        ),
        WriteError::StepInUse => CommandError::conflict_with(
            "reminder_step_in_use",
            "cannot remove a reminder step that is referenced by invoice reminders",
            Map::new(),
        ),
        WriteError::StepNotInPolicy => CommandError::refused(
            "step_not_in_policy",
            "referenced reminder step does not belong to this policy",
        ),
        WriteError::Db(err) => CommandError::Internal(err),
    }
}

#[derive(Serialize)]
struct SerializedPolicySummary {
    id: Uuid,
    name: String,
    is_default: bool,
    active: bool,
    steps_count: i64,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}

#[derive(Serialize)]
struct SerializedStep {
    id: Uuid,
    position: i32,
    offset_days: i32,
    severity: ReminderSeverity,
    subject_template: String,
    body_template: Option<String>,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}

#[derive(Serialize)]
struct SerializedPolicyDetail {
    #[serde(flatten)]
    policy: SerializedPolicySummary,
    steps: Vec<SerializedStep>,
}

fn serialize_summary(p: ReminderPolicy, steps_count: i64) -> SerializedPolicySummary {
    SerializedPolicySummary {
        id: p.id,
        name: p.name,
        is_default: p.is_default,
        active: p.active,
        steps_count,
        created_at: p.created_at,
        updated_at: p.updated_at,
    }
}

fn serialize_step(s: ReminderStep) -> SerializedStep {
    SerializedStep {
        id: s.id,
        position: s.position,
        offset_days: s.offset_days,
        severity: s.severity,
        subject_template: s.subject_template,
        body_template: s.body_template,
        created_at: s.created_at,
        updated_at: s.updated_at,
    }
}

fn serialize_detail(p: ReminderPolicy, steps: Vec<ReminderStep>) -> SerializedPolicyDetail {
    let steps_count = steps.len() as i64;
    SerializedPolicyDetail {
        policy: serialize_summary(p, steps_count),
        steps: steps.into_iter().map(serialize_step).collect(),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EmptyInput {}

async fn list(cx: &mut Cx<'_>, _input: EmptyInput) -> Result<Value, CommandError> {
    let rows = store_rem::list_policies(&mut cx.tx).await?;
    let policies: Vec<SerializedPolicySummary> = rows
        .into_iter()
        .map(|s| serialize_summary(s.policy, s.steps_count))
        .collect();
    Ok(json!({
        "count": policies.len(),
        "reminder_policies": policies,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct IdInput {
    id: Uuid,
}

async fn get(cx: &mut Cx<'_>, input: IdInput) -> Result<Value, CommandError> {
    let policy = store_rem::get_policy_by_id(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("reminder_policy"))?;
    let steps = store_rem::list_steps_for_policy(&mut cx.tx, policy.id).await?;
    Ok(json!({ "reminder_policy": serialize_detail(policy, steps) }))
}

fn default_true() -> bool {
    true
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateStepInput {
    position: i32,
    offset_days: i32,
    #[serde(default)]
    severity: ReminderSeverity,
    subject_template: String,
    body_template: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateInput {
    name: String,
    #[serde(default)]
    is_default: bool,
    #[serde(default = "default_true")]
    active: bool,
    #[serde(default)]
    steps: Vec<CreateStepInput>,
}

struct PreparedStep {
    id: Option<Uuid>,
    position: i32,
    offset_days: i32,
    severity: ReminderSeverity,
    subject_template: String,
    body_template: Option<String>,
}

fn validate_steps_create(raw: Vec<CreateStepInput>) -> Result<Vec<PreparedStep>, CommandError> {
    let positions: Vec<i32> = raw.iter().map(|s| s.position).collect();
    reminder::validate_unique_step_positions(&positions).map_err(validation_err)?;

    let mut out = Vec::with_capacity(raw.len());
    for (idx, s) in raw.into_iter().enumerate() {
        let step_no = idx + 1;
        let position = reminder::validate_step_position(s.position)
            .map_err(|e| CommandError::Invalid(format!("step {step_no}: {e}")))?;
        let offset_days = reminder::validate_offset_days(s.offset_days)
            .map_err(|e| CommandError::Invalid(format!("step {step_no}: {e}")))?;
        let subject_template = reminder::normalize_subject_template(&s.subject_template)
            .map_err(|e| CommandError::Invalid(format!("step {step_no}: {e}")))?;
        let body_template = reminder::normalize_body_template(s.body_template.as_deref())
            .map_err(|e| CommandError::Invalid(format!("step {step_no}: {e}")))?;
        out.push(PreparedStep {
            id: None,
            position,
            offset_days,
            severity: s.severity,
            subject_template,
            body_template,
        });
    }
    Ok(out)
}

async fn create(cx: &mut Cx<'_>, input: CreateInput) -> Result<Value, CommandError> {
    let name = reminder::normalize_policy_name(&input.name).map_err(validation_err)?;
    let prepared_steps = validate_steps_create(input.steps)?;

    let new_steps: Vec<NewReminderStep<'_>> = prepared_steps
        .iter()
        .map(|s| NewReminderStep {
            position: s.position,
            offset_days: s.offset_days,
            severity: s.severity,
            subject_template: &s.subject_template,
            body_template: s.body_template.as_deref(),
        })
        .collect();

    let (policy, steps) = store_rem::create_policy(
        &mut cx.tx,
        cx.company_id,
        &name,
        input.is_default,
        input.active,
        &new_steps,
        cx.now,
    )
    .await
    .map_err(write_err)?;

    cx.emit(
        "reminder_policy.created",
        Some(policy.id),
        json!({
            "reminder_policy_id": policy.id,
            "name": policy.name,
            "is_default": policy.is_default,
            "active": policy.active,
            "steps_count": steps.len(),
        }),
    )
    .await?;

    Ok(json!({ "reminder_policy": serialize_detail(policy, steps) }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateStepInput {
    id: Option<Uuid>,
    position: i32,
    offset_days: i32,
    #[serde(default)]
    severity: ReminderSeverity,
    subject_template: String,
    body_template: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateInput {
    id: Uuid,
    name: Option<String>,
    is_default: Option<bool>,
    active: Option<bool>,
    steps: Option<Vec<UpdateStepInput>>,
}

#[derive(PartialEq, Eq)]
struct StepComparable {
    id: Option<Uuid>,
    position: i32,
    offset_days: i32,
    severity: ReminderSeverity,
    subject_template: String,
    body_template: Option<String>,
}

async fn update(cx: &mut Cx<'_>, input: UpdateInput) -> Result<Value, CommandError> {
    let before = store_rem::get_policy_for_update(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("reminder_policy"))?;
    let existing_steps = store_rem::list_steps_for_policy(&mut cx.tx, before.id).await?;

    let name = match input.name {
        Some(ref raw) => reminder::normalize_policy_name(raw).map_err(validation_err)?,
        None => before.name.clone(),
    };
    let is_default = input.is_default.unwrap_or(before.is_default);
    let active = input.active.unwrap_or(before.active);

    let (prepared_steps, steps_changed) = match input.steps {
        Some(raw) => {
            let positions: Vec<i32> = raw.iter().map(|s| s.position).collect();
            reminder::validate_unique_step_positions(&positions).map_err(validation_err)?;

            let mut seen_ids = HashSet::new();
            let mut prepared = Vec::with_capacity(raw.len());
            for (idx, s) in raw.into_iter().enumerate() {
                let step_no = idx + 1;
                if let Some(sid) = s.id
                    && !seen_ids.insert(sid)
                {
                    return Err(CommandError::Invalid(format!(
                        "step {step_no}: duplicate step id {sid}"
                    )));
                }
                let position = reminder::validate_step_position(s.position)
                    .map_err(|e| CommandError::Invalid(format!("step {step_no}: {e}")))?;
                let offset_days = reminder::validate_offset_days(s.offset_days)
                    .map_err(|e| CommandError::Invalid(format!("step {step_no}: {e}")))?;
                let subject_template = reminder::normalize_subject_template(&s.subject_template)
                    .map_err(|e| CommandError::Invalid(format!("step {step_no}: {e}")))?;
                let body_template = reminder::normalize_body_template(s.body_template.as_deref())
                    .map_err(|e| CommandError::Invalid(format!("step {step_no}: {e}")))?;
                prepared.push(PreparedStep {
                    id: s.id,
                    position,
                    offset_days,
                    severity: s.severity,
                    subject_template,
                    body_template,
                });
            }
            prepared.sort_by_key(|s| (s.position, s.id));

            let before_comp: Vec<StepComparable> = existing_steps
                .iter()
                .map(|s| StepComparable {
                    id: Some(s.id),
                    position: s.position,
                    offset_days: s.offset_days,
                    severity: s.severity,
                    subject_template: s.subject_template.clone(),
                    body_template: s.body_template.clone(),
                })
                .collect();
            let after_comp: Vec<StepComparable> = prepared
                .iter()
                .map(|s| StepComparable {
                    id: s.id,
                    position: s.position,
                    offset_days: s.offset_days,
                    severity: s.severity,
                    subject_template: s.subject_template.clone(),
                    body_template: s.body_template.clone(),
                })
                .collect();
            let changed = before_comp != after_comp;
            (Some(prepared), changed)
        }
        None => (None, false),
    };

    let mut changes = Map::new();
    if before.name != name {
        changes.insert("name".into(), json!({ "from": before.name, "to": name }));
    }
    if before.is_default != is_default {
        changes.insert(
            "is_default".into(),
            json!({ "from": before.is_default, "to": is_default }),
        );
    }
    if before.active != active {
        changes.insert("active".into(), json!({ "from": before.active, "to": active }));
    }
    if steps_changed {
        let to_count = prepared_steps.as_ref().map_or(existing_steps.len(), Vec::len);
        changes.insert(
            "steps".into(),
            json!({ "from_count": existing_steps.len(), "to_count": to_count }),
        );
    }

    if changes.is_empty() {
        return Err(CommandError::NoChange("reminder_policy.update"));
    }

    let upsert_refs: Option<Vec<UpsertReminderStep<'_>>> = prepared_steps.as_ref().map(|steps| {
        steps
            .iter()
            .map(|s| UpsertReminderStep {
                id: s.id,
                position: s.position,
                offset_days: s.offset_days,
                severity: s.severity,
                subject_template: &s.subject_template,
                body_template: s.body_template.as_deref(),
            })
            .collect()
    });

    let (updated, steps) = store_rem::update_policy(
        &mut cx.tx,
        cx.company_id,
        before.id,
        &name,
        is_default,
        active,
        upsert_refs.as_deref(),
        cx.now,
    )
    .await
    .map_err(write_err)?
    .ok_or(CommandError::NotFound("reminder_policy"))?;

    cx.emit(
        "reminder_policy.updated",
        Some(updated.id),
        json!({ "reminder_policy_id": updated.id, "changes": changes }),
    )
    .await?;

    Ok(json!({ "reminder_policy": serialize_detail(updated, steps) }))
}

async fn delete(cx: &mut Cx<'_>, input: IdInput) -> Result<Value, CommandError> {
    let policy = store_rem::get_policy_for_update(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("reminder_policy"))?;

    if store_rem::policy_has_invoices(&mut cx.tx, policy.id).await? {
        return Err(CommandError::conflict_with(
            "policy_in_use",
            "policy is assigned to invoices",
            Map::new(),
        ));
    }
    if store_rem::policy_has_reminders(&mut cx.tx, policy.id).await? {
        return Err(CommandError::conflict_with(
            "policy_in_use",
            "policy has scheduled or sent invoice reminders",
            Map::new(),
        ));
    }

    let deleted = store_rem::delete_policy(&mut cx.tx, policy.id)
        .await
        .map_err(write_err)?;
    if !deleted {
        return Err(CommandError::NotFound("reminder_policy"));
    }

    cx.emit(
        "reminder_policy.deleted",
        Some(policy.id),
        json!({
            "reminder_policy_id": policy.id,
            "name": policy.name,
        }),
    )
    .await?;

    Ok(json!({
        "deleted": true,
        "reminder_policy_id": policy.id,
    }))
}
