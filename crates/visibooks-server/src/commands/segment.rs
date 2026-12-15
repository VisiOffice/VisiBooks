use std::collections::{BTreeMap, BTreeSet};

use chrono::{Datelike, NaiveDate};
use serde::{Deserialize, Deserializer};
use serde_json::{Map, Value, json};
use uuid::Uuid;
use visibooks_domain::ledger::EntryStatus;
use visibooks_domain::segment::{self, MAX_CODE_LEN, SegmentError, SegmentStatus};
use visibooks_store::accounts;
use visibooks_store::import::UpsertOutcome;
use visibooks_store::segments::{
    self, NewSegment, NewSegmentType, Segment, SegmentType, UpdateSegment, UpdateSegmentType, WriteError,
};
use visibooks_store::settings;

use super::{CommandError, Cx, parse};

const MAX_UNASSIGNED_LINES: i64 = 200;

pub async fn run(cx: &mut Cx<'_>, name: &str, input: Value) -> Result<Value, CommandError> {
    match name {
        "segment_type.list" => list_types(cx, parse(input)?).await,
        "segment_type.get" => get_type(cx, parse(input)?).await,
        "segment_type.create" => create_type(cx, parse(input)?).await,
        "segment_type.update" => update_type(cx, parse(input)?).await,
        "segment_type.delete" => delete_type(cx, parse(input)?).await,
        "segment.list" => list_segments(cx, parse(input)?).await,
        "segment.get" => get_segment(cx, parse(input)?).await,
        "segment.create" => create_segment(cx, parse(input)?).await,
        "segment.update" => update_segment(cx, parse(input)?).await,
        "segment.delete" => delete_segment(cx, parse(input)?).await,
        "segment_requirement.list" => list_requirements(cx, parse(input)?).await,
        "segment_requirement.set" => set_requirements(cx, parse(input)?).await,
        "segment_requirement.clear" => clear_requirements(cx, parse(input)?).await,
        "line_segment.batch_assign" => batch_assign(cx, parse(input)?).await,
        "report.missing_segments" => missing_segments(cx, parse(input)?).await,
        "report.unassigned_lines" => unassigned_lines(cx, parse(input)?).await,
        _ => Err(CommandError::Unknown(name.to_owned())),
    }
}

fn rule_err(e: SegmentError) -> CommandError {
    CommandError::refused(e.code(), e.to_string())
}

fn write_err(e: WriteError, code_hint: &str) -> CommandError {
    match e {
        WriteError::DuplicateTypeCode => CommandError::refused(
            "duplicate_segment_type_code",
            format!("segment type code '{code_hint}' already exists"),
        ),
        WriteError::MaxSegmentTypesReached => rule_err(SegmentError::MaxSegmentTypesReached {
            max: segment::MAX_SEGMENT_TYPES_PER_COMPANY,
        }),
        WriteError::DuplicateSegmentCode => CommandError::refused(
            "duplicate_segment_code",
            format!("segment code '{code_hint}' already exists for this segment type"),
        ),
        WriteError::SegmentTypeHasSegments => {
            CommandError::Conflict("cannot delete segment type while segments exist".into())
        }
        WriteError::SegmentTypeHasLineSegments => {
            CommandError::Conflict("cannot delete segment type with journal line assignments".into())
        }
        WriteError::SegmentHasLineSegments => {
            CommandError::Conflict("cannot delete segment with journal line assignments".into())
        }
        WriteError::ParentWrongType => rule_err(SegmentError::ParentWrongType),
        WriteError::DuplicateRequirement => CommandError::refused(
            "duplicate_segment_requirement",
            "account already requires this segment type",
        ),
        WriteError::DuplicateLineSegmentType => CommandError::refused(
            "duplicate_line_segment_type",
            "journal line already has a segment for this segment type",
        ),
        WriteError::SegmentWrongType => {
            CommandError::refused("segment_wrong_type", "segment must belong to the declared segment type")
        }
        WriteError::Db(err) => CommandError::Internal(err),
    }
}

fn validate_name(raw: &str) -> Result<&str, CommandError> {
    let s = raw.trim();
    if s.is_empty() || s.chars().count() > 200 {
        return Err(CommandError::Invalid("name must be 1-200 characters".into()));
    }
    Ok(s)
}

fn validate_segment_code(raw: &str) -> Result<&str, CommandError> {
    let s = raw.trim();
    if s.is_empty() || s.chars().count() > MAX_CODE_LEN {
        return Err(CommandError::Invalid(format!(
            "code must be 1-{MAX_CODE_LEN} characters"
        )));
    }
    Ok(s)
}

fn validate_type_code(raw: &str) -> Result<&str, CommandError> {
    let s = raw.trim();
    segment::validate_segment_type_code(s).map_err(rule_err)?;
    Ok(s)
}

fn segment_json(s: &Segment) -> Value {
    json!({
        "id": s.id,
        "segment_type_id": s.segment_type_id,
        "parent_id": s.parent_id,
        "name": s.name,
        "code": s.code,
        "active": s.active,
        "status": s.status,
        "accepts_postings": s.accepts_postings(),
        "created_at": s.created_at,
        "updated_at": s.updated_at,
    })
}

fn type_with_segments_json(t: &SegmentType, segs: &[Segment]) -> Value {
    let nested: Vec<Value> = segs.iter().map(segment_json).collect();
    json!({
        "id": t.id,
        "name": t.name,
        "code": t.code,
        "position": t.position,
        "active": t.active,
        "created_at": t.created_at,
        "updated_at": t.updated_at,
        "segments": nested,
    })
}

fn record_change<T: PartialEq + serde::Serialize>(changes: &mut Map<String, Value>, field: &str, from: &T, to: &T) {
    if from != to {
        changes.insert(field.to_owned(), json!({ "from": from, "to": to }));
    }
}

/// Distinguishes an omitted JSON field (`None`) from an explicit `null`
/// (`Some(None)`) or value (`Some(Some(v))`).
fn deserialize_patch<'de, T, D>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    T: Deserialize<'de>,
    D: Deserializer<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

fn default_true() -> bool {
    true
}

// ── Segment types ─────────────────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListTypesInput {
    active: Option<bool>,
}

async fn list_types(cx: &mut Cx<'_>, input: ListTypesInput) -> Result<Value, CommandError> {
    let types = segments::list_types(&mut cx.tx, input.active).await?;
    let active_segs = segments::list_segments(&mut cx.tx, None, Some(true), None, false).await?;
    let mut by_type: BTreeMap<Uuid, Vec<Segment>> = BTreeMap::new();
    for seg in active_segs {
        by_type.entry(seg.segment_type_id).or_default().push(seg);
    }
    let out: Vec<Value> = types
        .iter()
        .map(|t| {
            let segs = by_type.get(&t.id).map(Vec::as_slice).unwrap_or(&[]);
            type_with_segments_json(t, segs)
        })
        .collect();
    Ok(json!({ "segment_types": out }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GetTypeInput {
    id: Option<Uuid>,
    code: Option<String>,
}

async fn get_type(cx: &mut Cx<'_>, input: GetTypeInput) -> Result<Value, CommandError> {
    let st = match (input.id, input.code) {
        (Some(id), None) => segments::get_type_by_id(&mut cx.tx, id).await?,
        (None, Some(raw)) => {
            let code = raw.trim();
            if code.is_empty() || code.chars().count() > MAX_CODE_LEN {
                return Err(CommandError::Invalid(format!(
                    "code must be 1-{MAX_CODE_LEN} characters"
                )));
            }
            segments::get_type_by_code(&mut cx.tx, code).await?
        }
        _ => return Err(CommandError::Invalid("provide either id or code".into())),
    }
    .ok_or(CommandError::NotFound("segment_type"))?;

    let segs = segments::list_segments(&mut cx.tx, Some(st.id), Some(true), None, false).await?;
    Ok(json!({ "segment_type": type_with_segments_json(&st, &segs) }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateTypeInput {
    name: String,
    code: String,
    #[serde(default)]
    position: i32,
    #[serde(default = "default_true")]
    active: bool,
}

async fn create_type(cx: &mut Cx<'_>, input: CreateTypeInput) -> Result<Value, CommandError> {
    let company_settings = settings::get_or_default(&mut cx.tx, cx.company_id).await?;
    if !company_settings.segmentation_enabled {
        return Err(CommandError::refused(
            "segmentation_disabled",
            "segmentation is not enabled in company settings",
        ));
    }

    let name = validate_name(&input.name)?;
    let code = validate_type_code(&input.code)?;

    let count = segments::count_types(&mut cx.tx).await? as usize;
    segment::validate_segment_type_limit(count).map_err(rule_err)?;

    let st = segments::create_type(
        &mut cx.tx,
        cx.company_id,
        NewSegmentType {
            name,
            code,
            position: input.position,
            active: input.active,
        },
        cx.now,
    )
    .await
    .map_err(|e| write_err(e, code))?;

    cx.emit("segment_type.created", Some(st.id), json!({ "segment_type": st }))
        .await?;
    Ok(json!({ "segment_type": st }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateTypeInput {
    id: Uuid,
    name: Option<String>,
    code: Option<String>,
    position: Option<i32>,
    active: Option<bool>,
}

async fn update_type(cx: &mut Cx<'_>, input: UpdateTypeInput) -> Result<Value, CommandError> {
    let before = segments::get_type_by_id(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("segment_type"))?;

    let name = match input.name {
        Some(ref raw) => validate_name(raw)?,
        None => before.name.as_str(),
    };
    let code = match input.code {
        Some(ref raw) => validate_type_code(raw)?,
        None => before.code.as_str(),
    };
    let position = input.position.unwrap_or(before.position);
    let active = input.active.unwrap_or(before.active);

    let mut changes = Map::new();
    record_change(&mut changes, "name", &before.name, &name.to_owned());
    record_change(&mut changes, "code", &before.code, &code.to_owned());
    record_change(&mut changes, "position", &before.position, &position);
    record_change(&mut changes, "active", &before.active, &active);

    if changes.is_empty() {
        return Err(CommandError::NoChange("segment_type.update"));
    }

    let after = segments::update_type(
        &mut cx.tx,
        before.id,
        UpdateSegmentType {
            name,
            code,
            position,
            active,
        },
        cx.now,
    )
    .await
    .map_err(|e| write_err(e, code))?
    .ok_or(CommandError::NotFound("segment_type"))?;

    cx.emit("segment_type.updated", Some(after.id), json!({ "changes": changes }))
        .await?;
    Ok(json!({ "segment_type": after }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct IdInput {
    id: Uuid,
}

async fn delete_type(cx: &mut Cx<'_>, input: IdInput) -> Result<Value, CommandError> {
    let before = segments::get_type_by_id(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("segment_type"))?;

    if segments::type_has_line_segments(&mut cx.tx, before.id).await? {
        return Err(CommandError::Conflict(
            "cannot delete segment type with journal line assignments".into(),
        ));
    }

    if segments::count_segments_for_type(&mut cx.tx, before.id).await? > 0 {
        return Err(CommandError::Conflict(
            "cannot delete segment type while segments exist".into(),
        ));
    }

    let removed_requirements = segments::count_requirements_for_type(&mut cx.tx, before.id).await?;
    if !segments::delete_type(&mut cx.tx, before.id)
        .await
        .map_err(|e| write_err(e, &before.code))?
    {
        return Err(CommandError::NotFound("segment_type"));
    }

    cx.emit(
        "segment_type.deleted",
        Some(before.id),
        json!({
            "code": before.code,
            "name": before.name,
            "removed_requirements": removed_requirements,
        }),
    )
    .await?;
    Ok(json!({
        "deleted": before,
        "removed_requirements": removed_requirements,
    }))
}

// ── Segments ──────────────────────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListSegmentsInput {
    segment_type_id: Option<Uuid>,
    #[serde(default)]
    include_inactive: bool,
    status: Option<SegmentStatus>,
    #[serde(default)]
    roots_only: bool,
}

async fn list_segments(cx: &mut Cx<'_>, input: ListSegmentsInput) -> Result<Value, CommandError> {
    if let Some(tid) = input.segment_type_id
        && segments::get_type_by_id(&mut cx.tx, tid).await?.is_none()
    {
        return Err(CommandError::NotFound("segment_type"));
    }

    let active_filter = (!input.include_inactive).then_some(true);
    let items = segments::list_segments(
        &mut cx.tx,
        input.segment_type_id,
        active_filter,
        input.status,
        input.roots_only,
    )
    .await?;
    let out: Vec<Value> = items.iter().map(segment_json).collect();
    Ok(json!({ "segments": out }))
}

async fn get_segment(cx: &mut Cx<'_>, input: IdInput) -> Result<Value, CommandError> {
    let seg = segments::get_segment_by_id(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("segment"))?;
    Ok(json!({ "segment": segment_json(&seg) }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateSegmentInput {
    segment_type_id: Uuid,
    name: String,
    code: String,
    parent_id: Option<Uuid>,
    #[serde(default = "default_true")]
    active: bool,
    #[serde(default)]
    status: SegmentStatus,
}

async fn create_segment(cx: &mut Cx<'_>, input: CreateSegmentInput) -> Result<Value, CommandError> {
    if segments::get_type_by_id(&mut cx.tx, input.segment_type_id)
        .await?
        .is_none()
    {
        return Err(CommandError::NotFound("segment_type"));
    }

    let name = validate_name(&input.name)?;
    let code = validate_segment_code(&input.code)?;

    if let Some(pid) = input.parent_id {
        let parent = segments::get_segment_by_id(&mut cx.tx, pid)
            .await?
            .ok_or_else(|| CommandError::refused("parent_not_found", "parent segment not found"))?;
        segment::validate_parent_same_type(input.segment_type_id, parent.segment_type_id).map_err(rule_err)?;
    }

    let seg = segments::create_segment(
        &mut cx.tx,
        cx.company_id,
        NewSegment {
            segment_type_id: input.segment_type_id,
            parent_id: input.parent_id,
            name,
            code,
            active: input.active,
            status: input.status,
        },
        cx.now,
    )
    .await
    .map_err(|e| write_err(e, code))?;

    let view = segment_json(&seg);
    cx.emit("segment.created", Some(seg.id), json!({ "segment": view }))
        .await?;
    Ok(json!({ "segment": view }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateSegmentInput {
    id: Uuid,
    name: Option<String>,
    code: Option<String>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    parent_id: Option<Option<Uuid>>,
    active: Option<bool>,
    status: Option<SegmentStatus>,
}

async fn update_segment(cx: &mut Cx<'_>, input: UpdateSegmentInput) -> Result<Value, CommandError> {
    let before = segments::get_segment_by_id(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("segment"))?;

    let name = match input.name {
        Some(ref raw) => validate_name(raw)?,
        None => before.name.as_str(),
    };
    let code = match input.code {
        Some(ref raw) => validate_segment_code(raw)?,
        None => before.code.as_str(),
    };
    let parent_id = input.parent_id.unwrap_or(before.parent_id);
    let active = input.active.unwrap_or(before.active);
    let status = input.status.unwrap_or(before.status);

    if parent_id != before.parent_id
        && let Some(pid) = parent_id
    {
        let parent = segments::get_segment_by_id(&mut cx.tx, pid)
            .await?
            .ok_or_else(|| CommandError::refused("parent_not_found", "parent segment not found"))?;
        segment::validate_parent_same_type(before.segment_type_id, parent.segment_type_id).map_err(rule_err)?;
        if segments::is_ancestor(&mut cx.tx, before.id, pid).await? {
            return Err(CommandError::refused(
                "parent_cycle",
                "parent segment cannot be this segment or one of its descendants",
            ));
        }
    }

    let mut changes = Map::new();
    record_change(&mut changes, "name", &before.name, &name.to_owned());
    record_change(&mut changes, "code", &before.code, &code.to_owned());
    record_change(&mut changes, "parent_id", &before.parent_id, &parent_id);
    record_change(&mut changes, "active", &before.active, &active);
    record_change(&mut changes, "status", &before.status, &status);

    if changes.is_empty() {
        return Err(CommandError::NoChange("segment.update"));
    }

    let after = segments::update_segment(
        &mut cx.tx,
        before.id,
        UpdateSegment {
            parent_id,
            name,
            code,
            active,
            status,
        },
        cx.now,
    )
    .await
    .map_err(|e| write_err(e, code))?
    .ok_or(CommandError::NotFound("segment"))?;

    cx.emit("segment.updated", Some(after.id), json!({ "changes": changes }))
        .await?;
    Ok(json!({ "segment": segment_json(&after) }))
}

async fn delete_segment(cx: &mut Cx<'_>, input: IdInput) -> Result<Value, CommandError> {
    let before = segments::get_segment_by_id(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("segment"))?;

    if segments::has_line_segments(&mut cx.tx, before.id).await? {
        return Err(CommandError::Conflict(
            "cannot delete segment with journal line assignments".into(),
        ));
    }

    let unlinked_children = segments::count_children(&mut cx.tx, before.id).await?;
    if !segments::delete_segment(&mut cx.tx, before.id).await? {
        return Err(CommandError::NotFound("segment"));
    }

    let view = segment_json(&before);
    cx.emit(
        "segment.deleted",
        Some(before.id),
        json!({
            "segment_type_id": before.segment_type_id,
            "code": before.code,
            "name": before.name,
            "unlinked_children": unlinked_children,
        }),
    )
    .await?;
    Ok(json!({
        "deleted": view,
        "unlinked_children": unlinked_children,
    }))
}

// ── Account segment requirements ──────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListRequirementsInput {
    account_id: Option<Uuid>,
    segment_type_id: Option<Uuid>,
}

async fn list_requirements(cx: &mut Cx<'_>, input: ListRequirementsInput) -> Result<Value, CommandError> {
    let reqs = segments::list_requirements(&mut cx.tx, input.account_id, input.segment_type_id).await?;
    Ok(json!({ "requirements": reqs }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SetRequirementsInput {
    account_id: Uuid,
    segment_type_ids: Vec<Uuid>,
}

async fn set_requirements(cx: &mut Cx<'_>, input: SetRequirementsInput) -> Result<Value, CommandError> {
    if accounts::get_by_id(&mut cx.tx, input.account_id).await?.is_none() {
        return Err(CommandError::NotFound("account"));
    }

    let desired: BTreeSet<Uuid> = input.segment_type_ids.into_iter().collect();
    for &tid in &desired {
        if segments::get_type_by_id(&mut cx.tx, tid).await?.is_none() {
            return Err(CommandError::refused(
                "segment_type_not_found",
                format!("segment type {tid} not found"),
            ));
        }
    }

    let existing = segments::list_requirements(&mut cx.tx, Some(input.account_id), None).await?;
    let current: BTreeSet<Uuid> = existing.iter().map(|r| r.segment_type_id).collect();

    let to_add: Vec<Uuid> = desired.difference(&current).copied().collect();
    let to_remove: Vec<Uuid> = current.difference(&desired).copied().collect();

    if to_add.is_empty() && to_remove.is_empty() {
        return Err(CommandError::NoChange("segment_requirement.set"));
    }

    for tid in &to_remove {
        segments::remove_requirement(&mut cx.tx, input.account_id, *tid).await?;
    }
    for tid in &to_add {
        segments::add_requirement(&mut cx.tx, cx.company_id, input.account_id, *tid, cx.now)
            .await
            .map_err(|e| write_err(e, ""))?;
    }

    let updated = segments::list_requirements(&mut cx.tx, Some(input.account_id), None).await?;
    let required_ids: Vec<Uuid> = updated.iter().map(|r| r.segment_type_id).collect();

    cx.emit(
        "account_segment_requirements.updated",
        Some(input.account_id),
        json!({
            "account_id": input.account_id,
            "added": to_add,
            "removed": to_remove,
            "required_segment_type_ids": required_ids,
        }),
    )
    .await?;

    Ok(json!({
        "account_id": input.account_id,
        "required_segment_type_ids": required_ids,
        "requirements": updated,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ClearRequirementsInput {
    account_id: Uuid,
    segment_type_id: Option<Uuid>,
}

async fn clear_requirements(cx: &mut Cx<'_>, input: ClearRequirementsInput) -> Result<Value, CommandError> {
    if accounts::get_by_id(&mut cx.tx, input.account_id).await?.is_none() {
        return Err(CommandError::NotFound("account"));
    }

    let removed = match input.segment_type_id {
        Some(tid) => {
            if !segments::remove_requirement(&mut cx.tx, input.account_id, tid).await? {
                return Err(CommandError::NoChange("segment_requirement.clear"));
            }
            vec![tid]
        }
        None => {
            let ids = segments::remove_all_requirements_for_account(&mut cx.tx, input.account_id).await?;
            if ids.is_empty() {
                return Err(CommandError::NoChange("segment_requirement.clear"));
            }
            ids
        }
    };

    let remaining = segments::list_requirements(&mut cx.tx, Some(input.account_id), None).await?;
    let remaining_ids: Vec<Uuid> = remaining.iter().map(|r| r.segment_type_id).collect();

    cx.emit(
        "account_segment_requirements.cleared",
        Some(input.account_id),
        json!({
            "account_id": input.account_id,
            "removed": removed,
            "required_segment_type_ids": remaining_ids,
        }),
    )
    .await?;

    Ok(json!({
        "account_id": input.account_id,
        "removed_segment_type_ids": removed,
        "required_segment_type_ids": remaining_ids,
        "requirements": remaining,
    }))
}

// ── Line segment batch assign & gap reports ───────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BatchAssignInput {
    segment_type_id: Uuid,
    segment_id: Uuid,
    journal_line_ids: Vec<Uuid>,
}

async fn batch_assign(cx: &mut Cx<'_>, input: BatchAssignInput) -> Result<Value, CommandError> {
    if input.journal_line_ids.is_empty() {
        return Err(CommandError::Invalid("journal_line_ids must not be empty".into()));
    }

    let segment_type = segments::get_type_by_id(&mut cx.tx, input.segment_type_id)
        .await?
        .ok_or(CommandError::NotFound("segment_type"))?;

    let seg = segments::get_segment_by_id(&mut cx.tx, input.segment_id)
        .await?
        .ok_or(CommandError::NotFound("segment"))?;

    if seg.segment_type_id != segment_type.id {
        return Err(CommandError::refused(
            "segment_wrong_type",
            format!(
                "segment '{}' does not belong to segment type '{}'",
                seg.name, segment_type.name
            ),
        ));
    }

    let unique_line_ids: Vec<Uuid> = input
        .journal_line_ids
        .into_iter()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();

    let found_lines = segments::find_journal_lines_meta(&mut cx.tx, &unique_line_ids).await?;
    if found_lines.len() != unique_line_ids.len() {
        return Err(CommandError::refused(
            "journal_lines_not_found",
            "one or more journal lines were not found or belong to another company",
        ));
    }

    let mut created: usize = 0;
    let mut updated: usize = 0;
    let mut changed_line_ids: Vec<Uuid> = Vec::new();
    let mut affected_entry_ids: BTreeSet<Uuid> = BTreeSet::new();
    let mut posted_line_count: usize = 0;

    for meta in &found_lines {
        let outcome =
            segments::upsert_line_segment(&mut cx.tx, cx.company_id, meta.id, segment_type.id, seg.id, cx.now)
                .await
                .map_err(|e| write_err(e, &seg.code))?;

        match outcome {
            UpsertOutcome::Inserted => {
                created += 1;
                changed_line_ids.push(meta.id);
                affected_entry_ids.insert(meta.journal_entry_id);
                if meta.status != EntryStatus::Draft {
                    posted_line_count += 1;
                }
            }
            UpsertOutcome::Updated => {
                updated += 1;
                changed_line_ids.push(meta.id);
                affected_entry_ids.insert(meta.journal_entry_id);
                if meta.status != EntryStatus::Draft {
                    posted_line_count += 1;
                }
            }
            UpsertOutcome::Unchanged => {}
        }
    }

    let total = created + updated;
    if total == 0 {
        return Err(CommandError::NoChange("line_segment.batch_assign"));
    }

    let entry_ids: Vec<Uuid> = affected_entry_ids.into_iter().collect();
    cx.emit(
        "line_segment.batch_assigned",
        Some(seg.id),
        json!({
            "segment_type_id": segment_type.id,
            "segment_id": seg.id,
            "created": created,
            "updated": updated,
            "total": total,
            "journal_line_ids": changed_line_ids,
            "journal_entry_ids": entry_ids,
            "posted_line_count": posted_line_count,
        }),
    )
    .await?;

    Ok(json!({
        "segment_type_id": segment_type.id,
        "segment_id": seg.id,
        "created": created,
        "updated": updated,
        "total": total,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EmptyInput {}

async fn missing_segments(cx: &mut Cx<'_>, _input: EmptyInput) -> Result<Value, CommandError> {
    let company_settings = settings::get_or_default(&mut cx.tx, cx.company_id).await?;
    if !company_settings.segmentation_enabled {
        return Ok(json!({
            "segmentation_enabled": false,
            "gaps": [],
            "total_missing": 0,
        }));
    }

    let report = segments::missing_segments_report(&mut cx.tx).await?;
    Ok(json!({
        "segmentation_enabled": true,
        "gaps": report.gaps,
        "total_missing": report.total_missing,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UnassignedLinesInput {
    segment_type_id: Uuid,
    from: Option<NaiveDate>,
    to: Option<NaiveDate>,
}

async fn unassigned_lines(cx: &mut Cx<'_>, input: UnassignedLinesInput) -> Result<Value, CommandError> {
    let segment_type = segments::get_type_by_id(&mut cx.tx, input.segment_type_id)
        .await?
        .ok_or(CommandError::NotFound("segment_type"))?;

    let today = cx.now.date_naive();
    let from = input
        .from
        .unwrap_or_else(|| NaiveDate::from_ymd_opt(today.year(), today.month(), 1).expect("valid first of month"));
    let to = input.to.unwrap_or(today);
    if to < from {
        return Err(CommandError::Invalid("to date must be on or after from date".into()));
    }

    let (lines, total_count) =
        segments::unassigned_lines_report(&mut cx.tx, segment_type.id, from, to, MAX_UNASSIGNED_LINES).await?;

    Ok(json!({
        "segment_type": {
            "id": segment_type.id,
            "name": segment_type.name,
            "code": segment_type.code,
        },
        "from": from,
        "to": to,
        "lines": lines,
        "total_count": total_count,
    }))
}
