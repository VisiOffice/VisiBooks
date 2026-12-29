use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use chrono::NaiveDate;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::attachment::RecordType;
use visibooks_domain::closing_entry;
use visibooks_domain::ledger::{
    self, AdjustmentEligibilityInput, AdjustmentIneligibleReason, EntryKind, EntrySource, EntryStatus, EntryTotals,
    EntryType, JOURNAL_LIST_DEFAULT_LIMIT, JOURNAL_LIST_MAX_LIMIT, JournalEntry, JournalLine, JournalListCursor,
    LedgerError, ManualEntryType, PeriodWindow, PostingContext, Side, TrialBalance, TrialBalanceAccount,
};
use visibooks_domain::permissions::{self, Permission, Role};
use visibooks_domain::segment::{self as domain_segment, LineSegmentAssignment, SegmentCheckLine, SegmentError};
use visibooks_store::access;
use visibooks_store::accounts::{self, Account};
use visibooks_store::attachments;
use visibooks_store::csv_uploads;
use visibooks_store::journal::{
    self, AccountSummary, JournalEntryListItem, JournalEntryRow, JournalLineRow, ListFilter, NewAdjustmentDraft,
    NewClosingMetadata, NewJournalEntry, NewJournalLine, NewReversalEntry, UpdateJournalEntry,
};
use visibooks_store::periods::{self, Period, PeriodError};
use visibooks_store::reports;
use visibooks_store::segments::{self, LineSegmentRow};
use visibooks_store::settings;

use super::{CommandError, Cx, contact, parse};
use crate::Actor;

const MAX_RELATED_EVENTS: i64 = 50;

pub async fn run(cx: &mut Cx<'_>, name: &str, input: Value) -> Result<Value, CommandError> {
    match name {
        "journal.list" => list(cx, parse(input)?).await,
        "journal.get" => get(cx, parse(input)?).await,
        "journal.create" => create(cx, parse(input)?).await,
        "journal.update" => update(cx, parse(input)?).await,
        "journal.delete" => delete(cx, parse(input)?).await,
        "journal.post" => post(cx, parse(input)?).await,
        "journal.duplicate" => duplicate(cx, parse(input)?).await,
        "journal.set_contact" => set_contact(cx, parse(input)?).await,
        "journal.reverse" => reverse(cx, parse(input)?).await,
        "journal.void_reverse" => void_reverse(cx, parse(input)?).await,
        "journal.create_adjustment" => create_adjustment(cx, parse(input)?).await,
        _ => Err(CommandError::Unknown(name.to_owned())),
    }
}

fn ledger_err(e: LedgerError) -> CommandError {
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

/// Distinguishes an omitted JSON field (`None`) from an explicit `null`
/// (`Some(None)`) or value (`Some(Some(v))`).
fn deserialize_patch<'de, T, D>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    T: Deserialize<'de>,
    D: Deserializer<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

fn period_window(p: &Period) -> PeriodWindow {
    PeriodWindow {
        start_date: p.start_date,
        end_date: p.end_date,
        status: p.status.into(),
    }
}

fn actor_person_id(actor: &Actor) -> Option<Uuid> {
    match actor {
        Actor::Person { person_id } => Some(*person_id),
        Actor::Agent { .. } | Actor::System => None,
    }
}

fn actor_digest_tag(actor: &Actor) -> String {
    match actor {
        Actor::Person { person_id } => format!("person:{person_id}"),
        Actor::Agent { key_id, .. } => format!("agent:{key_id}"),
        Actor::System => "system".to_owned(),
    }
}

fn actor_can_prepare(actor: &Actor, role: Option<Role>) -> bool {
    match actor {
        Actor::Person { .. } => role.is_some_and(|r| permissions::role_allows(r, Permission::Prepare)),
        Actor::Agent { scopes, read_only, .. } => !*read_only && permissions::scopes_allow(scopes, Permission::Prepare),
        Actor::System => true,
    }
}

fn ineligible_err(reason: AdjustmentIneligibleReason) -> CommandError {
    CommandError::refused(reason.code(), reason.to_string())
}

async fn check_source_entry_eligibility(
    cx: &mut Cx<'_>,
    source: &JournalEntryRow,
) -> Result<Result<(), AdjustmentIneligibleReason>, CommandError> {
    let line_accounts = journal::list_line_account_info(&mut cx.tx, source.id).await?;
    Ok(ledger::check_adjustment_eligibility(&AdjustmentEligibilityInput {
        status: source.status,
        reversed_by_id: source.reversed_by_id,
        source: source.source,
        kind: source.kind,
        entry_type: source.entry_type,
        reversal_of_id: source.reversal_of_id,
        csv_upload_id: source.csv_upload_id,
        line_accounts: &line_accounts,
    }))
}

fn validate_adjustment_line_accounts(
    lines: &[JournalLine],
    accounts_by_id: &HashMap<Uuid, Account>,
) -> Result<(), CommandError> {
    for line in lines {
        if let Some(acct) = accounts_by_id.get(&line.account_id)
            && ledger::is_adjustment_restricted_account(acct.active, acct.sub_type)
        {
            return Err(CommandError::refused(
                "restricted_account",
                format!(
                    "account {} ({}) is a control or inactive account and cannot be used in a linked journal adjustment",
                    acct.number, acct.name
                ),
            ));
        }
    }
    Ok(())
}

fn normalize_memo(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned)
}

/// Enforces that `entry` is still a draft and, if `expected_edit_version` was
/// supplied, that it matches `entry.edit_version()`.
///
/// Always checks draft status before `expected_edit_version` so concurrent
/// posts return `entry_not_draft` to the losing caller.
fn check_draft_and_version(entry: &JournalEntryRow, expected_edit_version: Option<&str>) -> Result<(), CommandError> {
    let current = entry.edit_version();
    if entry.status != EntryStatus::Draft {
        let mut extra = Map::new();
        extra.insert("current_edit_version".into(), json!(current));
        return Err(CommandError::conflict_with(
            "entry_not_draft",
            format!("entry is not a draft (current status: {})", entry.status.as_str()),
            extra,
        ));
    }
    if let Some(expected) = expected_edit_version
        && expected != current
    {
        let mut extra = Map::new();
        extra.insert("current_edit_version".into(), json!(current));
        return Err(CommandError::conflict_with(
            "edit_conflict",
            format!("this entry changed (current_edit_version: {current}); reload before saving again"),
            extra,
        ));
    }
    Ok(())
}

/// Verifies every referenced `account_id` exists in the company and is active.
async fn validate_line_accounts(
    cx: &mut Cx<'_>,
    lines: &[JournalLine],
) -> Result<HashMap<Uuid, Account>, CommandError> {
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
                    "account {} ({}) is inactive and cannot receive postings",
                    acct.number, acct.name
                ),
            ));
        }
    }
    Ok(by_id)
}

fn segment_err(e: SegmentError) -> CommandError {
    CommandError::refused(e.code(), e.to_string())
}

fn map_segment_write_err(e: segments::WriteError) -> CommandError {
    match e {
        segments::WriteError::DuplicateLineSegmentType => CommandError::refused(
            "duplicate_line_segment_type",
            "journal line already has a segment for this segment type",
        ),
        segments::WriteError::SegmentWrongType => {
            CommandError::refused("segment_wrong_type", "segment must belong to the declared segment type")
        }
        other => CommandError::Internal(anyhow::anyhow!("{other}")),
    }
}

/// Validates structural invariants on draft line segments: each segment exists
/// in this company, belongs to its declared segment type, and each line has at
/// most one segment per segment type.
///
/// For ordinary drafts, closed segments and account-required segments are
/// enforced at post time (when `company_settings.segmentation_enabled` is on)
/// via `check_line_segments`. For linked adjustment drafts
/// (`require_open_segments == true`), closed segments are refused on draft
/// edits as well.
async fn validate_draft_line_segments(
    cx: &mut Cx<'_>,
    lines: &[PreparedLine],
    accounts_by_id: &HashMap<Uuid, Account>,
    require_open_segments: bool,
) -> Result<(), CommandError> {
    let seg_ids: Vec<Uuid> = lines
        .iter()
        .flat_map(|l| l.segments.iter().map(|s| s.segment_id))
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();

    if seg_ids.is_empty() {
        return Ok(());
    }

    let segment_info = segments::get_segments_info_by_ids(&mut cx.tx, &seg_ids).await?;

    for (line_idx, line) in lines.iter().enumerate() {
        let acct_name = accounts_by_id
            .get(&line.account_id)
            .map(|a| Box::<str>::from(a.name.as_str()));
        let mut seen_types = BTreeSet::new();

        for assignment in &line.segments {
            let Some(info) = segment_info.get(&assignment.segment_id) else {
                return Err(segment_err(SegmentError::UnknownSegment {
                    line: line_idx,
                    account_id: line.account_id,
                    account_name: acct_name,
                    segment_type_id: assignment.segment_type_id,
                    segment_id: assignment.segment_id,
                }));
            };

            if info.segment_type_id != assignment.segment_type_id {
                return Err(segment_err(SegmentError::SegmentWrongType {
                    line: line_idx,
                    account_id: line.account_id,
                    account_name: acct_name,
                    segment_id: assignment.segment_id,
                    segment_name: info.name.as_deref().map(Box::from),
                    declared_segment_type_id: assignment.segment_type_id,
                    actual_segment_type_id: info.segment_type_id,
                }));
            }

            if !seen_types.insert(assignment.segment_type_id) {
                return Err(segment_err(SegmentError::DuplicateSegmentType {
                    line: line_idx,
                    account_id: line.account_id,
                    account_name: acct_name,
                    segment_type_id: assignment.segment_type_id,
                    segment_type_name: info.segment_type_name.as_deref().map(Box::from),
                }));
            }

            if require_open_segments && !info.status.accepts_postings() {
                return Err(segment_err(SegmentError::ClosedSegment {
                    line: line_idx,
                    account_id: line.account_id,
                    account_name: acct_name,
                    segment_type_id: assignment.segment_type_id,
                    segment_type_name: info.segment_type_name.as_deref().map(Box::from),
                    segment_id: assignment.segment_id,
                    segment_name: info.name.as_deref().map(Box::from),
                }));
            }
        }
    }

    Ok(())
}

#[derive(Serialize)]
struct SerializedLineSegment {
    id: Uuid,
    segment_type_id: Uuid,
    segment_type_name: String,
    segment_type_code: String,
    segment_id: Uuid,
    segment_name: String,
    segment_code: String,
}

#[derive(Serialize)]
struct SerializedLine {
    id: Uuid,
    account_id: Uuid,
    account_number: String,
    account_name: String,
    side: Side,
    amount: Cents,
    memo: Option<String>,
    contact_id: Option<Uuid>,
    position: i32,
    segments: Vec<SerializedLineSegment>,
}

fn serialize_line(l: JournalLineRow, line_segments: Vec<LineSegmentRow>) -> SerializedLine {
    SerializedLine {
        id: l.id,
        account_id: l.account_id,
        account_number: l.account_number,
        account_name: l.account_name,
        side: l.side,
        amount: l.amount,
        memo: l.memo,
        contact_id: l.contact_id,
        position: l.position,
        segments: line_segments
            .into_iter()
            .map(|ls| SerializedLineSegment {
                id: ls.id,
                segment_type_id: ls.segment_type_id,
                segment_type_name: ls.segment_type_name,
                segment_type_code: ls.segment_type_code,
                segment_id: ls.segment_id,
                segment_name: ls.segment_name,
                segment_code: ls.segment_code,
            })
            .collect(),
    }
}

fn serialize_summary(item: JournalEntryListItem) -> Value {
    let e = item.entry;
    let edit_version = e.edit_version();
    json!({
        "id": e.id,
        "edit_version": edit_version,
        "edit_revision": e.edit_revision,
        "period_id": e.period_id,
        "entry_date": e.entry_date,
        "memo": e.memo,
        "status": e.status,
        "entry_type": e.entry_type,
        "source": e.source,
        "kind": e.kind,
        "contact_id": e.contact_id,
        "csv_upload_id": e.csv_upload_id,
        "created_by": e.created_by,
        "posted_at": e.posted_at,
        "reversal_of_id": e.reversal_of_id,
        "reversed_by_id": e.reversed_by_id,
        "adjusts_entry_id": e.adjusts_entry_id,
        "adjustment_reason": e.adjustment_reason,
        "total_debits": item.total_debits,
        "total_credits": item.total_credits,
        "account_summaries": item.account_summaries,
        "attachment_count": item.attachment_count,
        "created_at": e.created_at,
        "updated_at": e.updated_at,
    })
}

pub(crate) async fn serialize_detail(cx: &mut Cx<'_>, e: JournalEntryRow) -> Result<Value, CommandError> {
    let lines = journal::list_lines(&mut cx.tx, e.id).await?;
    let adjustment_ids = journal::list_adjustment_ids(&mut cx.tx, e.id).await?;
    let events = journal::list_related_events(&mut cx.tx, e.id, MAX_RELATED_EVENTS).await?;
    let attachment_count = attachments::count_for_record(&mut cx.tx, RecordType::JournalEntry, e.id).await?;
    let created_by_name = match e.created_by {
        Some(pid) => journal::person_name(&mut cx.tx, pid).await?,
        None => None,
    };

    let mut total_debits = Cents::ZERO;
    let mut total_credits = Cents::ZERO;
    let mut account_summaries: Vec<AccountSummary> = Vec::new();
    for l in &lines {
        match l.side {
            Side::Debit => total_debits += l.amount,
            Side::Credit => total_credits += l.amount,
        }
        if !account_summaries.iter().any(|a| a.id == l.account_id) {
            account_summaries.push(AccountSummary {
                id: l.account_id,
                number: l.account_number.clone(),
                name: l.account_name.clone(),
            });
        }
    }

    let line_ids: Vec<Uuid> = lines.iter().map(|l| l.id).collect();
    let mut segments_by_line = segments::list_line_segments_for_lines(&mut cx.tx, &line_ids).await?;
    let edit_version = e.edit_version();
    let serialized_lines: Vec<SerializedLine> = lines
        .into_iter()
        .map(|l| {
            let segs = segments_by_line.remove(&l.id).unwrap_or_default();
            serialize_line(l, segs)
        })
        .collect();

    let csv_provenance = match e.csv_upload_id {
        Some(uid) => csv_uploads::provenance_for(&mut cx.tx, uid).await?,
        None => None,
    };

    // Seam for bank feed / CSV upload provenance: attach imported_transaction
    // and settlement batch metadata once those tables exist.
    let mut provenance_map = Map::new();
    provenance_map.insert("source".into(), json!(e.source));
    provenance_map.insert("created_by".into(), json!(e.created_by));
    provenance_map.insert("created_by_name".into(), json!(created_by_name));
    provenance_map.insert("created_at".into(), json!(e.created_at));
    if let Some(cp) = csv_provenance {
        provenance_map.insert("csv_upload_id".into(), json!(cp.id));
        provenance_map.insert("csv_filename".into(), json!(cp.filename));
        provenance_map.insert("csv_uploaded_at".into(), json!(cp.uploaded_at));
    }
    let provenance = Value::Object(provenance_map);

    let adjustment_unavailable_reason: Option<&'static str> = if !actor_can_prepare(cx.actor, cx.role) {
        Some("insufficient_permission")
    } else {
        match check_source_entry_eligibility(cx, &e).await? {
            Ok(()) => None,
            Err(reason) => Some(reason.code()),
        }
    };
    let can_create_adjustment = adjustment_unavailable_reason.is_none();

    Ok(json!({
        "id": e.id,
        "edit_version": edit_version,
        "edit_revision": e.edit_revision,
        "period_id": e.period_id,
        "entry_date": e.entry_date,
        "memo": e.memo,
        "status": e.status,
        "entry_type": e.entry_type,
        "source": e.source,
        "kind": e.kind,
        "contact_id": e.contact_id,
        "csv_upload_id": e.csv_upload_id,
        "created_by": e.created_by,
        "created_by_name": created_by_name,
        "posted_at": e.posted_at,
        "reversal_of_id": e.reversal_of_id,
        "reversed_by_id": e.reversed_by_id,
        "adjusts_entry_id": e.adjusts_entry_id,
        "adjustment_reason": e.adjustment_reason,
        "closing_close_date": e.closing_close_date,
        "closing_pl_nets_sha256": e.closing_pl_nets_sha256,
        "adjustment_ids": adjustment_ids,
        "can_create_adjustment": can_create_adjustment,
        "adjustment_unavailable_reason": adjustment_unavailable_reason,
        "total_debits": total_debits,
        "total_credits": total_credits,
        "account_summaries": account_summaries,
        "attachment_count": attachment_count,
        "lines": serialized_lines,
        "provenance": provenance,
        "events": events,
        "created_at": e.created_at,
        "updated_at": e.updated_at,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListInput {
    status: Option<EntryStatus>,
    from: Option<NaiveDate>,
    to: Option<NaiveDate>,
    account_id: Option<Uuid>,
    cursor: Option<String>,
    limit: Option<i64>,
}

async fn list(cx: &mut Cx<'_>, input: ListInput) -> Result<Value, CommandError> {
    if let (Some(from), Some(to)) = (input.from, input.to)
        && to < from
    {
        return Err(CommandError::Invalid("to date must be on or after from date".into()));
    }
    let limit = match input.limit {
        Some(n) if n < 1 || n > JOURNAL_LIST_MAX_LIMIT as i64 => {
            return Err(CommandError::Invalid(format!(
                "limit must be between 1 and {JOURNAL_LIST_MAX_LIMIT}"
            )));
        }
        Some(n) => n as usize,
        None => JOURNAL_LIST_DEFAULT_LIMIT,
    };
    let cursor = match input.cursor.as_deref() {
        Some(raw) => Some(JournalListCursor::decode(raw).map_err(|_| CommandError::Invalid("invalid cursor".into()))?),
        None => None,
    };
    let page = journal::list_page(
        &mut cx.tx,
        ListFilter {
            status: input.status,
            from: input.from,
            to: input.to,
            account_id: input.account_id,
            cursor,
            limit: Some(limit),
        },
    )
    .await?;
    let serialized: Vec<Value> = page.entries.into_iter().map(serialize_summary).collect();
    Ok(json!({
        "journal_entries": serialized,
        "has_more": page.has_more,
        "next_cursor": page.next_cursor.map(JournalListCursor::encode),
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GetInput {
    id: Uuid,
}

async fn get(cx: &mut Cx<'_>, input: GetInput) -> Result<Value, CommandError> {
    let entry = journal::get(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("journal_entry"))?;
    let detail = serialize_detail(cx, entry).await?;
    Ok(json!({ "journal_entry": detail }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct LineSegmentInput {
    pub(crate) segment_type_id: Uuid,
    pub(crate) segment_id: Uuid,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct LineInput {
    pub(crate) account_id: Uuid,
    pub(crate) side: Side,
    pub(crate) amount: Cents,
    pub(crate) memo: Option<String>,
    pub(crate) contact_id: Option<Uuid>,
    pub(crate) position: Option<i32>,
    #[serde(default)]
    pub(crate) segments: Vec<LineSegmentInput>,
}

struct PreparedLine {
    account_id: Uuid,
    side: Side,
    amount: Cents,
    memo: Option<String>,
    contact_id: Option<Uuid>,
    position: i32,
    segments: Vec<LineSegmentAssignment>,
}

fn prepare_lines(inputs: &[LineInput]) -> (Vec<JournalLine>, Vec<PreparedLine>) {
    let mut domain_lines = Vec::with_capacity(inputs.len());
    let mut store_lines = Vec::with_capacity(inputs.len());
    for (idx, l) in inputs.iter().enumerate() {
        let memo = normalize_memo(l.memo.as_deref());
        let position = l.position.unwrap_or((idx as i32) + 1);
        let segments: Vec<LineSegmentAssignment> = l
            .segments
            .iter()
            .map(|s| LineSegmentAssignment {
                segment_type_id: s.segment_type_id,
                segment_id: s.segment_id,
            })
            .collect();
        domain_lines.push(JournalLine {
            account_id: l.account_id,
            side: l.side,
            amount: l.amount,
            memo: memo.clone(),
        });
        store_lines.push(PreparedLine {
            account_id: l.account_id,
            side: l.side,
            amount: l.amount,
            memo,
            contact_id: l.contact_id,
            position,
            segments,
        });
    }
    (domain_lines, store_lines)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateInput {
    entry_date: NaiveDate,
    period_id: Option<Uuid>,
    memo: Option<String>,
    entry_type: Option<ManualEntryType>,
    contact_id: Option<Uuid>,
    lines: Vec<LineInput>,
}

/// Internal parameters for creating a draft journal entry, allowing
/// workflow-only `EntryType` values (such as `EntryType::Closing` from a
/// human-approved closing-entry proposal) without accepting `closing` or
/// `reversing` on the public `journal.create` command.
pub(crate) struct CreateEntryParams {
    pub(crate) entry_date: NaiveDate,
    pub(crate) period_id: Option<Uuid>,
    pub(crate) memo: Option<String>,
    pub(crate) entry_type: EntryType,
    pub(crate) contact_id: Option<Uuid>,
    pub(crate) lines: Vec<LineInput>,
}

async fn create(cx: &mut Cx<'_>, input: CreateInput) -> Result<Value, CommandError> {
    let entry_type = EntryType::from(input.entry_type.unwrap_or_default());
    create_entry_in_tx(
        cx,
        CreateEntryParams {
            entry_date: input.entry_date,
            period_id: input.period_id,
            memo: input.memo,
            entry_type,
            contact_id: input.contact_id,
            lines: input.lines,
        },
        true,
    )
    .await
}

/// Closing staleness metadata carried onto a closing journal entry draft so
/// `journal.post` can recheck P&L inputs through `close_date` via the shared
/// snapshot helper.
pub(crate) struct ClosingDraftMetadata {
    pub(crate) close_date: NaiveDate,
    pub(crate) pl_nets_sha256: String,
}

/// Computes the trial balance as of `as_of` via the single shared report
/// pipeline (`accounts::list` + `reports::posted_totals_as_of` +
/// `ledger::trial_balance`).
pub(crate) async fn compute_trial_balance_as_of(
    cx: &mut Cx<'_>,
    as_of: NaiveDate,
) -> Result<TrialBalance, CommandError> {
    let all_accounts = accounts::list(&mut cx.tx, None, None).await?;
    let tb_accounts: Vec<TrialBalanceAccount> = all_accounts
        .into_iter()
        .map(|a| TrialBalanceAccount {
            id: a.id,
            number: a.number,
            name: a.name,
            account_type: a.account_type,
            normal_balance: a.normal_balance,
            active: a.active,
        })
        .collect();
    let posted_lines = reports::posted_totals_as_of(&mut cx.tx, as_of, None).await?;
    ledger::trial_balance(&posted_lines, &tb_accounts, as_of)
        .map_err(|e| CommandError::Internal(anyhow::anyhow!("trial balance calculation failed: {e}")))
}

/// Recomputes per-account P&L nets through `close_date` via
/// [`closing_entry::compute_closing_snapshot`] and refuses with
/// `closing_entry_stale` if the digest (or optional `expected_net_income`)
/// no longer matches.
pub(crate) async fn verify_closing_snapshot_fresh(
    cx: &mut Cx<'_>,
    close_date: NaiveDate,
    expected_pl_nets_sha256: &str,
    expected_net_income: Option<Cents>,
) -> Result<(), CommandError> {
    let tb = compute_trial_balance_as_of(cx, close_date).await?;
    let current =
        closing_entry::compute_closing_snapshot(&tb).map_err(|e| CommandError::refused(e.code(), e.to_string()))?;
    let stale = current.pl_nets_sha256 != expected_pl_nets_sha256
        || expected_net_income.is_some_and(|ni| ni != current.net_income);
    if stale {
        return Err(CommandError::refused(
            "closing_entry_stale",
            format!(
                "P&L balances through {close_date} changed since this closing entry was proposed; re-propose the closing entry"
            ),
        ));
    }
    Ok(())
}

/// Creates a balanced draft journal entry inside the caller's transaction.
///
/// When `auto_create_period` is `true` (used by `journal.create` and proposal
/// preview savepoints), an omitted `period_id` resolves or auto-creates a
/// calendar-month open period via `periods::ensure_open_period_for`. When
/// `auto_create_period` is `false` (used by `proposal.approve`), an omitted
/// `period_id` requires an already-existing open period covering `entry_date`
/// and refuses with `period_not_found` (or `period_not_open`) without ever
/// creating a period.
pub(crate) async fn create_entry_in_tx(
    cx: &mut Cx<'_>,
    input: CreateEntryParams,
    auto_create_period: bool,
) -> Result<Value, CommandError> {
    create_closing_entry_in_tx(cx, input, None, auto_create_period).await
}

/// Same as [`create_entry_in_tx`], optionally stamping closing staleness
/// metadata (`closing_close_date`, `closing_pl_nets_sha256`) onto a closing
/// draft so `journal.post` rechecks it before posting.
pub(crate) async fn create_closing_entry_in_tx(
    cx: &mut Cx<'_>,
    input: CreateEntryParams,
    closing_metadata: Option<ClosingDraftMetadata>,
    auto_create_period: bool,
) -> Result<Value, CommandError> {
    let period = match input.period_id {
        Some(pid) => periods::get_for_update(&mut cx.tx, pid)
            .await?
            .ok_or_else(|| CommandError::refused("period_not_found", "period not found"))?,
        None if auto_create_period => {
            let ensured = periods::ensure_open_period_for(&mut cx.tx, cx.company_id, input.entry_date, cx.now)
                .await
                .map_err(map_period_err)?;
            if ensured.created {
                cx.emit(
                    "period.created",
                    Some(ensured.period.id),
                    json!({
                        "name": ensured.period.name,
                        "start_date": ensured.period.start_date,
                        "end_date": ensured.period.end_date,
                        "auto_created": true,
                    }),
                )
                .await?;
            }
            periods::get_for_update(&mut cx.tx, ensured.period.id)
                .await?
                .ok_or_else(|| CommandError::refused("period_not_found", "period not found"))?
        }
        None => {
            let covering = periods::find_covering_date(&mut cx.tx, input.entry_date)
                .await?
                .ok_or_else(|| {
                    CommandError::refused(
                        "period_not_found",
                        format!("no open period covers {}", input.entry_date),
                    )
                })?;
            periods::get_for_update(&mut cx.tx, covering.id)
                .await?
                .ok_or_else(|| CommandError::refused("period_not_found", "period not found"))?
        }
    };

    let memo = normalize_memo(input.memo.as_deref());
    let entry_type = input.entry_type;
    let (domain_lines, prepared_lines) = prepare_lines(&input.lines);

    let domain_entry = JournalEntry::new(input.entry_date, memo.clone(), domain_lines);
    let totals = ledger::validate_draft(&domain_entry, period_window(&period)).map_err(ledger_err)?;
    let accounts_by_id = validate_line_accounts(cx, &domain_entry.lines).await?;
    validate_draft_line_segments(cx, &prepared_lines, &accounts_by_id, false).await?;
    contact::ensure_active_contacts(
        cx,
        input
            .contact_id
            .into_iter()
            .chain(prepared_lines.iter().filter_map(|l| l.contact_id)),
    )
    .await?;

    let store_lines: Vec<NewJournalLine<'_>> = prepared_lines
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

    let store_closing = closing_metadata.as_ref().map(|m| NewClosingMetadata {
        close_date: m.close_date,
        pl_nets_sha256: m.pl_nets_sha256.as_str(),
    });
    let (mut created, line_ids) = journal::create_with_closing_metadata_returning_line_ids(
        &mut cx.tx,
        cx.company_id,
        NewJournalEntry {
            period_id: period.id,
            entry_date: input.entry_date,
            memo: memo.as_deref(),
            entry_type,
            source: EntrySource::Manual,
            kind: EntryKind::Normal,
            contact_id: input.contact_id,
            csv_upload_id: None,
            created_by: actor_person_id(cx.actor),
        },
        &store_lines,
        store_closing,
        cx.now,
    )
    .await?;

    let mut inserted_any_segments = false;
    for (line_id, prepared) in line_ids.iter().zip(prepared_lines.iter()) {
        if !prepared.segments.is_empty() {
            segments::insert_line_segments(&mut cx.tx, cx.company_id, *line_id, &prepared.segments, cx.now)
                .await
                .map_err(map_segment_write_err)?;
            inserted_any_segments = true;
        }
    }
    if inserted_any_segments {
        created = journal::get(&mut cx.tx, created.id)
            .await?
            .ok_or(CommandError::NotFound("journal_entry"))?;
    }

    cx.emit(
        "journal.created",
        Some(created.id),
        json!({
            "journal_entry_id": created.id,
            "period_id": created.period_id,
            "entry_date": created.entry_date,
            "memo": created.memo,
            "entry_type": created.entry_type,
            "source": created.source,
            "kind": created.kind,
            "total_debits": totals.debits,
            "total_credits": totals.credits,
            "line_count": store_lines.len(),
        }),
    )
    .await?;

    let detail = serialize_detail(cx, created).await?;
    Ok(json!({ "journal_entry": detail }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateInput {
    id: Uuid,
    expected_edit_version: Option<String>,
    period_id: Option<Uuid>,
    entry_date: Option<NaiveDate>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    memo: Option<Option<String>>,
    entry_type: Option<ManualEntryType>,
    lines: Option<Vec<LineInput>>,
}

async fn update(cx: &mut Cx<'_>, input: UpdateInput) -> Result<Value, CommandError> {
    let before = journal::get_for_update(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("journal_entry"))?;
    check_draft_and_version(&before, input.expected_edit_version.as_deref())?;

    if let Some(adjusts_id) = before.adjusts_entry_id {
        let source = journal::get_for_update(&mut cx.tx, adjusts_id)
            .await?
            .ok_or(CommandError::NotFound("journal_entry"))?;
        check_source_entry_eligibility(cx, &source)
            .await?
            .map_err(ineligible_err)?;
    }

    let period_id = input.period_id.unwrap_or(before.period_id);
    let period = periods::get_for_update(&mut cx.tx, period_id)
        .await?
        .ok_or_else(|| CommandError::refused("period_not_found", "period not found"))?;

    let existing_lines = journal::list_lines(&mut cx.tx, before.id).await?;
    let existing_line_ids: Vec<Uuid> = existing_lines.iter().map(|l| l.id).collect();
    let existing_segs_by_line = segments::list_line_segments_for_lines(&mut cx.tx, &existing_line_ids).await?;

    let entry_date = input.entry_date.unwrap_or(before.entry_date);
    let memo = match input.memo {
        Some(raw) => normalize_memo(raw.as_deref()),
        None => before.memo.clone(),
    };
    let entry_type = match input.entry_type {
        Some(et) => EntryType::from(et),
        None => before.entry_type,
    };

    let is_linked_adjustment = before.adjusts_entry_id.is_some();
    if is_linked_adjustment && entry_type != EntryType::Adjusting {
        return Err(CommandError::refused(
            "adjustment_entry_type_immutable",
            "linked adjustment must remain an adjusting entry",
        ));
    }
    if before.entry_type == EntryType::Closing {
        if entry_type != EntryType::Closing {
            return Err(CommandError::refused(
                "closing_entry_type_immutable",
                "closing entry must remain a closing entry",
            ));
        }
        if let Some(close_date) = before.closing_close_date {
            let fiscal_year_start_month = access::get_company(&mut cx.tx, cx.company_id)
                .await?
                .map(|c| c.fiscal_year_start_month as u32)
                .unwrap_or(1);
            closing_entry::validate_closing_entry_date(close_date, entry_date, fiscal_year_start_month)
                .map_err(|e| CommandError::refused(e.code(), e.to_string()))?;
        }
    }

    let (domain_lines, prepared_new_lines, lines_changed) = match &input.lines {
        Some(raw_lines) => {
            let (d_lines, prepared) = prepare_lines(raw_lines);
            let same = existing_lines.len() == prepared.len()
                && existing_lines.iter().zip(prepared.iter()).all(|(ex, l)| {
                    if ex.account_id != l.account_id
                        || ex.side != l.side
                        || ex.amount != l.amount
                        || ex.memo != l.memo
                        || ex.contact_id != l.contact_id
                        || ex.position != l.position
                    {
                        return false;
                    }
                    let existing_map: BTreeMap<Uuid, Uuid> = existing_segs_by_line
                        .get(&ex.id)
                        .map(|v| v.iter().map(|s| (s.segment_type_id, s.segment_id)).collect())
                        .unwrap_or_default();
                    let next_map: BTreeMap<Uuid, Uuid> =
                        l.segments.iter().map(|s| (s.segment_type_id, s.segment_id)).collect();
                    existing_map.len() == l.segments.len() && existing_map == next_map
                });
            (d_lines, Some(prepared), !same)
        }
        None => {
            let d_lines: Vec<JournalLine> = existing_lines
                .iter()
                .map(|l| JournalLine {
                    account_id: l.account_id,
                    side: l.side,
                    amount: l.amount,
                    memo: l.memo.clone(),
                })
                .collect();
            (d_lines, None, false)
        }
    };

    // A closing draft stamped with closing metadata must keep the amounts it
    // was approved with: `journal.post` only rechecks the P&L digest, so
    // editing accounts, sides or amounts here would post lines that no longer
    // close the year. Memos, contacts and segments stay editable.
    if before.closing_close_date.is_some() && lines_changed {
        let next_shape: Vec<(Uuid, Side, Cents)> =
            domain_lines.iter().map(|l| (l.account_id, l.side, l.amount)).collect();
        let existing_shape: Vec<(Uuid, Side, Cents)> = existing_lines
            .iter()
            .map(|l| (l.account_id, l.side, l.amount))
            .collect();
        if next_shape != existing_shape {
            return Err(CommandError::refused(
                "closing_entry_lines_immutable",
                "closing entry accounts, sides and amounts cannot be edited; reject it and re-propose the closing entry",
            ));
        }
    }

    let domain_entry = JournalEntry::new(entry_date, memo.clone(), domain_lines);
    let totals = if is_linked_adjustment && input.lines.is_none() && existing_lines.is_empty() {
        ledger::validate_adjustment_target_period(entry_date, period_window(&period)).map_err(ledger_err)?;
        EntryTotals {
            debits: Cents::ZERO,
            credits: Cents::ZERO,
        }
    } else {
        ledger::validate_draft(&domain_entry, period_window(&period)).map_err(ledger_err)?
    };
    let accounts_by_id = validate_line_accounts(cx, &domain_entry.lines).await?;
    if is_linked_adjustment {
        validate_adjustment_line_accounts(&domain_entry.lines, &accounts_by_id)?;
    }
    if let Some(ref prepared) = prepared_new_lines {
        validate_draft_line_segments(cx, prepared, &accounts_by_id, is_linked_adjustment).await?;
        contact::ensure_active_contacts(cx, prepared.iter().filter_map(|l| l.contact_id)).await?;
    } else if is_linked_adjustment && !existing_lines.is_empty() {
        let existing_prepared: Vec<PreparedLine> = existing_lines
            .iter()
            .map(|l| PreparedLine {
                account_id: l.account_id,
                side: l.side,
                amount: l.amount,
                memo: l.memo.clone(),
                contact_id: l.contact_id,
                position: l.position,
                segments: existing_segs_by_line
                    .get(&l.id)
                    .map(|v| {
                        v.iter()
                            .map(|s| LineSegmentAssignment {
                                segment_type_id: s.segment_type_id,
                                segment_id: s.segment_id,
                            })
                            .collect()
                    })
                    .unwrap_or_default(),
            })
            .collect();
        validate_draft_line_segments(cx, &existing_prepared, &accounts_by_id, true).await?;
    }

    let mut changes = Map::new();
    record_change(&mut changes, "period_id", &before.period_id, &period_id);
    record_change(&mut changes, "entry_date", &before.entry_date, &entry_date);
    record_change(&mut changes, "memo", &before.memo, &memo);
    record_change(&mut changes, "entry_type", &before.entry_type, &entry_type);
    if lines_changed {
        changes.insert(
            "lines".into(),
            json!({
                "line_count": domain_entry.lines.len(),
                "total_debits": totals.debits,
                "total_credits": totals.credits,
            }),
        );
    }

    if changes.is_empty() {
        return Err(CommandError::NoChange("journal.update"));
    }

    let replace_store_lines: Option<Vec<NewJournalLine<'_>>> = if lines_changed {
        prepared_new_lines.as_ref().map(|prepared| {
            prepared
                .iter()
                .map(|l| NewJournalLine {
                    account_id: l.account_id,
                    side: l.side,
                    amount: l.amount,
                    memo: l.memo.as_deref(),
                    contact_id: l.contact_id,
                    position: l.position,
                })
                .collect()
        })
    } else {
        None
    };

    let (mut updated, new_line_ids) = journal::update_returning_line_ids(
        &mut cx.tx,
        cx.company_id,
        before.id,
        UpdateJournalEntry {
            period_id,
            entry_date,
            memo: memo.as_deref(),
            entry_type,
        },
        replace_store_lines.as_deref(),
        cx.now,
    )
    .await?
    .ok_or(CommandError::NotFound("journal_entry"))?;

    if let (Some(line_ids), Some(prepared)) = (new_line_ids, prepared_new_lines.as_ref()) {
        let mut inserted_any_segments = false;
        for (line_id, p) in line_ids.iter().zip(prepared.iter()) {
            if !p.segments.is_empty() {
                segments::insert_line_segments(&mut cx.tx, cx.company_id, *line_id, &p.segments, cx.now)
                    .await
                    .map_err(map_segment_write_err)?;
                inserted_any_segments = true;
            }
        }
        if inserted_any_segments {
            updated = journal::get(&mut cx.tx, updated.id)
                .await?
                .ok_or(CommandError::NotFound("journal_entry"))?;
        }
    }

    cx.emit(
        "journal.updated",
        Some(updated.id),
        json!({
            "journal_entry_id": updated.id,
            "changes": changes,
        }),
    )
    .await?;

    let detail = serialize_detail(cx, updated).await?;
    Ok(json!({ "journal_entry": detail }))
}

fn record_change<T: PartialEq + Serialize>(changes: &mut Map<String, Value>, field: &str, from: &T, to: &T) {
    if from != to {
        changes.insert(field.to_owned(), json!({ "from": from, "to": to }));
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ConditionalIdInput {
    id: Uuid,
    expected_edit_version: Option<String>,
}

async fn delete(cx: &mut Cx<'_>, input: ConditionalIdInput) -> Result<Value, CommandError> {
    let before = journal::get_for_update(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("journal_entry"))?;
    check_draft_and_version(&before, input.expected_edit_version.as_deref())?;

    if let Some(adjusts_id) = before.adjusts_entry_id {
        journal::lock_id(&mut cx.tx, adjusts_id).await?;
    }
    periods::get_for_update(&mut cx.tx, before.period_id).await?;

    if !journal::delete(&mut cx.tx, before.id).await? {
        return Err(CommandError::NotFound("journal_entry"));
    }

    cx.emit(
        "journal.deleted",
        Some(before.id),
        json!({
            "journal_entry_id": before.id,
            "period_id": before.period_id,
            "entry_date": before.entry_date,
            "memo": before.memo,
        }),
    )
    .await?;

    Ok(json!({ "deleted": true, "id": before.id }))
}

/// Shared ledger posting validation and commit path used by both `journal.post`
/// and `recurring.post_scheduled` / `recurring.post_due`.
///
/// Validates active line accounts, opening-balance gate (`require_ledger_start_date`),
/// period openness and date containment, double-entry balance, and required/open
/// line segments (when segmentation is enabled), then transitions the draft to
/// `posted`. Does not emit events so callers can run inside a savepoint and
/// emit their own events once committed.
pub(crate) async fn validate_and_post_draft(
    cx: &mut Cx<'_>,
    before: &JournalEntryRow,
    period: &Period,
) -> Result<(JournalEntryRow, EntryTotals), CommandError> {
    let is_linked_adjustment = before.adjusts_entry_id.is_some();

    let lines = journal::list_lines(&mut cx.tx, before.id).await?;
    let domain_lines: Vec<JournalLine> = lines
        .iter()
        .map(|l| JournalLine {
            account_id: l.account_id,
            side: l.side,
            amount: l.amount,
            memo: l.memo.clone(),
        })
        .collect();
    let domain_entry = JournalEntry::new(before.entry_date, before.memo.clone(), domain_lines);

    let accounts_by_id = validate_line_accounts(cx, &domain_entry.lines).await?;
    if is_linked_adjustment {
        validate_adjustment_line_accounts(&domain_entry.lines, &accounts_by_id)?;
    }

    let company_settings = settings::get_or_default(&mut cx.tx, cx.company_id).await?;
    let totals = ledger::validate_for_posting(
        &domain_entry,
        PostingContext {
            status: before.status,
            kind: before.kind,
            period: period_window(period),
            ledger_start_date: company_settings.ledger_start_date,
            // Opening balances (`opening_balance.save`, or "start fresh" with no
            // lines) are the only way to set a start date, so this means books
            // must be opened before anything posts into them.
            require_ledger_start_date: true,
        },
    )
    .map_err(ledger_err)?;

    if before.entry_type == EntryType::Closing
        && let (Some(close_date), Some(expected_sha)) =
            (before.closing_close_date, before.closing_pl_nets_sha256.as_deref())
    {
        let fiscal_year_start_month = access::get_company(&mut cx.tx, cx.company_id)
            .await?
            .map(|c| c.fiscal_year_start_month as u32)
            .unwrap_or(1);
        closing_entry::validate_closing_entry_date(close_date, before.entry_date, fiscal_year_start_month)
            .map_err(|e| CommandError::refused(e.code(), e.to_string()))?;
        let (fy_start, next_fy_start) = closing_entry::fiscal_year_closing_window(close_date, fiscal_year_start_month);
        journal::acquire_closing_lock(&mut cx.tx, cx.company_id, fy_start).await?;
        if let Some((id, date)) =
            journal::find_live_closing_entry_between_excluding(&mut cx.tx, fy_start, next_fy_start, Some(before.id))
                .await?
        {
            return Err(CommandError::refused(
                "closing_entry_exists",
                format!("closing entry {id} dated {date} already closes this year; reverse it first"),
            ));
        }
        Box::pin(verify_closing_snapshot_fresh(cx, close_date, expected_sha, None)).await?;
    }

    if company_settings.segmentation_enabled || is_linked_adjustment {
        let line_ids: Vec<Uuid> = lines.iter().map(|l| l.id).collect();
        let account_ids: Vec<Uuid> = lines
            .iter()
            .map(|l| l.account_id)
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        let segs_by_line = segments::list_line_segments_for_lines(&mut cx.tx, &line_ids).await?;
        let segment_ids: Vec<Uuid> = segs_by_line
            .values()
            .flat_map(|v| v.iter().map(|s| s.segment_id))
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();

        let requirements = if company_settings.segmentation_enabled {
            segments::list_required_types_for_accounts(&mut cx.tx, &account_ids).await?
        } else {
            BTreeMap::new()
        };
        let segment_statuses = segments::get_segments_info_by_ids(&mut cx.tx, &segment_ids).await?;

        let check_lines: Vec<SegmentCheckLine> = lines
            .iter()
            .map(|l| SegmentCheckLine {
                account_id: l.account_id,
                account_name: Some(l.account_name.clone()),
                segments: segs_by_line
                    .get(&l.id)
                    .map(|v| {
                        v.iter()
                            .map(|s| LineSegmentAssignment {
                                segment_type_id: s.segment_type_id,
                                segment_id: s.segment_id,
                            })
                            .collect()
                    })
                    .unwrap_or_default(),
            })
            .collect();

        domain_segment::check_line_segments(&check_lines, &requirements, &segment_statuses).map_err(segment_err)?;
    }

    let posted = journal::mark_posted(&mut cx.tx, before.id, cx.now)
        .await?
        .ok_or_else(|| {
            let mut extra = Map::new();
            extra.insert("current_edit_version".into(), json!(before.edit_version()));
            CommandError::conflict_with("entry_not_draft", "entry is no longer a draft", extra)
        })?;

    Ok((posted, totals))
}

async fn post(cx: &mut Cx<'_>, input: ConditionalIdInput) -> Result<Value, CommandError> {
    let before = journal::get_for_update(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("journal_entry"))?;
    check_draft_and_version(&before, input.expected_edit_version.as_deref())?;

    if let Some(adjusts_id) = before.adjusts_entry_id {
        if before.source != EntrySource::Manual
            || before.entry_type != EntryType::Adjusting
            || before.kind != EntryKind::Normal
        {
            return Err(CommandError::refused(
                "invalid_adjustment_entry",
                "linked adjustment must be a manual adjusting normal entry",
            ));
        }
        let source = journal::get_for_update(&mut cx.tx, adjusts_id)
            .await?
            .ok_or(CommandError::NotFound("journal_entry"))?;
        check_source_entry_eligibility(cx, &source)
            .await?
            .map_err(ineligible_err)?;
    }

    let period = periods::get_for_update(&mut cx.tx, before.period_id)
        .await?
        .ok_or_else(|| CommandError::refused("period_not_found", "period not found"))?;

    let (posted, totals) = validate_and_post_draft(cx, &before, &period).await?;

    let mut posted_payload = json!({
        "journal_entry_id": posted.id,
        "period_id": posted.period_id,
        "entry_date": posted.entry_date,
        "memo": posted.memo,
        "entry_type": posted.entry_type,
        "source": posted.source,
        "kind": posted.kind,
        "total_debits": totals.debits,
        "total_credits": totals.credits,
    });
    if let Some(csv_upload_id) = posted.csv_upload_id {
        posted_payload["csv_upload_id"] = json!(csv_upload_id);
    }
    if let Some(adjusts_entry_id) = posted.adjusts_entry_id {
        posted_payload["adjusts_entry_id"] = json!(adjusts_entry_id);
    }
    if let Some(ref adjustment_reason) = posted.adjustment_reason {
        posted_payload["adjustment_reason"] = json!(adjustment_reason);
    }

    cx.emit("journal.posted", Some(posted.id), posted_payload).await?;

    let detail = serialize_detail(cx, posted).await?;
    Ok(json!({ "journal_entry": detail }))
}

async fn duplicate(cx: &mut Cx<'_>, input: GetInput) -> Result<Value, CommandError> {
    let orig = journal::get(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("journal_entry"))?;

    let period = periods::get_for_update(&mut cx.tx, orig.period_id)
        .await?
        .ok_or_else(|| CommandError::refused("period_not_found", "period not found"))?;

    let orig_lines = journal::list_lines(&mut cx.tx, orig.id).await?;
    let orig_line_ids: Vec<Uuid> = orig_lines.iter().map(|l| l.id).collect();
    let orig_segs_by_line = segments::list_line_segments_for_lines(&mut cx.tx, &orig_line_ids).await?;

    let domain_lines: Vec<JournalLine> = orig_lines
        .iter()
        .map(|l| JournalLine {
            account_id: l.account_id,
            side: l.side,
            amount: l.amount,
            memo: l.memo.clone(),
        })
        .collect();
    let domain_entry = JournalEntry::new(orig.entry_date, orig.memo.clone(), domain_lines);
    let totals = ledger::validate_draft(&domain_entry, period_window(&period)).map_err(ledger_err)?;
    validate_line_accounts(cx, &domain_entry.lines).await?;

    let store_lines: Vec<NewJournalLine<'_>> = orig_lines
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

    let (mut dup, new_line_ids) = journal::create_returning_line_ids(
        &mut cx.tx,
        cx.company_id,
        NewJournalEntry {
            period_id: orig.period_id,
            entry_date: orig.entry_date,
            memo: orig.memo.as_deref(),
            entry_type: ledger::duplicate_entry_type(orig.entry_type),
            source: EntrySource::Manual,
            kind: EntryKind::Normal,
            contact_id: None,
            csv_upload_id: None,
            created_by: actor_person_id(cx.actor),
        },
        &store_lines,
        cx.now,
    )
    .await?;

    let mut copied_any_segments = false;
    for (orig_line, new_line_id) in orig_lines.iter().zip(new_line_ids.iter()) {
        if let Some(orig_segs) = orig_segs_by_line.get(&orig_line.id)
            && !orig_segs.is_empty()
        {
            let assignments: Vec<LineSegmentAssignment> = orig_segs
                .iter()
                .map(|s| LineSegmentAssignment {
                    segment_type_id: s.segment_type_id,
                    segment_id: s.segment_id,
                })
                .collect();
            segments::insert_line_segments(&mut cx.tx, cx.company_id, *new_line_id, &assignments, cx.now)
                .await
                .map_err(map_segment_write_err)?;
            copied_any_segments = true;
        }
    }
    if copied_any_segments {
        dup = journal::get(&mut cx.tx, dup.id)
            .await?
            .ok_or(CommandError::NotFound("journal_entry"))?;
    }

    cx.emit(
        "journal.duplicated",
        Some(dup.id),
        json!({
            "journal_entry_id": dup.id,
            "duplicated_from_id": orig.id,
            "period_id": dup.period_id,
            "entry_date": dup.entry_date,
            "memo": dup.memo,
            "entry_type": dup.entry_type,
            "source": dup.source,
            "kind": dup.kind,
            "total_debits": totals.debits,
            "total_credits": totals.credits,
        }),
    )
    .await?;

    let detail = serialize_detail(cx, dup).await?;
    Ok(json!({ "journal_entry": detail }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SetContactInput {
    id: Uuid,
    #[serde(default, deserialize_with = "deserialize_patch")]
    contact_id: Option<Option<Uuid>>,
}

async fn set_contact(cx: &mut Cx<'_>, input: SetContactInput) -> Result<Value, CommandError> {
    let next_contact_id = input
        .contact_id
        .ok_or_else(|| CommandError::Invalid("contact_id is required (pass null to clear)".into()))?;

    let before = journal::get_for_update(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("journal_entry"))?;

    let period = periods::get_for_update(&mut cx.tx, before.period_id)
        .await?
        .ok_or_else(|| CommandError::refused("period_not_found", "period not found"))?;
    if !period_window(&period).accepts_postings() {
        return Err(CommandError::refused(
            "period_closed",
            format!(
                "period '{}' ({} to {}) is closed; cannot change contact on an entry in a closed period",
                period.name, period.start_date, period.end_date
            ),
        ));
    }

    if before.contact_id == next_contact_id {
        return Err(CommandError::NoChange("journal.set_contact"));
    }

    if let Some(cid) = next_contact_id {
        contact::ensure_active_contacts(cx, [cid]).await?;
    }

    let updated = journal::set_contact(&mut cx.tx, before.id, next_contact_id, cx.now)
        .await?
        .ok_or(CommandError::NotFound("journal_entry"))?;

    cx.emit(
        "journal.contact_updated",
        Some(updated.id),
        json!({
            "journal_entry_id": updated.id,
            "from": before.contact_id,
            "to": updated.contact_id,
        }),
    )
    .await?;

    let detail = serialize_detail(cx, updated).await?;
    Ok(json!({ "journal_entry": detail }))
}

/// Runs the canonical reversal path for `id` inside the caller's transaction.
///
/// Used directly by `journal.reverse` and inside a rolled-back preview
/// savepoint by `proposal.create` (`kind: "reversal"`), keeping validation and
/// flipped-line serialization single-sourced while `journal.reverse` remains
/// `person_only: true`.
pub(crate) async fn reverse_in_tx(cx: &mut Cx<'_>, id: Uuid) -> Result<Value, CommandError> {
    let orig = journal::get_for_update(&mut cx.tx, id)
        .await?
        .ok_or(CommandError::NotFound("journal_entry"))?;

    let period = periods::get_for_update(&mut cx.tx, orig.period_id)
        .await?
        .ok_or_else(|| CommandError::refused("period_not_found", "period not found"))?;

    execute_reversal(cx, orig, period, None).await
}

async fn reverse(cx: &mut Cx<'_>, input: GetInput) -> Result<Value, CommandError> {
    reverse_in_tx(cx, input.id).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct VoidReverseInput {
    id: Uuid,
    void_date: NaiveDate,
    period_id: Option<Uuid>,
}

async fn void_reverse(cx: &mut Cx<'_>, input: VoidReverseInput) -> Result<Value, CommandError> {
    let orig = journal::get_for_update(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("journal_entry"))?;

    // Check entry-level eligibility before auto-creating a calendar-month period
    // when period_id is omitted, keeping refusal codes single-sourced in the domain.
    if input.period_id.is_none()
        && (orig.status != EntryStatus::Posted
            || orig.reversed_by_id.is_some()
            || orig.entry_type == EntryType::Reversing)
    {
        let open_window = PeriodWindow {
            start_date: input.void_date,
            end_date: input.void_date,
            status: ledger::PeriodStatus::Open,
        };
        ledger::validate_can_reverse(
            orig.status,
            orig.entry_type,
            orig.reversed_by_id.is_some(),
            open_window,
            input.void_date,
        )
        .map_err(ledger_err)?;
    }

    let period = match input.period_id {
        Some(pid) => periods::get_for_update(&mut cx.tx, pid)
            .await?
            .ok_or_else(|| CommandError::refused("period_not_found", "period not found"))?,
        None => {
            let ensured = periods::ensure_open_period_for(&mut cx.tx, cx.company_id, input.void_date, cx.now)
                .await
                .map_err(map_period_err)?;
            if ensured.created {
                cx.emit(
                    "period.created",
                    Some(ensured.period.id),
                    json!({
                        "name": ensured.period.name,
                        "start_date": ensured.period.start_date,
                        "end_date": ensured.period.end_date,
                        "auto_created": true,
                    }),
                )
                .await?;
            }
            periods::get_for_update(&mut cx.tx, ensured.period.id)
                .await?
                .ok_or_else(|| CommandError::refused("period_not_found", "period not found"))?
        }
    };

    execute_reversal(cx, orig, period, Some(input.void_date)).await
}

/// Reverses a posted journal entry inside the caller's transaction using the
/// canonical reversal path (validation, flipped lines, `reversal_of_id` /
/// `reversed_by_id` linkage, line-segment copying, reversal side-effects, and
/// the `journal.reversed` audit event).
///
/// Used by `journal.reverse`, `journal.void_reverse`, and post-posting opening
/// balance corrections (`opening_balance.save` / `opening_balance.import`).
pub(crate) async fn reverse_entry_in_tx(
    cx: &mut Cx<'_>,
    orig: JournalEntryRow,
    target_period: &Period,
    void_date: Option<NaiveDate>,
) -> Result<(JournalEntryRow, JournalEntryRow), CommandError> {
    let is_void = void_date.is_some();
    let reversal_date = void_date.unwrap_or(orig.entry_date);

    ledger::validate_can_reverse(
        orig.status,
        orig.entry_type,
        orig.reversed_by_id.is_some(),
        period_window(target_period),
        reversal_date,
    )
    .map_err(ledger_err)?;

    if is_void
        && let Some(start) = journal::ledger_start_date(&mut cx.tx).await?
        && reversal_date < start
    {
        return Err(ledger_err(LedgerError::DateBeforeLedgerStart {
            entry_date: reversal_date,
            ledger_start_date: start,
        }));
    }

    let orig_lines = journal::list_lines(&mut cx.tx, orig.id).await?;
    let domain_lines: Vec<JournalLine> = orig_lines
        .iter()
        .map(|l| JournalLine {
            account_id: l.account_id,
            side: l.side,
            amount: l.amount,
            memo: l.memo.clone(),
        })
        .collect();
    let orig_domain = JournalEntry::new(orig.entry_date, orig.memo.clone(), domain_lines);

    let rev_domain = match void_date {
        Some(vd) => ledger::void_reverse_entry(orig.id, &orig_domain, vd).map_err(ledger_err)?,
        None => ledger::reverse_entry(orig.id, &orig_domain).map_err(ledger_err)?,
    };

    let store_lines: Vec<NewJournalLine<'_>> = rev_domain
        .lines
        .iter()
        .zip(orig_lines.iter())
        .map(|(rev_line, orig_line)| NewJournalLine {
            account_id: rev_line.account_id,
            side: rev_line.side,
            amount: rev_line.amount,
            memo: rev_line.memo.as_deref(),
            contact_id: orig_line.contact_id,
            position: orig_line.position,
        })
        .collect();

    let (updated_orig, reversal, rev_line_ids) = journal::create_reversal_returning_line_ids(
        &mut cx.tx,
        cx.company_id,
        NewReversalEntry {
            period_id: target_period.id,
            entry_date: rev_domain.date,
            memo: rev_domain.memo.as_deref(),
            source: orig.source,
            created_by: actor_person_id(cx.actor),
            reversal_of_id: orig.id,
        },
        &store_lines,
        cx.now,
    )
    .await?
    .ok_or_else(|| ledger_err(LedgerError::EntryAlreadyReversed))?;

    copy_segments_for_reversal(cx, &orig_lines, &rev_line_ids).await?;

    let lineage_end_reason = if is_void {
        "journal_entry_void_reversed"
    } else {
        "journal_entry_reversed"
    };
    apply_reversal_side_effects(cx, &updated_orig, &reversal, lineage_end_reason).await?;

    let mut payload = json!({
        "journal_entry_id": updated_orig.id,
        "reversal_id": reversal.id,
        "reversal_of_id": updated_orig.id,
        "period_id": reversal.period_id,
        "entry_date": reversal.entry_date,
        "memo": reversal.memo,
        "entry_type": reversal.entry_type,
        "source": reversal.source,
        "kind": reversal.kind,
        "lineage_end_reason": lineage_end_reason,
    });
    if is_void {
        payload["void_reversal"] = json!(true);
    }

    cx.emit("journal.reversed", Some(updated_orig.id), payload).await?;

    Ok((updated_orig, reversal))
}

async fn execute_reversal(
    cx: &mut Cx<'_>,
    orig: JournalEntryRow,
    target_period: Period,
    void_date: Option<NaiveDate>,
) -> Result<Value, CommandError> {
    let (updated_orig, reversal) = reverse_entry_in_tx(cx, orig, &target_period, void_date).await?;
    let orig_detail = serialize_detail(cx, updated_orig).await?;
    let rev_detail = serialize_detail(cx, reversal).await?;
    Ok(json!({
        "journal_entry": orig_detail,
        "reversal": rev_detail,
    }))
}

/// Copies each original line's segments onto its paired reversal line (by
/// creation-order pairing `(orig_lines[i], rev_line_ids[i])`), so segment
/// reports net to zero even when multiple lines share the same `position`.
async fn copy_segments_for_reversal(
    cx: &mut Cx<'_>,
    orig_lines: &[JournalLineRow],
    rev_line_ids: &[Uuid],
) -> Result<(), CommandError> {
    debug_assert_eq!(orig_lines.len(), rev_line_ids.len());
    let orig_ids: Vec<Uuid> = orig_lines.iter().map(|l| l.id).collect();
    let segs_by_line = segments::list_line_segments_for_lines(&mut cx.tx, &orig_ids).await?;
    if segs_by_line.is_empty() {
        return Ok(());
    }
    for (orig, rev_line_id) in orig_lines.iter().zip(rev_line_ids.iter()) {
        let Some(segs) = segs_by_line.get(&orig.id) else {
            continue;
        };
        if segs.is_empty() {
            continue;
        }
        let assignments: Vec<LineSegmentAssignment> = segs
            .iter()
            .map(|s| LineSegmentAssignment {
                segment_type_id: s.segment_type_id,
                segment_id: s.segment_id,
            })
            .collect();
        segments::insert_line_segments(&mut cx.tx, cx.company_id, *rev_line_id, &assignments, cx.now)
            .await
            .map_err(map_segment_write_err)?;
    }
    Ok(())
}

/// Side-effect seam run inside the reversal transaction after the reversing
/// entry is posted and the original entry is marked `reversed`.
///
/// Later issues wire their undo hooks here so normal reversals and void
/// reversals stay consistent:
/// - Bank/feed transactions and durable posting links (#50, #51, #56): return
///   linked `categorized`/`matched` imported transactions to `pending`,
///   clearing `journal_entry_id` and recording `lineage_end_reason`
///   (`"journal_entry_reversed"` or `"journal_entry_void_reversed"`).
/// - Confirmed transfer matches (#57): unlink a confirmed transfer pair (mark
///   rejected and return both source transactions to `pending`) when reversing
///   its transfer entry.
/// - Inventory movements (#119, #120): reverse stock movements made by the
///   entry or by the document behind it (e.g., bills #87, debit notes #90)
///   with `occurred_on = reversal.entry_date`.
async fn apply_reversal_side_effects(
    cx: &mut Cx<'_>,
    original: &JournalEntryRow,
    reversal: &JournalEntryRow,
    lineage_end_reason: &'static str,
) -> Result<(), CommandError> {
    super::bank_transaction::detach_on_journal_reversal(cx, original.id, reversal.id, lineage_end_reason).await?;
    super::inventory_item::reverse_movements_for_entry(cx, original.id, reversal.id, reversal.entry_date).await?;
    super::transfer::end_on_journal_reversal(cx, original.id, reversal.id, lineage_end_reason).await?;
    super::reconciliation::invalidate_on_journal_reversal(cx, original.id, original.entry_date, reversal.id).await?;
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateAdjustmentInput {
    id: Uuid,
    period_id: Uuid,
    entry_date: NaiveDate,
    reason: String,
    idempotency_key: String,
}

async fn create_adjustment(cx: &mut Cx<'_>, input: CreateAdjustmentInput) -> Result<Value, CommandError> {
    let key = ledger::validate_adjustment_idempotency_key(&input.idempotency_key)
        .map_err(|e| CommandError::Invalid(e.to_string()))?;
    let trimmed_reason =
        ledger::validate_adjustment_reason(&input.reason).map_err(|e| CommandError::Invalid(e.to_string()))?;

    // Verify source exists in this company before touching idempotency keys so
    // foreign company IDs always return 404 without leaking key existence.
    let _ = journal::get(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("journal_entry"))?;

    let actor_tag = actor_digest_tag(cx.actor);
    let canonical = ledger::canonical_adjustment_request_payload(
        input.id,
        &actor_tag,
        input.period_id,
        input.entry_date,
        trimmed_reason,
    );
    let digest = hex::encode(Sha256::digest(canonical.as_bytes()));

    // Serialize this company/key even if concurrent requests target different
    // source entries; the unique index is a second line of defense.
    journal::acquire_adjustment_lock(&mut cx.tx, cx.company_id, key).await?;

    if let Some(previous) = journal::find_adjustment_request(&mut cx.tx, key).await? {
        if previous.request_digest != digest {
            return Err(CommandError::refused(
                "idempotency_conflict",
                "this idempotency_key was already used for different input",
            ));
        }
        let Some(existing_id) = previous.journal_entry_id else {
            return Err(CommandError::refused(
                "idempotency_conflict",
                "the original adjustment draft was deleted; start a new adjustment explicitly",
            ));
        };
        let Some(existing) = journal::get(&mut cx.tx, existing_id).await? else {
            return Err(CommandError::refused(
                "idempotency_conflict",
                "the original adjustment draft was deleted; start a new adjustment explicitly",
            ));
        };
        cx.emit(
            "journal.adjustment_replayed",
            Some(existing.id),
            json!({
                "journal_entry_id": existing.id,
                "adjusts_entry_id": input.id,
                "idempotency_key": key,
            }),
        )
        .await?;
        let detail = serialize_detail(cx, existing).await?;
        return Ok(json!({ "journal_entry": detail, "replayed": true }));
    }

    let source = journal::get_for_update(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("journal_entry"))?;
    check_source_entry_eligibility(cx, &source)
        .await?
        .map_err(ineligible_err)?;

    let period = periods::get_for_update(&mut cx.tx, input.period_id)
        .await?
        .ok_or_else(|| CommandError::refused("period_not_found", "period not found"))?;
    ledger::validate_adjustment_target_period(input.entry_date, period_window(&period)).map_err(ledger_err)?;

    let memo = ledger::format_adjustment_memo(source.id, trimmed_reason);
    let draft = journal::create_adjustment_draft(
        &mut cx.tx,
        cx.company_id,
        NewAdjustmentDraft {
            period_id: period.id,
            entry_date: input.entry_date,
            memo: &memo,
            adjusts_entry_id: source.id,
            adjustment_reason: trimmed_reason,
            created_by: actor_person_id(cx.actor),
        },
        cx.now,
    )
    .await?;

    journal::insert_adjustment_request(&mut cx.tx, cx.company_id, key, &digest, draft.id, cx.now).await?;

    cx.emit(
        "journal.adjustment_created",
        Some(draft.id),
        json!({
            "journal_entry_id": draft.id,
            "adjusts_entry_id": source.id,
            "period_id": draft.period_id,
            "entry_date": draft.entry_date,
            "entry_type": draft.entry_type,
            "source": draft.source,
            "kind": draft.kind,
            "reason": trimmed_reason,
            "idempotency_key": key,
        }),
    )
    .await?;

    let detail = serialize_detail(cx, draft).await?;
    Ok(json!({ "journal_entry": detail, "replayed": false }))
}

/// Parameters for creating and immediately posting a journal entry inside an
/// existing transaction (used by bank categorization and other subledger flows).
pub(crate) struct PostEntryParams {
    pub(crate) period: Period,
    pub(crate) entry_date: NaiveDate,
    pub(crate) memo: Option<String>,
    pub(crate) entry_type: EntryType,
    pub(crate) source: EntrySource,
    pub(crate) contact_id: Option<Uuid>,
    pub(crate) lines: Vec<LineInput>,
}

/// Creates a balanced draft journal entry with the given `source` and
/// immediately posts it through [`validate_and_post_draft`] in the caller's
/// transaction, emitting both `journal.created` and `journal.posted`.
///
/// Callers must hold the `FOR UPDATE` lock on `params.period` before calling.
pub(crate) async fn create_and_post_entry_in_tx(
    cx: &mut Cx<'_>,
    params: PostEntryParams,
) -> Result<(JournalEntryRow, EntryTotals), CommandError> {
    let memo = normalize_memo(params.memo.as_deref());
    let (domain_lines, prepared_lines) = prepare_lines(&params.lines);

    let domain_entry = JournalEntry::new(params.entry_date, memo.clone(), domain_lines);
    let draft_totals = ledger::validate_draft(&domain_entry, period_window(&params.period)).map_err(ledger_err)?;
    let accounts_by_id = validate_line_accounts(cx, &domain_entry.lines).await?;
    validate_draft_line_segments(cx, &prepared_lines, &accounts_by_id, false).await?;
    contact::ensure_active_contacts(
        cx,
        params
            .contact_id
            .into_iter()
            .chain(prepared_lines.iter().filter_map(|l| l.contact_id)),
    )
    .await?;

    let store_lines: Vec<NewJournalLine<'_>> = prepared_lines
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

    let (mut draft, line_ids) = journal::create_returning_line_ids(
        &mut cx.tx,
        cx.company_id,
        NewJournalEntry {
            period_id: params.period.id,
            entry_date: params.entry_date,
            memo: memo.as_deref(),
            entry_type: params.entry_type,
            source: params.source,
            kind: EntryKind::Normal,
            contact_id: params.contact_id,
            csv_upload_id: None,
            created_by: actor_person_id(cx.actor),
        },
        &store_lines,
        cx.now,
    )
    .await?;

    let mut inserted_any_segments = false;
    for (line_id, prepared) in line_ids.iter().zip(prepared_lines.iter()) {
        if !prepared.segments.is_empty() {
            segments::insert_line_segments(&mut cx.tx, cx.company_id, *line_id, &prepared.segments, cx.now)
                .await
                .map_err(map_segment_write_err)?;
            inserted_any_segments = true;
        }
    }
    if inserted_any_segments {
        draft = journal::get(&mut cx.tx, draft.id)
            .await?
            .ok_or(CommandError::NotFound("journal_entry"))?;
    }

    cx.emit(
        "journal.created",
        Some(draft.id),
        json!({
            "journal_entry_id": draft.id,
            "period_id": draft.period_id,
            "entry_date": draft.entry_date,
            "memo": draft.memo,
            "entry_type": draft.entry_type,
            "source": draft.source,
            "kind": draft.kind,
            "total_debits": draft_totals.debits,
            "total_credits": draft_totals.credits,
            "line_count": store_lines.len(),
        }),
    )
    .await?;

    let (posted, totals) = validate_and_post_draft(cx, &draft, &params.period).await?;

    cx.emit(
        "journal.posted",
        Some(posted.id),
        json!({
            "journal_entry_id": posted.id,
            "period_id": posted.period_id,
            "entry_date": posted.entry_date,
            "memo": posted.memo,
            "entry_type": posted.entry_type,
            "source": posted.source,
            "kind": posted.kind,
            "total_debits": totals.debits,
            "total_credits": totals.credits,
        }),
    )
    .await?;

    Ok((posted, totals))
}
