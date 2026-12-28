use std::collections::{HashMap, HashSet};

use chrono::NaiveDate;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value, json};
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::ledger::{EntryKind, EntrySource, EntryTotals, EntryType, ManualEntryType, Side};
use visibooks_domain::recurring::{
    self as domain, DEFAULT_HORIZON_MONTHS, DEFAULT_POSTING_DAY, Frequency, RecurringDefinition, RecurringError,
    RecurringLine, RecurringSource, RecurringStatus, RuleVersionSnapshot, ScheduledStatus,
};
use visibooks_store::accounts::{self, Account};
use visibooks_store::events::ActorKind;
use visibooks_store::journal::{self, JournalEntryRow, NewJournalEntry, NewJournalLine};
use visibooks_store::periods::{self, Period, PeriodError};
use visibooks_store::recurring::{
    self as store, NewRecurringEntry, NewRecurringLine, NewRuleVersion, RecurringEntryRow, RecurringLineRow,
    RecurringListItem, RuleVersionRow, RuleVersionSummary, ScheduledEntryRow, ScheduledFilter, UpdateRecurringEntry,
};
use visibooks_store::settings;

use super::contact;
use super::journal as journal_cmd;
use super::{CommandError, Cx, parse};
use crate::Actor;

static SYSTEM_ACTOR: Actor = Actor::System;

pub async fn run(cx: &mut Cx<'_>, name: &str, input: Value) -> Result<Value, CommandError> {
    match name {
        "recurring.list" => list(cx, parse(input)?).await,
        "recurring.get" => get(cx, parse(input)?).await,
        "recurring.list_scheduled" => list_scheduled(cx, parse(input)?).await,
        "recurring.versions" => versions(cx, parse(input)?).await,
        "recurring.create" => create(cx, parse(input)?).await,
        "recurring.update" => update(cx, parse(input)?).await,
        "recurring.generate_schedule" => generate_schedule(cx, parse(input)?).await,
        "recurring.pause" => pause(cx, parse(input)?).await,
        "recurring.resume" => resume(cx, parse(input)?).await,
        "recurring.terminate" => terminate(cx, parse(input)?).await,
        "recurring.post_scheduled" => post_scheduled(cx, parse(input)?).await,
        "recurring.post_due" => post_due(cx, parse(input)?).await,
        "recurring.post_due_auto" => post_due_auto(cx, parse(input)?).await,
        "recurring.skip" => skip(cx, parse(input)?).await,
        _ => Err(CommandError::Unknown(name.to_owned())),
    }
}

fn recurring_err(e: RecurringError) -> CommandError {
    CommandError::refused(e.code(), e.to_string())
}

fn map_period_err(e: PeriodError) -> CommandError {
    match e {
        PeriodError::Closed(p) => CommandError::refused(
            "period_not_open",
            format!("period '{}' ({} to {}) is closed", p.name, p.start_date, p.end_date),
        ),
        PeriodError::Overlap => CommandError::refused(
            "period_overlap",
            "cannot auto-create calendar-month period because a partial period overlaps it",
        ),
        PeriodError::Referenced => {
            CommandError::refused("period_has_entries", "period is referenced by existing ledger records")
        }
        PeriodError::Db(err) => CommandError::from(err),
    }
}

fn deserialize_patch<'de, T, D>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    T: Deserialize<'de>,
    D: Deserializer<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

fn actor_person_id(actor: &Actor) -> Option<Uuid> {
    match actor {
        Actor::Person { person_id } => Some(*person_id),
        Actor::Agent { .. } | Actor::System => None,
    }
}

fn normalize_memo(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned)
}

fn record_change<T: PartialEq + Serialize>(changes: &mut Map<String, Value>, field: &str, from: &T, to: &T) {
    if from != to {
        changes.insert(field.to_owned(), json!({ "from": from, "to": to }));
    }
}

async fn validate_line_accounts(cx: &mut Cx<'_>, lines: &[RecurringLine]) -> Result<(), CommandError> {
    let ids: Vec<Uuid> = lines
        .iter()
        .map(|l| l.account_id)
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let found = accounts::get_many_by_ids(&mut cx.tx, &ids).await?;
    let by_id: HashMap<Uuid, Account> = found.into_iter().map(|a| (a.id, a)).collect();

    for line in lines {
        let Some(acct) = by_id.get(&line.account_id) else {
            return Err(CommandError::refused(
                "account_not_found",
                format!("account {} not found", line.account_id),
            ));
        };
        if !acct.active {
            return Err(CommandError::refused(
                "account_inactive",
                format!(
                    "account {} ({}) is inactive and cannot be used on recurring entries",
                    acct.number, acct.name
                ),
            ));
        }
    }
    Ok(())
}

fn definition_from_rows(entry: &RecurringEntryRow, lines: &[RecurringLineRow]) -> RecurringDefinition {
    RecurringDefinition {
        name: entry.name.clone(),
        memo: entry.memo.clone(),
        frequency: entry.frequency,
        posting_day: entry.posting_day,
        start_date: entry.start_date,
        end_date: entry.end_date,
        entry_type: entry.entry_type,
        schedule_horizon_months: entry.schedule_horizon_months,
        source: entry.source,
        auto_post: entry.auto_post,
        lines: lines
            .iter()
            .map(|l| RecurringLine {
                account_id: l.account_id,
                side: l.side,
                amount: l.amount,
                memo: l.memo.clone(),
                contact_id: l.contact_id,
                position: l.position,
            })
            .collect(),
    }
}

async fn capture_version_for_rows(
    cx: &mut Cx<'_>,
    entry: &RecurringEntryRow,
    lines: &[RecurringLineRow],
) -> Result<(RuleVersionRow, RuleVersionSnapshot), CommandError> {
    let def = definition_from_rows(entry, lines);
    let snap = domain::build_rule_snapshot(&def, entry.status);
    let empty_evidence = json!({});
    let version = store::capture_rule_version(
        &mut cx.tx,
        cx.company_id,
        NewRuleVersion {
            recurring_entry_id: entry.id,
            definition_sha256: &snap.definition_sha256,
            snapshot: &snap.snapshot,
            evidence: &empty_evidence,
            source: cx.spec.name,
            created_by: actor_person_id(cx.actor),
        },
        cx.now,
    )
    .await?;
    Ok((version, snap))
}

fn serialize_list_item(item: RecurringListItem) -> Value {
    let e = item.entry;
    json!({
        "id": e.id,
        "name": e.name,
        "memo": e.memo,
        "status": e.status,
        "frequency": e.frequency,
        "posting_day": e.posting_day,
        "start_date": e.start_date,
        "end_date": e.end_date,
        "entry_type": e.entry_type,
        "schedule_horizon_months": e.schedule_horizon_months,
        "source": e.source,
        "auto_post": e.auto_post,
        "rule_version": item.current_version.as_ref().map(|v| v.version_number),
        "rule_version_id": item.current_version.as_ref().map(|v| v.id),
        "definition_sha256": item.current_version.as_ref().map(|v| v.definition_sha256.as_str()),
        "next_due_date": item.next_due_date,
        "total_debits": item.total_debits,
        "total_credits": item.total_credits,
        "line_count": item.line_count,
        "created_by": e.created_by,
        "created_at": e.created_at,
        "updated_at": e.updated_at,
    })
}

async fn serialize_detail(cx: &mut Cx<'_>, e: RecurringEntryRow) -> Result<Value, CommandError> {
    let lines = store::list_lines(&mut cx.tx, e.id).await?;
    let scheduled = store::list_scheduled(
        &mut cx.tx,
        ScheduledFilter {
            recurring_entry_id: Some(e.id),
            status: None,
            due_as_of: None,
        },
    )
    .await?;
    let versions = store::list_rule_versions(&mut cx.tx, e.id).await?;

    let mut total_debits = Cents::ZERO;
    let mut total_credits = Cents::ZERO;
    for l in &lines {
        match l.side {
            Side::Debit => total_debits += l.amount,
            Side::Credit => total_credits += l.amount,
        }
    }

    let next_due_date = scheduled
        .iter()
        .find(|s| s.status == ScheduledStatus::Pending)
        .map(|s| s.scheduled_date);

    let current_version = e
        .current_rule_version_id
        .and_then(|vid| versions.iter().find(|v| v.id == vid))
        .or_else(|| versions.first());

    let version_summaries: Vec<RuleVersionSummary> = versions.iter().map(RuleVersionSummary::from).collect();

    Ok(json!({
        "id": e.id,
        "name": e.name,
        "memo": e.memo,
        "status": e.status,
        "frequency": e.frequency,
        "posting_day": e.posting_day,
        "start_date": e.start_date,
        "end_date": e.end_date,
        "entry_type": e.entry_type,
        "schedule_horizon_months": e.schedule_horizon_months,
        "source": e.source,
        "auto_post": e.auto_post,
        "rule_version": current_version.map(|v| v.version_number),
        "rule_version_id": current_version.map(|v| v.id),
        "definition_sha256": current_version.map(|v| v.definition_sha256.as_str()),
        "next_due_date": next_due_date,
        "total_debits": total_debits,
        "total_credits": total_credits,
        "line_count": lines.len(),
        "lines": lines,
        "scheduled_entries": scheduled,
        "rule_versions": version_summaries,
        "created_by": e.created_by,
        "created_at": e.created_at,
        "updated_at": e.updated_at,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListInput {
    status: Option<RecurringStatus>,
}

async fn list(cx: &mut Cx<'_>, input: ListInput) -> Result<Value, CommandError> {
    let items = store::list(&mut cx.tx, input.status).await?;
    let serialized: Vec<Value> = items.into_iter().map(serialize_list_item).collect();
    Ok(json!({ "recurring_entries": serialized }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct IdInput {
    id: Uuid,
}

async fn get(cx: &mut Cx<'_>, input: IdInput) -> Result<Value, CommandError> {
    let entry = store::get(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("recurring_entry"))?;
    let detail = serialize_detail(cx, entry).await?;
    Ok(json!({ "recurring_entry": detail }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListScheduledInput {
    recurring_entry_id: Option<Uuid>,
    status: Option<ScheduledStatus>,
    due_as_of: Option<NaiveDate>,
}

async fn list_scheduled(cx: &mut Cx<'_>, input: ListScheduledInput) -> Result<Value, CommandError> {
    let rows = store::list_scheduled(
        &mut cx.tx,
        ScheduledFilter {
            recurring_entry_id: input.recurring_entry_id,
            status: input.status,
            due_as_of: input.due_as_of,
        },
    )
    .await?;
    Ok(json!({ "scheduled_entries": rows }))
}

async fn versions(cx: &mut Cx<'_>, input: IdInput) -> Result<Value, CommandError> {
    store::get(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("recurring_entry"))?;
    let rows = store::list_rule_versions(&mut cx.tx, input.id).await?;
    Ok(json!({ "rule_versions": rows }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LineInput {
    account_id: Uuid,
    side: Side,
    amount: Cents,
    memo: Option<String>,
    contact_id: Option<Uuid>,
    position: Option<i32>,
}

fn prepare_lines(inputs: &[LineInput]) -> Vec<RecurringLine> {
    inputs
        .iter()
        .enumerate()
        .map(|(idx, l)| RecurringLine {
            account_id: l.account_id,
            side: l.side,
            amount: l.amount,
            memo: normalize_memo(l.memo.as_deref()),
            contact_id: l.contact_id,
            position: l.position.unwrap_or((idx as i32) + 1),
        })
        .collect()
}

fn parse_posting_day(raw: Option<i32>) -> Result<u8, CommandError> {
    match raw {
        None => Ok(DEFAULT_POSTING_DAY),
        Some(d) => u8::try_from(d)
            .ok()
            .filter(|v| (domain::MIN_POSTING_DAY..=domain::MAX_POSTING_DAY).contains(v))
            .ok_or_else(|| recurring_err(RecurringError::InvalidPostingDay { day: d })),
    }
}

fn parse_horizon_months(raw: Option<i32>) -> Result<u16, CommandError> {
    match raw {
        None => Ok(DEFAULT_HORIZON_MONTHS),
        Some(m) => u16::try_from(m)
            .ok()
            .filter(|v| (domain::MIN_HORIZON_MONTHS..=domain::MAX_HORIZON_MONTHS).contains(v))
            .ok_or_else(|| recurring_err(RecurringError::InvalidHorizonMonths { months: m })),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateInput {
    name: String,
    memo: Option<String>,
    frequency: Frequency,
    posting_day: Option<i32>,
    start_date: NaiveDate,
    end_date: Option<NaiveDate>,
    entry_type: Option<ManualEntryType>,
    schedule_horizon_months: Option<i32>,
    source: Option<RecurringSource>,
    #[serde(default)]
    auto_post: bool,
    lines: Vec<LineInput>,
}

async fn create(cx: &mut Cx<'_>, input: CreateInput) -> Result<Value, CommandError> {
    let name = input.name.trim().to_owned();
    let memo = normalize_memo(input.memo.as_deref());
    let posting_day = parse_posting_day(input.posting_day)?;
    let schedule_horizon_months = parse_horizon_months(input.schedule_horizon_months)?;
    let entry_type = input.entry_type.unwrap_or_default();
    let source = input.source.unwrap_or_default();
    let lines = prepare_lines(&input.lines);

    let def = RecurringDefinition {
        name: name.clone(),
        memo: memo.clone(),
        frequency: input.frequency,
        posting_day,
        start_date: input.start_date,
        end_date: input.end_date,
        entry_type,
        schedule_horizon_months,
        source,
        auto_post: input.auto_post,
        lines,
    };

    let totals = domain::validate_definition(&def).map_err(recurring_err)?;
    validate_line_accounts(cx, &def.lines).await?;
    contact::ensure_active_contacts(cx, def.lines.iter().filter_map(|l| l.contact_id)).await?;

    let store_lines: Vec<NewRecurringLine<'_>> = def
        .lines
        .iter()
        .map(|l| NewRecurringLine {
            account_id: l.account_id,
            side: l.side,
            amount: l.amount,
            memo: l.memo.as_deref(),
            contact_id: l.contact_id,
            position: l.position,
        })
        .collect();

    let created = store::create(
        &mut cx.tx,
        cx.company_id,
        NewRecurringEntry {
            name: &def.name,
            memo: def.memo.as_deref(),
            frequency: def.frequency,
            posting_day: def.posting_day,
            start_date: def.start_date,
            end_date: def.end_date,
            entry_type: def.entry_type,
            schedule_horizon_months: def.schedule_horizon_months,
            source: def.source,
            auto_post: def.auto_post,
            created_by: actor_person_id(cx.actor),
        },
        &store_lines,
        cx.now,
    )
    .await?;

    let saved_lines = store::list_lines(&mut cx.tx, created.id).await?;
    let (version, _) = capture_version_for_rows(cx, &created, &saved_lines).await?;

    let dates = domain::generate_schedule_dates(def.schedule_spec(), cx.now.date_naive()).map_err(recurring_err)?;
    let sync = store::sync_schedule(&mut cx.tx, cx.company_id, created.id, version.id, &dates, false, cx.now).await?;

    let refreshed = store::get(&mut cx.tx, created.id)
        .await?
        .ok_or(CommandError::NotFound("recurring_entry"))?;

    cx.emit(
        "recurring.created",
        Some(refreshed.id),
        json!({
            "recurring_entry_id": refreshed.id,
            "name": refreshed.name,
            "frequency": refreshed.frequency,
            "posting_day": refreshed.posting_day,
            "start_date": refreshed.start_date,
            "end_date": refreshed.end_date,
            "entry_type": refreshed.entry_type,
            "source": refreshed.source,
            "auto_post": refreshed.auto_post,
            "total_debits": totals.debits,
            "total_credits": totals.credits,
            "line_count": saved_lines.len(),
            "rule_version_id": version.id,
            "rule_version": version.version_number,
            "rule_definition_sha256": version.definition_sha256,
            "generated_count": sync.generated_count,
        }),
    )
    .await?;

    let detail = serialize_detail(cx, refreshed).await?;
    Ok(json!({
        "recurring_entry": detail,
        "generated_count": sync.generated_count,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateInput {
    id: Uuid,
    name: Option<String>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    memo: Option<Option<String>>,
    frequency: Option<Frequency>,
    posting_day: Option<i32>,
    start_date: Option<NaiveDate>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    end_date: Option<Option<NaiveDate>>,
    entry_type: Option<ManualEntryType>,
    schedule_horizon_months: Option<i32>,
    source: Option<RecurringSource>,
    auto_post: Option<bool>,
    lines: Option<Vec<LineInput>>,
}

async fn update(cx: &mut Cx<'_>, input: UpdateInput) -> Result<Value, CommandError> {
    let before = store::get_for_update(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("recurring_entry"))?;
    domain::validate_can_edit(before.status).map_err(recurring_err)?;

    let existing_lines = store::list_lines(&mut cx.tx, before.id).await?;

    let name = match input.name {
        Some(raw) => raw.trim().to_owned(),
        None => before.name.clone(),
    };
    let memo = match input.memo {
        Some(raw) => normalize_memo(raw.as_deref()),
        None => before.memo.clone(),
    };
    let frequency = input.frequency.unwrap_or(before.frequency);
    let posting_day = match input.posting_day {
        Some(d) => parse_posting_day(Some(d))?,
        None => before.posting_day,
    };
    let start_date = input.start_date.unwrap_or(before.start_date);
    let end_date = match input.end_date {
        Some(ed) => ed,
        None => before.end_date,
    };
    let entry_type = input.entry_type.unwrap_or(before.entry_type);
    let schedule_horizon_months = match input.schedule_horizon_months {
        Some(m) => parse_horizon_months(Some(m))?,
        None => before.schedule_horizon_months,
    };
    let source = input.source.unwrap_or(before.source);
    let auto_post = input.auto_post.unwrap_or(before.auto_post);

    let (next_lines, lines_changed) = match &input.lines {
        Some(raw_lines) => {
            let prepared = prepare_lines(raw_lines);
            let same = existing_lines.len() == prepared.len()
                && existing_lines.iter().zip(prepared.iter()).all(|(ex, l)| {
                    ex.account_id == l.account_id
                        && ex.side == l.side
                        && ex.amount == l.amount
                        && ex.memo == l.memo
                        && ex.contact_id == l.contact_id
                        && ex.position == l.position
                });
            (prepared, !same)
        }
        None => {
            let kept: Vec<RecurringLine> = existing_lines
                .iter()
                .map(|l| RecurringLine {
                    account_id: l.account_id,
                    side: l.side,
                    amount: l.amount,
                    memo: l.memo.clone(),
                    contact_id: l.contact_id,
                    position: l.position,
                })
                .collect();
            (kept, false)
        }
    };

    let def = RecurringDefinition {
        name: name.clone(),
        memo: memo.clone(),
        frequency,
        posting_day,
        start_date,
        end_date,
        entry_type,
        schedule_horizon_months,
        source,
        auto_post,
        lines: next_lines,
    };

    let totals = domain::validate_definition(&def).map_err(recurring_err)?;
    validate_line_accounts(cx, &def.lines).await?;
    if lines_changed {
        contact::ensure_active_contacts(cx, def.lines.iter().filter_map(|l| l.contact_id)).await?;
    }

    let mut changes = Map::new();
    record_change(&mut changes, "name", &before.name, &name);
    record_change(&mut changes, "memo", &before.memo, &memo);
    record_change(&mut changes, "frequency", &before.frequency, &frequency);
    record_change(&mut changes, "posting_day", &before.posting_day, &posting_day);
    record_change(&mut changes, "start_date", &before.start_date, &start_date);
    record_change(&mut changes, "end_date", &before.end_date, &end_date);
    record_change(&mut changes, "entry_type", &before.entry_type, &entry_type);
    record_change(
        &mut changes,
        "schedule_horizon_months",
        &before.schedule_horizon_months,
        &schedule_horizon_months,
    );
    record_change(&mut changes, "source", &before.source, &source);
    record_change(&mut changes, "auto_post", &before.auto_post, &auto_post);
    if lines_changed {
        changes.insert(
            "lines".into(),
            json!({
                "line_count": def.lines.len(),
                "total_debits": totals.debits,
                "total_credits": totals.credits,
            }),
        );
    }

    if changes.is_empty() {
        return Err(CommandError::NoChange("recurring.update"));
    }

    let schedule_changed = before.frequency != frequency
        || before.posting_day != posting_day
        || before.start_date != start_date
        || before.end_date != end_date
        || before.schedule_horizon_months != schedule_horizon_months;

    let replace_lines: Option<Vec<NewRecurringLine<'_>>> = if lines_changed {
        Some(
            def.lines
                .iter()
                .map(|l| NewRecurringLine {
                    account_id: l.account_id,
                    side: l.side,
                    amount: l.amount,
                    memo: l.memo.as_deref(),
                    contact_id: l.contact_id,
                    position: l.position,
                })
                .collect(),
        )
    } else {
        None
    };

    let updated = store::update(
        &mut cx.tx,
        cx.company_id,
        before.id,
        UpdateRecurringEntry {
            name: &def.name,
            memo: def.memo.as_deref(),
            frequency: def.frequency,
            posting_day: def.posting_day,
            start_date: def.start_date,
            end_date: def.end_date,
            entry_type: def.entry_type,
            schedule_horizon_months: def.schedule_horizon_months,
            source: def.source,
            auto_post: def.auto_post,
        },
        replace_lines.as_deref(),
        cx.now,
    )
    .await?
    .ok_or(CommandError::NotFound("recurring_entry"))?;

    let saved_lines = store::list_lines(&mut cx.tx, updated.id).await?;
    let (version, _) = capture_version_for_rows(cx, &updated, &saved_lines).await?;

    let (generated_count, removed_count, repointed_count) = if schedule_changed {
        let dates = domain::generate_schedule_dates(def.schedule_spec(), cx.now.date_naive()).map_err(recurring_err)?;
        let sync =
            store::sync_schedule(&mut cx.tx, cx.company_id, updated.id, version.id, &dates, true, cx.now).await?;
        (sync.generated_count, sync.removed_count, sync.repointed_count)
    } else {
        let repointed = store::repoint_pending_to_version(&mut cx.tx, updated.id, version.id, cx.now).await?;
        (0, 0, repointed)
    };

    let refreshed = store::get(&mut cx.tx, updated.id)
        .await?
        .ok_or(CommandError::NotFound("recurring_entry"))?;

    cx.emit(
        "recurring.updated",
        Some(refreshed.id),
        json!({
            "recurring_entry_id": refreshed.id,
            "changes": changes,
            "rule_version_id": version.id,
            "rule_version": version.version_number,
            "rule_definition_sha256": version.definition_sha256,
            "generated_count": generated_count,
            "removed_count": removed_count,
            "repointed_count": repointed_count,
        }),
    )
    .await?;

    let detail = serialize_detail(cx, refreshed).await?;
    Ok(json!({
        "recurring_entry": detail,
        "generated_count": generated_count,
        "removed_count": removed_count,
        "repointed_count": repointed_count,
    }))
}

async fn generate_schedule(cx: &mut Cx<'_>, input: IdInput) -> Result<Value, CommandError> {
    let entry = store::get_for_update(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("recurring_entry"))?;
    domain::validate_can_generate_schedule(entry.status).map_err(recurring_err)?;

    let lines = store::list_lines(&mut cx.tx, entry.id).await?;
    let def = definition_from_rows(&entry, &lines);
    let (version, _) = capture_version_for_rows(cx, &entry, &lines).await?;

    let dates = domain::generate_schedule_dates(def.schedule_spec(), cx.now.date_naive()).map_err(recurring_err)?;
    let sync = store::sync_schedule(&mut cx.tx, cx.company_id, entry.id, version.id, &dates, false, cx.now).await?;
    let extra_repointed = store::repoint_pending_to_version(&mut cx.tx, entry.id, version.id, cx.now).await?;
    let total_repointed = sync.repointed_count + extra_repointed;

    if sync.generated_count == 0 && total_repointed == 0 {
        return Err(CommandError::NoChange("recurring.generate_schedule"));
    }

    let refreshed = store::get(&mut cx.tx, entry.id)
        .await?
        .ok_or(CommandError::NotFound("recurring_entry"))?;

    cx.emit(
        "recurring.schedule_generated",
        Some(refreshed.id),
        json!({
            "recurring_entry_id": refreshed.id,
            "generated_count": sync.generated_count,
            "repointed_count": total_repointed,
            "rule_version_id": version.id,
            "rule_version": version.version_number,
            "rule_definition_sha256": version.definition_sha256,
        }),
    )
    .await?;

    let detail = serialize_detail(cx, refreshed).await?;
    Ok(json!({
        "recurring_entry": detail,
        "generated_count": sync.generated_count,
        "repointed_count": total_repointed,
    }))
}

async fn pause(cx: &mut Cx<'_>, input: IdInput) -> Result<Value, CommandError> {
    let before = store::get_for_update(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("recurring_entry"))?;
    domain::validate_can_pause(before.status).map_err(recurring_err)?;

    let updated = store::set_status(&mut cx.tx, before.id, RecurringStatus::Paused, cx.now)
        .await?
        .ok_or(CommandError::NotFound("recurring_entry"))?;
    let lines = store::list_lines(&mut cx.tx, updated.id).await?;
    let (version, _) = capture_version_for_rows(cx, &updated, &lines).await?;

    let refreshed = store::get(&mut cx.tx, updated.id)
        .await?
        .ok_or(CommandError::NotFound("recurring_entry"))?;

    cx.emit(
        "recurring.paused",
        Some(refreshed.id),
        json!({
            "recurring_entry_id": refreshed.id,
            "rule_version_id": version.id,
            "rule_version": version.version_number,
            "rule_definition_sha256": version.definition_sha256,
        }),
    )
    .await?;

    let detail = serialize_detail(cx, refreshed).await?;
    Ok(json!({ "recurring_entry": detail }))
}

async fn resume(cx: &mut Cx<'_>, input: IdInput) -> Result<Value, CommandError> {
    let before = store::get_for_update(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("recurring_entry"))?;
    domain::validate_can_resume(before.status).map_err(recurring_err)?;

    let updated = store::set_status(&mut cx.tx, before.id, RecurringStatus::Active, cx.now)
        .await?
        .ok_or(CommandError::NotFound("recurring_entry"))?;
    let lines = store::list_lines(&mut cx.tx, updated.id).await?;
    let (version, _) = capture_version_for_rows(cx, &updated, &lines).await?;
    store::repoint_pending_to_version(&mut cx.tx, updated.id, version.id, cx.now).await?;

    let refreshed = store::get(&mut cx.tx, updated.id)
        .await?
        .ok_or(CommandError::NotFound("recurring_entry"))?;

    cx.emit(
        "recurring.resumed",
        Some(refreshed.id),
        json!({
            "recurring_entry_id": refreshed.id,
            "rule_version_id": version.id,
            "rule_version": version.version_number,
            "rule_definition_sha256": version.definition_sha256,
        }),
    )
    .await?;

    let detail = serialize_detail(cx, refreshed).await?;
    Ok(json!({ "recurring_entry": detail }))
}

async fn terminate(cx: &mut Cx<'_>, input: IdInput) -> Result<Value, CommandError> {
    let before = store::get_for_update(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("recurring_entry"))?;
    domain::validate_can_terminate(before.status).map_err(recurring_err)?;

    let updated = store::set_status(&mut cx.tx, before.id, RecurringStatus::Terminated, cx.now)
        .await?
        .ok_or(CommandError::NotFound("recurring_entry"))?;
    let lines = store::list_lines(&mut cx.tx, updated.id).await?;
    let (version, _) = capture_version_for_rows(cx, &updated, &lines).await?;

    let refreshed = store::get(&mut cx.tx, updated.id)
        .await?
        .ok_or(CommandError::NotFound("recurring_entry"))?;

    cx.emit(
        "recurring.terminated",
        Some(refreshed.id),
        json!({
            "recurring_entry_id": refreshed.id,
            "rule_version_id": version.id,
            "rule_version": version.version_number,
            "rule_definition_sha256": version.definition_sha256,
        }),
    )
    .await?;

    let detail = serialize_detail(cx, refreshed).await?;
    Ok(json!({ "recurring_entry": detail }))
}

struct PostedScheduledOutcome {
    scheduled_entry: ScheduledEntryRow,
    journal_entry: JournalEntryRow,
    recurring_entry: RecurringEntryRow,
    rule_version: RuleVersionRow,
    auto_created_period: Option<Period>,
    totals: EntryTotals,
}

/// Runs all database writes for posting a single scheduled entry without
/// emitting any events, so `recurring.post_due` can wrap each call in a
/// Postgres savepoint and emit events only after the savepoint commits.
async fn post_scheduled_db(cx: &mut Cx<'_>, scheduled_entry_id: Uuid) -> Result<PostedScheduledOutcome, CommandError> {
    let se = store::get_scheduled_for_update(&mut cx.tx, scheduled_entry_id)
        .await?
        .ok_or(CommandError::NotFound("scheduled_entry"))?;

    let recurring = store::get_for_update(&mut cx.tx, se.recurring_entry_id)
        .await?
        .ok_or(CommandError::NotFound("recurring_entry"))?;

    domain::validate_can_post_scheduled(recurring.status, se.status).map_err(recurring_err)?;

    let template_lines = store::list_lines(&mut cx.tx, recurring.id).await?;
    let def = definition_from_rows(&recurring, &template_lines);
    domain::validate_definition(&def).map_err(recurring_err)?;

    let (rule_version, _) = capture_version_for_rows(cx, &recurring, &template_lines).await?;

    let ensured = periods::ensure_open_period_for(&mut cx.tx, cx.company_id, se.scheduled_date, cx.now)
        .await
        .map_err(map_period_err)?;
    let auto_created_period = ensured.created.then(|| ensured.period.clone());
    let period = periods::get_for_update(&mut cx.tx, ensured.period.id)
        .await?
        .ok_or_else(|| CommandError::refused("period_not_found", "period not found"))?;

    let entry_memo = domain::posting_memo(&recurring.name, recurring.memo.as_deref());
    let entry_contact_id = domain::derive_entry_contact_id(&def.lines);

    let store_lines: Vec<NewJournalLine<'_>> = template_lines
        .iter()
        .map(|l| NewJournalLine {
            account_id: l.account_id,
            side: l.side,
            amount: l.amount,
            memo: l.memo.as_deref(),
            contact_id: l.contact_id,
            position: l.position,
        })
        .collect();

    let draft = journal::create(
        &mut cx.tx,
        cx.company_id,
        NewJournalEntry {
            period_id: period.id,
            entry_date: se.scheduled_date,
            memo: Some(&entry_memo),
            entry_type: EntryType::from(recurring.entry_type),
            source: EntrySource::Rule,
            kind: EntryKind::Normal,
            contact_id: entry_contact_id,
            csv_upload_id: None,
            created_by: actor_person_id(cx.actor),
        },
        &store_lines,
        cx.now,
    )
    .await?;

    // Post through the exact same validation path as `journal.post`.
    let (posted_je, totals) = journal_cmd::validate_and_post_draft(cx, &draft, &period).await?;

    let posted_se = store::mark_scheduled_posted(&mut cx.tx, se.id, posted_je.id, rule_version.id, cx.now)
        .await?
        .ok_or_else(|| {
            recurring_err(RecurringError::ScheduledNotPending {
                status: ScheduledStatus::Posted,
            })
        })?;

    Ok(PostedScheduledOutcome {
        scheduled_entry: posted_se,
        journal_entry: posted_je,
        recurring_entry: recurring,
        rule_version,
        auto_created_period,
        totals,
    })
}

async fn emit_posted_events(cx: &mut Cx<'_>, outcome: &PostedScheduledOutcome) -> Result<(), CommandError> {
    if let Some(period) = &outcome.auto_created_period {
        cx.emit(
            "period.created",
            Some(period.id),
            json!({
                "name": period.name,
                "start_date": period.start_date,
                "end_date": period.end_date,
                "auto_created": true,
            }),
        )
        .await?;
    }

    cx.emit(
        "journal.posted",
        Some(outcome.journal_entry.id),
        json!({
            "journal_entry_id": outcome.journal_entry.id,
            "period_id": outcome.journal_entry.period_id,
            "entry_date": outcome.journal_entry.entry_date,
            "memo": outcome.journal_entry.memo,
            "entry_type": outcome.journal_entry.entry_type,
            "source": outcome.journal_entry.source,
            "kind": outcome.journal_entry.kind,
            "scheduled_entry_id": outcome.scheduled_entry.id,
            "recurring_entry_id": outcome.recurring_entry.id,
            "rule_version_id": outcome.rule_version.id,
            "rule_version": outcome.rule_version.version_number,
            "rule_definition_sha256": outcome.rule_version.definition_sha256,
            "total_debits": outcome.totals.debits,
            "total_credits": outcome.totals.credits,
        }),
    )
    .await?;

    cx.emit(
        "recurring.entry_posted",
        Some(outcome.scheduled_entry.id),
        json!({
            "scheduled_entry_id": outcome.scheduled_entry.id,
            "journal_entry_id": outcome.journal_entry.id,
            "recurring_entry_id": outcome.recurring_entry.id,
            "rule_version_id": outcome.rule_version.id,
            "rule_version": outcome.rule_version.version_number,
            "rule_definition_sha256": outcome.rule_version.definition_sha256,
            "recurring_entry_name": outcome.recurring_entry.name,
            "scheduled_date": outcome.scheduled_entry.scheduled_date,
            "period_id": outcome.journal_entry.period_id,
            "total_debits": outcome.totals.debits,
            "total_credits": outcome.totals.credits,
        }),
    )
    .await?;

    Ok(())
}

async fn post_scheduled(cx: &mut Cx<'_>, input: IdInput) -> Result<Value, CommandError> {
    let outcome = post_scheduled_db(cx, input.id).await?;
    emit_posted_events(cx, &outcome).await?;

    let je_detail = journal_cmd::serialize_detail(cx, outcome.journal_entry).await?;
    let version_summary = RuleVersionSummary::from(&outcome.rule_version);
    Ok(json!({
        "scheduled_entry": outcome.scheduled_entry,
        "journal_entry": je_detail,
        "rule_version": version_summary,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PostDueInput {}

#[derive(Serialize)]
struct PostDueError {
    scheduled_entry_id: Uuid,
    code: &'static str,
    message: String,
}

async fn post_due(cx: &mut Cx<'_>, _input: PostDueInput) -> Result<Value, CommandError> {
    let today = cx.now.date_naive();
    let due_ids = store::list_due_pending_ids(&mut cx.tx, today).await?;

    if due_ids.is_empty() {
        return Err(CommandError::NoChange("recurring.post_due"));
    }

    let mut posted: Vec<Uuid> = Vec::new();
    let mut journal_entry_ids: Vec<Uuid> = Vec::new();
    let mut errors: Vec<PostDueError> = Vec::new();

    for se_id in due_ids {
        sqlx::query("SAVEPOINT recurring_post_item")
            .execute(&mut *cx.tx)
            .await?;

        match post_scheduled_db(cx, se_id).await {
            Ok(outcome) => {
                sqlx::query("RELEASE SAVEPOINT recurring_post_item")
                    .execute(&mut *cx.tx)
                    .await?;
                emit_posted_events(cx, &outcome).await?;
                posted.push(outcome.scheduled_entry.id);
                journal_entry_ids.push(outcome.journal_entry.id);
            }
            Err(CommandError::Internal(err)) => {
                let _ = sqlx::query("ROLLBACK TO SAVEPOINT recurring_post_item")
                    .execute(&mut *cx.tx)
                    .await;
                let _ = sqlx::query("RELEASE SAVEPOINT recurring_post_item")
                    .execute(&mut *cx.tx)
                    .await;
                return Err(CommandError::Internal(err));
            }
            Err(rule_err) => {
                sqlx::query("ROLLBACK TO SAVEPOINT recurring_post_item")
                    .execute(&mut *cx.tx)
                    .await?;
                sqlx::query("RELEASE SAVEPOINT recurring_post_item")
                    .execute(&mut *cx.tx)
                    .await?;
                errors.push(PostDueError {
                    scheduled_entry_id: se_id,
                    code: rule_err.code(),
                    message: rule_err.to_string(),
                });
            }
        }
    }

    if posted.is_empty() && !errors.is_empty() {
        cx.emit(
            "recurring.post_due_failed",
            Some(cx.company_id),
            json!({
                "as_of": today,
                "error_count": errors.len(),
                "errors": errors,
            }),
        )
        .await?;
    }

    Ok(json!({
        "posted": posted,
        "journal_entry_ids": journal_entry_ids,
        "errors": errors,
    }))
}

async fn skip(cx: &mut Cx<'_>, input: IdInput) -> Result<Value, CommandError> {
    let before = store::get_scheduled_for_update(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("scheduled_entry"))?;
    domain::validate_can_skip(before.status).map_err(recurring_err)?;

    let updated = store::mark_scheduled_skipped(&mut cx.tx, before.id, cx.now)
        .await?
        .ok_or_else(|| {
            recurring_err(RecurringError::ScheduledNotPending {
                status: ScheduledStatus::Skipped,
            })
        })?;

    cx.emit(
        "recurring.entry_skipped",
        Some(updated.id),
        json!({
            "scheduled_entry_id": updated.id,
            "recurring_entry_id": updated.recurring_entry_id,
            "scheduled_date": updated.scheduled_date,
        }),
    )
    .await?;

    Ok(json!({ "scheduled_entry": updated }))
}

fn caller_identity(actor: &Actor) -> (ActorKind, Option<Uuid>) {
    match actor {
        Actor::Person { person_id } => (ActorKind::Person, Some(*person_id)),
        Actor::Agent { key_id, .. } => (ActorKind::Agent, Some(*key_id)),
        Actor::System => (ActorKind::System, None),
    }
}

async fn post_due_auto(cx: &mut Cx<'_>, _input: PostDueInput) -> Result<Value, CommandError> {
    let (triggered_by_kind, triggered_by_id) = caller_identity(cx.actor);
    let prev_actor = cx.actor;
    let prev_role = cx.role;
    let prev_decision = cx.mutation_decision_id;

    cx.actor = &SYSTEM_ACTOR;
    cx.role = None;
    cx.mutation_decision_id = None;

    let res = post_due_auto_as_system(cx, triggered_by_kind, triggered_by_id).await;

    cx.actor = prev_actor;
    cx.role = prev_role;
    cx.mutation_decision_id = prev_decision;

    res
}

async fn post_due_auto_as_system(
    cx: &mut Cx<'_>,
    triggered_by_kind: ActorKind,
    triggered_by_id: Option<Uuid>,
) -> Result<Value, CommandError> {
    let today = cx.now.date_naive();
    let company_settings = settings::get_or_default(&mut cx.tx, cx.company_id).await?;

    if !company_settings.recurring_auto_post_enabled {
        cx.emit(
            "recurring.auto_post_completed",
            Some(cx.company_id),
            json!({
                "as_of": today,
                "skipped": true,
                "skip_reason": "recurring_auto_post_disabled",
                "triggered_by_kind": triggered_by_kind,
                "triggered_by_id": triggered_by_id,
                "posted_count": 0,
                "error_count": 0,
                "posted": [],
                "journal_entry_ids": [],
                "errors": [],
            }),
        )
        .await?;

        return Ok(json!({
            "as_of": today,
            "skipped": true,
            "skip_reason": "recurring_auto_post_disabled",
            "posted": [],
            "journal_entry_ids": [],
            "posted_count": 0,
            "errors": [],
            "error_count": 0,
        }));
    }

    let due_ids = store::list_due_pending_auto_post_ids(&mut cx.tx, today).await?;

    let mut posted: Vec<Uuid> = Vec::new();
    let mut journal_entry_ids: Vec<Uuid> = Vec::new();
    let mut errors: Vec<PostDueError> = Vec::new();

    for se_id in due_ids {
        sqlx::query("SAVEPOINT recurring_auto_post_item")
            .execute(&mut *cx.tx)
            .await?;

        match post_scheduled_db(cx, se_id).await {
            Ok(outcome) => {
                sqlx::query("RELEASE SAVEPOINT recurring_auto_post_item")
                    .execute(&mut *cx.tx)
                    .await?;
                emit_posted_events(cx, &outcome).await?;
                posted.push(outcome.scheduled_entry.id);
                journal_entry_ids.push(outcome.journal_entry.id);
            }
            Err(CommandError::Internal(err)) => {
                let _ = sqlx::query("ROLLBACK TO SAVEPOINT recurring_auto_post_item")
                    .execute(&mut *cx.tx)
                    .await;
                let _ = sqlx::query("RELEASE SAVEPOINT recurring_auto_post_item")
                    .execute(&mut *cx.tx)
                    .await;
                return Err(CommandError::Internal(err));
            }
            Err(rule_err) => {
                sqlx::query("ROLLBACK TO SAVEPOINT recurring_auto_post_item")
                    .execute(&mut *cx.tx)
                    .await?;
                sqlx::query("RELEASE SAVEPOINT recurring_auto_post_item")
                    .execute(&mut *cx.tx)
                    .await?;
                errors.push(PostDueError {
                    scheduled_entry_id: se_id,
                    code: rule_err.code(),
                    message: rule_err.to_string(),
                });
            }
        }
    }

    cx.emit(
        "recurring.auto_post_completed",
        Some(cx.company_id),
        json!({
            "as_of": today,
            "skipped": false,
            "skip_reason": Value::Null,
            "triggered_by_kind": triggered_by_kind,
            "triggered_by_id": triggered_by_id,
            "posted_count": posted.len(),
            "error_count": errors.len(),
            "posted": posted,
            "journal_entry_ids": journal_entry_ids,
            "errors": errors,
        }),
    )
    .await?;

    Ok(json!({
        "as_of": today,
        "skipped": false,
        "skip_reason": Value::Null,
        "posted": posted,
        "journal_entry_ids": journal_entry_ids,
        "posted_count": posted.len(),
        "errors": errors,
        "error_count": errors.len(),
    }))
}
