use std::collections::{HashMap, HashSet};

use chrono::{DateTime, NaiveDate, Utc};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::ledger::{EntryStatus, EntryType};
use visibooks_domain::period::PeriodStatus;
use visibooks_domain::reconciliation::{
    self, CompletionCheckInput, InvalidationReason, ReconciliationError, ReconciliationItemLifecycle,
    ReconciliationMath, ReconciliationSourceKind, ReconciliationStatus, StaleReason,
};
use visibooks_store::Tx;
use visibooks_store::accounts::{self, Account};
use visibooks_store::events::ActorKind;
use visibooks_store::periods::{self, Period};
use visibooks_store::reconciliations::{
    self, AffectedReconciliationSummary, NewReconciliation, NewReconciliationItem, Reconciliation, ReconciliationItem,
    ReconciliationLineRow, UpdateReconciliation, WriteError,
};

use super::period as period_cmd;
use super::{CommandError, Cx, parse};
use crate::Actor;

pub async fn run(cx: &mut Cx<'_>, name: &str, input: Value) -> Result<Value, CommandError> {
    match name {
        "reconciliation.list" => list(cx, parse(input)?).await,
        "reconciliation.get" => get(cx, parse(input)?).await,
        "reconciliation.status" => status(cx, parse(input)?).await,
        "reconciliation.create" => create(cx, parse(input)?).await,
        "reconciliation.update" => update(cx, parse(input)?).await,
        "reconciliation.toggle_line" => toggle_line(cx, parse(input)?).await,
        "reconciliation.draft" => draft(cx, parse(input)?).await,
        "reconciliation.complete" => complete(cx, parse(input)?).await,
        "reconciliation.void" => void_reconciliation(cx, parse(input)?).await,
        "reconciliation.delete" => delete_or_abandon(cx, parse(input)?).await,
        "reconciliation.restart" => restart(cx, parse(input)?).await,
        _ => Err(CommandError::Unknown(name.to_owned())),
    }
}

fn actor_attribution(actor: &Actor) -> (Option<ActorKind>, Option<Uuid>) {
    match *actor {
        Actor::Person { person_id } => (Some(ActorKind::Person), Some(person_id)),
        Actor::Agent { key_id, .. } => (Some(ActorKind::Agent), Some(key_id)),
        Actor::System => (Some(ActorKind::System), None),
    }
}

fn actor_person_id(actor: &Actor) -> Option<Uuid> {
    match *actor {
        Actor::Person { person_id } => Some(person_id),
        Actor::Agent { .. } | Actor::System => None,
    }
}

fn map_domain_err(err: ReconciliationError) -> CommandError {
    match err {
        ReconciliationError::InvalidDateRange { .. } => CommandError::Invalid(err.to_string()),
        ReconciliationError::LaterReconciliationExists => CommandError::ConflictWith {
            code: err.code(),
            detail: err.to_string(),
            extra: Map::new(),
        },
        other => CommandError::refused(other.code(), other.to_string()),
    }
}

fn map_write_err(err: WriteError) -> CommandError {
    match err {
        WriteError::DuplicateForAccountPeriod => CommandError::ConflictWith {
            code: "reconciliation_exists_in_period",
            detail: err.to_string(),
            extra: Map::new(),
        },
        WriteError::LineAlreadyClaimed => CommandError::ConflictWith {
            code: "line_already_claimed",
            detail: err.to_string(),
            extra: Map::new(),
        },
        WriteError::Db(e) => CommandError::from(e),
    }
}

fn build_line_snapshot(line: &ReconciliationLineRow) -> Value {
    json!({
        "journal_entry_id": line.journal_entry_id,
        "account_id": line.account_id,
        "entry_date": line.entry_date,
        "side": line.side,
        "amount_cents": line.amount_cents,
        "debit_cents": line.debit_cents,
        "credit_cents": line.credit_cents,
        "memo": line.memo,
        "position": line.position,
    })
}

fn serialize_line(line: &ReconciliationLineRow) -> Value {
    json!({
        "id": line.id,
        "journal_line_id": line.id,
        "journal_entry_id": line.journal_entry_id,
        "date": line.entry_date,
        "memo": line.memo,
        "side": line.side,
        "amount_cents": line.amount_cents,
        "debit_cents": line.debit_cents,
        "credit_cents": line.credit_cents,
        "status": line.entry_status,
    })
}

fn serialize_item(item: &ReconciliationItem) -> Value {
    json!({
        "id": item.id,
        "reconciliation_id": item.reconciliation_id,
        "journal_line_id": item.journal_line_id,
        "journal_line_reference_id": item.journal_line_reference_id,
        "journal_line_snapshot": item.journal_line_snapshot,
        "cleared_on": item.cleared_on,
        "lifecycle_status": item.lifecycle_status,
        "created_by_kind": item.created_by_kind,
        "created_by_id": item.created_by_id,
        "ended_by_kind": item.ended_by_kind,
        "ended_by_id": item.ended_by_id,
        "ended_at": item.ended_at,
        "end_reason": item.end_reason,
        "created_at": item.created_at,
        "updated_at": item.updated_at,
    })
}

fn serialize_base(recon: &Reconciliation, account: Option<&Account>, period: Option<&Period>) -> Value {
    json!({
        "id": recon.id,
        "account_id": recon.account_id,
        "account_number": account.map(|a| a.number.as_str()),
        "account_name": account.map(|a| a.name.as_str()),
        "period_id": recon.period_id,
        "period_name": period.map(|p| p.name.as_str()),
        "start_date": recon.start_date,
        "end_date": recon.end_date,
        "ending_balance_cents": recon.ending_balance_cents,
        "status": recon.status,
        "source_kind": recon.source_kind,
        "stale_reason": recon.stale_reason,
        "invalidation_reasons": recon.invalidation_reasons,
        "snapshot_at": recon.snapshot_at,
        "snapshot_balance_cents": recon.snapshot_balance_cents,
        "statement_document_id": recon.statement_document_id,
        "completed_at": recon.completed_at,
        "completed_by": recon.completed_by,
        "created_at": recon.created_at,
        "updated_at": recon.updated_at,
    })
}

struct ComputedDetail {
    math: ReconciliationMath,
    cleared_lines: Vec<ReconciliationLineRow>,
    pending_count: usize,
    total_lines_in_range: usize,
    cleared_line_count: usize,
    coverage_pct: u32,
    prior_recon_cleared_lines: usize,
    blockers: Vec<reconciliation::CompletionBlocker>,
}

async fn compute_detail(
    tx: &mut Tx,
    recon: &Reconciliation,
    account: &Account,
) -> Result<ComputedDetail, CommandError> {
    let prior = reconciliations::find_prior_anchor(tx, recon.account_id, recon.end_date, Some(recon.id)).await?;
    let prior_exists = reconciliations::has_any_prior_anchor(tx, recon.account_id, Some(recon.id)).await?;
    let cleared_lines = reconciliations::list_cleared_lines(tx, recon.id).await?;
    let cleared_delta = cleared_lines.iter().fold(Cents::ZERO, |acc, l| {
        acc + reconciliation::line_delta(l.side, l.amount_cents)
    });
    let math = reconciliation::compute_math(
        account.normal_balance,
        prior.as_ref().map(|p| p.ending_balance_cents),
        recon.ending_balance_cents,
        cleared_delta,
    );
    let cov_start = reconciliation::coverage_start_date(prior.as_ref().map(|p| p.end_date));
    let total_lines_in_range = usize::try_from(
        reconciliations::count_lines_in_coverage(tx, recon.account_id, cov_start, recon.end_date).await?,
    )
    .unwrap_or(0);
    let cleared_line_count = cleared_lines.len();
    let coverage_pct = reconciliation::coverage_pct(cleared_line_count, total_lines_in_range);
    let pending_count =
        usize::try_from(reconciliations::count_pending_feed_transactions(tx, recon.account_id, recon.end_date).await?)
            .unwrap_or(0);
    let prior_recon_cleared_lines = usize::try_from(
        reconciliations::count_lines_cleared_in_prior(tx, recon.account_id, recon.id, recon.start_date, recon.end_date)
            .await?,
    )
    .unwrap_or(0);
    let blockers = reconciliation::evaluate_completion_blockers(&CompletionCheckInput {
        status: recon.status,
        difference: math.difference_cents,
        pending_transaction_count: pending_count,
        total_lines_in_range,
        cleared_line_count,
        prior_reconciliation_exists: prior_exists,
    });

    Ok(ComputedDetail {
        math,
        cleared_lines,
        pending_count,
        total_lines_in_range,
        cleared_line_count,
        coverage_pct,
        prior_recon_cleared_lines,
        blockers,
    })
}

fn serialize_detail_record(
    recon: &Reconciliation,
    account: &Account,
    period: &Period,
    detail: &ComputedDetail,
) -> Value {
    let mut obj = serialize_base(recon, Some(account), Some(period));
    if let Some(map) = obj.as_object_mut() {
        map.insert(
            "starting_balance_cents".into(),
            json!(detail.math.starting_balance_cents),
        );
        map.insert("cleared_delta_cents".into(), json!(detail.math.cleared_delta_cents));
        map.insert(
            "computed_ending_balance_cents".into(),
            json!(detail.math.computed_ending_balance_cents),
        );
        map.insert(
            "normalized_ending_balance_cents".into(),
            json!(detail.math.normalized_ending_balance_cents),
        );
        map.insert("difference_cents".into(), json!(detail.math.difference_cents));
        map.insert("balanced".into(), json!(detail.math.balanced));
        map.insert("credit_normal".into(), json!(detail.math.credit_normal));
        map.insert("pending_transaction_count".into(), json!(detail.pending_count));
        map.insert("total_lines".into(), json!(detail.total_lines_in_range));
        map.insert("cleared_lines".into(), json!(detail.cleared_line_count));
        map.insert("coverage_pct".into(), json!(detail.coverage_pct));
        map.insert(
            "prior_recon_cleared_lines".into(),
            json!(detail.prior_recon_cleared_lines),
        );
        map.insert("complete_blocked".into(), json!(!detail.blockers.is_empty()));
        map.insert("complete_blockers".into(), json!(detail.blockers));
    }
    obj
}

// ── Command handlers ─────────────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListInput {
    #[serde(default)]
    account_id: Option<Uuid>,
    #[serde(default)]
    period_id: Option<Uuid>,
    #[serde(default)]
    status: Option<ReconciliationStatus>,
}

async fn list(cx: &mut Cx<'_>, input: ListInput) -> Result<Value, CommandError> {
    let rows = reconciliations::list(&mut cx.tx, input.account_id, input.period_id, input.status).await?;
    let account_ids: Vec<Uuid> = rows
        .iter()
        .map(|r| r.account_id)
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let acct_map: HashMap<Uuid, Account> = if account_ids.is_empty() {
        HashMap::new()
    } else {
        accounts::get_many_by_ids(&mut cx.tx, &account_ids)
            .await?
            .into_iter()
            .map(|a| (a.id, a))
            .collect()
    };
    let period_map: HashMap<Uuid, Period> = periods::list(&mut cx.tx, None)
        .await?
        .into_iter()
        .map(|p| (p.id, p))
        .collect();

    let out: Vec<Value> = rows
        .iter()
        .map(|r| serialize_base(r, acct_map.get(&r.account_id), period_map.get(&r.period_id)))
        .collect();
    Ok(json!({ "reconciliations": out }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ById {
    id: Uuid,
}

async fn get(cx: &mut Cx<'_>, input: ById) -> Result<Value, CommandError> {
    let recon = reconciliations::get(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("reconciliation"))?;
    let account = accounts::get_by_id(&mut cx.tx, recon.account_id)
        .await?
        .ok_or(CommandError::NotFound("account"))?;
    let period = periods::get(&mut cx.tx, recon.period_id)
        .await?
        .ok_or(CommandError::NotFound("period"))?;

    let detail = compute_detail(&mut cx.tx, &recon, &account).await?;
    let uncleared =
        reconciliations::list_candidate_lines(&mut cx.tx, recon.account_id, recon.end_date, Some(recon.id), true)
            .await?;
    let pending = reconciliations::list_pending_feed_transactions(&mut cx.tx, recon.account_id, recon.end_date).await?;
    let history = reconciliations::list_item_history(&mut cx.tx, recon.id).await?;

    Ok(json!({
        "reconciliation": serialize_detail_record(&recon, &account, &period, &detail),
        "cleared_lines": detail.cleared_lines.iter().map(serialize_line).collect::<Vec<_>>(),
        "uncleared_lines": uncleared.iter().map(serialize_line).collect::<Vec<_>>(),
        "pending_transactions": pending,
        "item_history": history.iter().map(serialize_item).collect::<Vec<_>>(),
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StatusInput {}

async fn status(cx: &mut Cx<'_>, _input: StatusInput) -> Result<Value, CommandError> {
    let rows = reconciliations::list_reconciliation_status(&mut cx.tx).await?;
    let accounts_json: Vec<Value> = rows
        .into_iter()
        .map(|r| {
            json!({
                "account": format!("{} {}", r.account_number, r.account_name),
                "account_id": r.account_id,
                "account_number": r.account_number,
                "account_name": r.account_name,
                "account_type": r.account_type,
                "sub_type": r.sub_type,
                "credit_normal": r.normal_balance == visibooks_domain::account::NormalBalance::Credit,
                "has_feed_account": r.has_feed_account,
                "book_balance_cents": r.book_balance_cents,
                "book_balance_minor": r.book_balance_cents,
                "last_reconciled_through": r.last_reconciled_through,
                "last_statement_balance_cents": r.last_statement_balance_cents,
                "last_statement_balance_minor": r.last_statement_balance_cents,
                "pending_transaction_count": r.pending_transaction_count,
                "active_draft_id": r.active_draft_id,
                "invalidated_count": r.invalidated_count,
            })
        })
        .collect();
    Ok(json!({ "accounts": accounts_json }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateInput {
    account_id: Uuid,
    #[serde(default)]
    period_id: Option<Uuid>,
    #[serde(default)]
    start_date: Option<NaiveDate>,
    end_date: NaiveDate,
    ending_balance_cents: i64,
    #[serde(default)]
    source_kind: Option<ReconciliationSourceKind>,
    #[serde(default)]
    snapshot_at: Option<DateTime<Utc>>,
    #[serde(default)]
    snapshot_balance_cents: Option<i64>,
}

async fn ensure_account_reconcilable(tx: &mut Tx, account: &Account) -> Result<(), CommandError> {
    let has_feed = reconciliations::account_has_feed(tx, account.id).await?;
    if !reconciliation::is_reconcilable_account(account.active, account.account_type, account.sub_type, has_feed) {
        return Err(CommandError::refused(
            ReconciliationError::AccountNotReconcilable.code(),
            format!(
                "account {} ({}) is not a reconcilable bank, cash, credit card, or feed-backed account",
                account.number, account.name
            ),
        ));
    }
    Ok(())
}

async fn create(cx: &mut Cx<'_>, input: CreateInput) -> Result<Value, CommandError> {
    let account = accounts::get_by_id(&mut cx.tx, input.account_id)
        .await?
        .ok_or(CommandError::NotFound("account"))?;
    ensure_account_reconcilable(&mut cx.tx, &account).await?;

    let period = match input.period_id {
        Some(pid) => {
            let p = periods::get(&mut cx.tx, pid)
                .await?
                .ok_or(CommandError::NotFound("period"))?;
            if p.status != PeriodStatus::Open {
                return Err(CommandError::refused(
                    "period_locked",
                    format!("period '{}' ({} to {}) is not open", p.name, p.start_date, p.end_date),
                ));
            }
            p
        }
        None => period_cmd::find_or_create_open_period_for_date(cx, input.end_date).await?,
    };

    let start_date = input.start_date.unwrap_or(period.start_date);
    reconciliation::validate_dates(start_date, input.end_date).map_err(map_domain_err)?;

    let created = reconciliations::create(
        &mut cx.tx,
        cx.company_id,
        NewReconciliation {
            account_id: account.id,
            period_id: period.id,
            start_date,
            end_date: input.end_date,
            ending_balance_cents: Cents(input.ending_balance_cents),
            source_kind: input.source_kind.unwrap_or_default(),
            snapshot_at: input.snapshot_at,
            snapshot_balance_cents: input.snapshot_balance_cents.map(Cents),
        },
        cx.now,
    )
    .await
    .map_err(map_write_err)?;

    cx.emit(
        "reconciliation.created",
        Some(created.id),
        json!({
            "reconciliation_id": created.id,
            "account_id": created.account_id,
            "period_id": created.period_id,
            "start_date": created.start_date,
            "end_date": created.end_date,
            "ending_balance_cents": created.ending_balance_cents,
            "source_kind": created.source_kind,
        }),
    )
    .await?;

    let detail = compute_detail(&mut cx.tx, &created, &account).await?;
    Ok(json!({
        "reconciliation": serialize_detail_record(&created, &account, &period, &detail),
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateInput {
    id: Uuid,
    #[serde(default)]
    start_date: Option<NaiveDate>,
    #[serde(default)]
    end_date: Option<NaiveDate>,
    #[serde(default)]
    ending_balance_cents: Option<i64>,
    #[serde(default)]
    source_kind: Option<ReconciliationSourceKind>,
    #[serde(default)]
    snapshot_at: Option<Option<DateTime<Utc>>>,
    #[serde(default)]
    snapshot_balance_cents: Option<Option<i64>>,
}

async fn update(cx: &mut Cx<'_>, input: UpdateInput) -> Result<Value, CommandError> {
    let before = reconciliations::get_for_update(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("reconciliation"))?;
    reconciliation::can_modify_draft(before.status).map_err(map_domain_err)?;

    let start_date = input.start_date.unwrap_or(before.start_date);
    let end_date = input.end_date.unwrap_or(before.end_date);
    reconciliation::validate_dates(start_date, end_date).map_err(map_domain_err)?;

    let ending_balance_cents = input
        .ending_balance_cents
        .map(Cents)
        .unwrap_or(before.ending_balance_cents);
    let source_kind = input.source_kind.unwrap_or(before.source_kind);
    let snapshot_at = input.snapshot_at.unwrap_or(before.snapshot_at);
    let snapshot_balance_cents = match input.snapshot_balance_cents {
        Some(opt) => opt.map(Cents),
        None => before.snapshot_balance_cents,
    };

    if start_date == before.start_date
        && end_date == before.end_date
        && ending_balance_cents == before.ending_balance_cents
        && source_kind == before.source_kind
        && snapshot_at == before.snapshot_at
        && snapshot_balance_cents == before.snapshot_balance_cents
    {
        return Err(CommandError::NoChange("reconciliation.update"));
    }

    let updated = reconciliations::update_draft(
        &mut cx.tx,
        before.id,
        UpdateReconciliation {
            start_date,
            end_date,
            ending_balance_cents,
            source_kind,
            snapshot_at,
            snapshot_balance_cents,
        },
        cx.now,
    )
    .await
    .map_err(map_write_err)?
    .ok_or(CommandError::NotFound("reconciliation"))?;

    let account = accounts::get_by_id(&mut cx.tx, updated.account_id)
        .await?
        .ok_or(CommandError::NotFound("account"))?;
    let period = periods::get(&mut cx.tx, updated.period_id)
        .await?
        .ok_or(CommandError::NotFound("period"))?;

    cx.emit(
        "reconciliation.updated",
        Some(updated.id),
        json!({
            "reconciliation_id": updated.id,
            "from": {
                "start_date": before.start_date,
                "end_date": before.end_date,
                "ending_balance_cents": before.ending_balance_cents,
                "source_kind": before.source_kind,
            },
            "to": {
                "start_date": updated.start_date,
                "end_date": updated.end_date,
                "ending_balance_cents": updated.ending_balance_cents,
                "source_kind": updated.source_kind,
            },
        }),
    )
    .await?;

    let detail = compute_detail(&mut cx.tx, &updated, &account).await?;
    Ok(json!({
        "reconciliation": serialize_detail_record(&updated, &account, &period, &detail),
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ToggleLineInput {
    id: Uuid,
    journal_line_id: Uuid,
    #[serde(default)]
    cleared_on: Option<NaiveDate>,
}

async fn toggle_line(cx: &mut Cx<'_>, input: ToggleLineInput) -> Result<Value, CommandError> {
    let recon = reconciliations::get_for_update(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("reconciliation"))?;
    reconciliation::can_modify_draft(recon.status).map_err(map_domain_err)?;

    let (actor_kind, actor_id) = actor_attribution(cx.actor);

    if let Some(existing) =
        reconciliations::find_active_item_for_line_in_recon(&mut cx.tx, recon.id, input.journal_line_id).await?
    {
        let ended = reconciliations::end_item(
            &mut cx.tx,
            existing.id,
            ReconciliationItemLifecycle::Reversed,
            actor_kind,
            actor_id,
            "manually_uncleared",
            false,
            cx.now,
        )
        .await?
        .ok_or(CommandError::NotFound("reconciliation_item"))?;

        cx.emit(
            "reconciliation.line_toggled",
            Some(recon.id),
            json!({
                "reconciliation_id": recon.id,
                "journal_line_id": input.journal_line_id,
                "toggled": false,
                "item_id": ended.id,
                "end_reason": ended.end_reason,
            }),
        )
        .await?;

        let account = accounts::get_by_id(&mut cx.tx, recon.account_id)
            .await?
            .ok_or(CommandError::NotFound("account"))?;
        let detail = compute_detail(&mut cx.tx, &recon, &account).await?;
        return Ok(json!({
            "toggled": false,
            "reconciliation_id": recon.id,
            "journal_line_id": input.journal_line_id,
            "item": serialize_item(&ended),
            "starting_balance_cents": detail.math.starting_balance_cents,
            "cleared_delta_cents": detail.math.cleared_delta_cents,
            "computed_ending_balance_cents": detail.math.computed_ending_balance_cents,
            "difference_cents": detail.math.difference_cents,
            "balanced": detail.math.balanced,
        }));
    }

    let line = reconciliations::get_line_for_reconciliation(&mut cx.tx, input.journal_line_id)
        .await?
        .ok_or(CommandError::NotFound("journal_line"))?;

    if line.account_id != recon.account_id {
        return Err(CommandError::refused(
            "line_account_mismatch",
            "journal line account must match reconciliation account",
        ));
    }
    if line.entry_status != EntryStatus::Posted {
        return Err(CommandError::refused(
            "line_not_posted",
            "only lines from posted journal entries can be cleared",
        ));
    }
    if line.entry_type == EntryType::Reversing {
        return Err(CommandError::refused(
            "reversing_entry_not_reconcilable",
            "lines from reversing entries cannot be cleared in a reconciliation",
        ));
    }
    if line.entry_date > recon.end_date {
        return Err(CommandError::refused(
            "line_after_end_date",
            format!(
                "journal line date {} is after reconciliation end_date {}",
                line.entry_date, recon.end_date
            ),
        ));
    }

    let mut released_from: Option<Uuid> = None;
    if let Some(owner) = reconciliations::find_active_item_owner(&mut cx.tx, line.id).await? {
        match owner.reconciliation_status {
            ReconciliationStatus::Completed | ReconciliationStatus::Invalidated => {
                return Err(CommandError::ConflictWith {
                    code: "line_already_reconciled",
                    detail: format!(
                        "journal line {} is already cleared by {} reconciliation {}",
                        line.id, owner.reconciliation_status, owner.reconciliation_id
                    ),
                    extra: Map::new(),
                });
            }
            ReconciliationStatus::Draft => {
                // An earlier-period reconciliation takes ownership from a later-period
                // draft, keeping an audit trail on the later draft instead of blocking.
                if owner.reconciliation_end_date > recon.end_date {
                    reconciliations::end_item(
                        &mut cx.tx,
                        owner.item_id,
                        ReconciliationItemLifecycle::Reversed,
                        actor_kind,
                        actor_id,
                        "claimed_by_earlier_reconciliation",
                        false,
                        cx.now,
                    )
                    .await?;
                    released_from = Some(owner.reconciliation_id);
                } else {
                    return Err(CommandError::ConflictWith {
                        code: "line_already_claimed",
                        detail: format!(
                            "journal line {} is already cleared by draft reconciliation {}",
                            line.id, owner.reconciliation_id
                        ),
                        extra: Map::new(),
                    });
                }
            }
            ReconciliationStatus::Voided => {
                // Defensive: voided reconciliations have no active items; release if encountered.
                reconciliations::end_item(
                    &mut cx.tx,
                    owner.item_id,
                    ReconciliationItemLifecycle::Voided,
                    actor_kind,
                    actor_id,
                    "reconciliation_voided",
                    false,
                    cx.now,
                )
                .await?;
            }
        }
    }

    let snapshot = build_line_snapshot(&line);
    let item = reconciliations::insert_item(
        &mut cx.tx,
        cx.company_id,
        NewReconciliationItem {
            reconciliation_id: recon.id,
            journal_line_id: line.id,
            journal_line_snapshot: &snapshot,
            cleared_on: input.cleared_on.or(Some(line.entry_date)),
            created_by_kind: actor_kind,
            created_by_id: actor_id,
            mutation_decision_id: cx.mutation_decision_id,
            evidence: &json!({}),
        },
        cx.now,
    )
    .await
    .map_err(map_write_err)?;

    cx.emit(
        "reconciliation.line_toggled",
        Some(recon.id),
        json!({
            "reconciliation_id": recon.id,
            "journal_line_id": line.id,
            "toggled": true,
            "item_id": item.id,
            "released_from_reconciliation_id": released_from,
        }),
    )
    .await?;

    let account = accounts::get_by_id(&mut cx.tx, recon.account_id)
        .await?
        .ok_or(CommandError::NotFound("account"))?;
    let detail = compute_detail(&mut cx.tx, &recon, &account).await?;
    Ok(json!({
        "toggled": true,
        "reconciliation_id": recon.id,
        "journal_line_id": line.id,
        "item": serialize_item(&item),
        "released_from_reconciliation_id": released_from,
        "starting_balance_cents": detail.math.starting_balance_cents,
        "cleared_delta_cents": detail.math.cleared_delta_cents,
        "computed_ending_balance_cents": detail.math.computed_ending_balance_cents,
        "difference_cents": detail.math.difference_cents,
        "balanced": detail.math.balanced,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DraftInput {
    #[serde(default)]
    account_id: Option<Uuid>,
    #[serde(default)]
    account_number: Option<String>,
    end_date: NaiveDate,
    ending_balance_cents: i64,
    #[serde(default)]
    journal_line_ids: Option<Vec<Uuid>>,
}

async fn resolve_account_for_draft(
    tx: &mut Tx,
    account_id: Option<Uuid>,
    account_number: Option<&str>,
) -> Result<Account, CommandError> {
    match (account_id, account_number) {
        (Some(_), Some(_)) => Err(CommandError::Invalid(
            "provide either account_id or account_number, not both".into(),
        )),
        (None, None) => Err(CommandError::Invalid(
            "provide either account_id or account_number".into(),
        )),
        (Some(id), None) => accounts::get_by_id(tx, id)
            .await?
            .ok_or(CommandError::NotFound("account")),
        (None, Some(num)) => {
            let trimmed = num.trim();
            if trimmed.is_empty() {
                return Err(CommandError::Invalid("account_number cannot be blank".into()));
            }
            accounts::get_by_number(tx, trimmed)
                .await?
                .ok_or(CommandError::NotFound("account"))
        }
    }
}

async fn draft(cx: &mut Cx<'_>, input: DraftInput) -> Result<Value, CommandError> {
    let account = resolve_account_for_draft(&mut cx.tx, input.account_id, input.account_number.as_deref()).await?;
    ensure_account_reconcilable(&mut cx.tx, &account).await?;

    // Check whether a closed period already covers end_date before anything else.
    let existing_period = periods::find_covering_date(&mut cx.tx, input.end_date).await?;
    if let Some(ref p) = existing_period
        && p.status != PeriodStatus::Open
    {
        return Err(CommandError::refused(
            "period_locked",
            format!("the period covering {} ('{}') is not open", input.end_date, p.name),
        ));
    }

    // Refuse if a completed or invalidated reconciliation already covers or postdates end_date.
    if let Some(blocking) = reconciliations::find_blocking_later_or_same(&mut cx.tx, account.id, input.end_date).await?
    {
        if blocking.end_date > input.end_date {
            return Err(CommandError::ConflictWith {
                code: "later_reconciliation_exists",
                detail: format!(
                    "a later {} reconciliation already exists for this account through {}",
                    blocking.status, blocking.end_date
                ),
                extra: Map::new(),
            });
        }
        return Err(CommandError::ConflictWith {
            code: "already_reconciled",
            detail: format!("a {} reconciliation already covers {}", blocking.status, input.end_date),
            extra: Map::new(),
        });
    }

    let existing_in_period = match existing_period.as_ref() {
        Some(p) => reconciliations::find_non_voided_in_period(&mut cx.tx, account.id, p.id).await?,
        None => None,
    };
    if let Some(ref existing) = existing_in_period
        && existing.status != ReconciliationStatus::Draft
    {
        return Err(CommandError::ConflictWith {
            code: "reconciliation_exists_in_period",
            detail: format!(
                "a {} reconciliation already exists for period '{}'",
                existing.status,
                existing_period.as_ref().map(|p| p.name.as_str()).unwrap_or("")
            ),
            extra: Map::new(),
        });
    }

    let existing_draft = match reconciliations::find_draft_by_end_date(&mut cx.tx, account.id, input.end_date).await? {
        Some(d) => Some(d),
        None => existing_in_period.filter(|r| r.status == ReconciliationStatus::Draft),
    };

    let candidates = reconciliations::list_candidate_lines(
        &mut cx.tx,
        account.id,
        input.end_date,
        existing_draft.as_ref().map(|r| r.id),
        false,
    )
    .await?;
    let candidate_by_id: HashMap<Uuid, &ReconciliationLineRow> = candidates.iter().map(|l| (l.id, l)).collect();

    let existing_cleared_items = match existing_draft.as_ref() {
        Some(d) => reconciliations::list_active_items(&mut cx.tx, d.id).await?,
        None => Vec::new(),
    };
    let existing_cleared_ids: Vec<Uuid> = existing_cleared_items
        .iter()
        .filter_map(|i| i.journal_line_id)
        .collect();

    let effective_line_ids: Vec<Uuid> = match input.journal_line_ids {
        Some(requested) => {
            // Preserve order while deduplicating.
            let mut seen = HashSet::new();
            let mut deduped = Vec::with_capacity(requested.len());
            for lid in requested {
                if seen.insert(lid) {
                    deduped.push(lid);
                }
            }
            let invalid_ids: Vec<Uuid> = deduped
                .iter()
                .copied()
                .filter(|lid| !candidate_by_id.contains_key(lid))
                .collect();
            if !invalid_ids.is_empty() {
                let mut extra = Map::new();
                extra.insert("invalid_journal_line_ids".into(), json!(invalid_ids));
                return Err(CommandError::ConflictWith {
                    code: "invalid_journal_line_ids",
                    detail: format!(
                        "journal line ids not eligible for this reconciliation: {}",
                        invalid_ids.iter().map(Uuid::to_string).collect::<Vec<_>>().join(", ")
                    ),
                    extra,
                });
            }
            deduped
        }
        None => existing_cleared_ids
            .iter()
            .copied()
            .filter(|lid| candidate_by_id.contains_key(lid))
            .collect(),
    };

    let existing_set: HashSet<Uuid> = existing_cleared_ids.iter().copied().collect();
    let effective_set: HashSet<Uuid> = effective_line_ids.iter().copied().collect();
    let would_add_ids: Vec<Uuid> = effective_line_ids
        .iter()
        .copied()
        .filter(|id| !existing_set.contains(id))
        .collect();
    let would_remove_ids: Vec<Uuid> = existing_cleared_ids
        .iter()
        .copied()
        .filter(|id| !effective_set.contains(id))
        .collect();

    // Ensure open period exists for end_date (in preview mode the whole tx rolls back).
    let period = match existing_period {
        Some(p) => p,
        None => period_cmd::find_or_create_open_period_for_date(cx, input.end_date).await?,
    };

    let (actor_kind, actor_id) = actor_attribution(cx.actor);

    let (recon, created) = match existing_draft {
        Some(existing) => {
            let locked = reconciliations::get_for_update(&mut cx.tx, existing.id)
                .await?
                .ok_or(CommandError::NotFound("reconciliation"))?;
            let start_date = locked.start_date.min(input.end_date);
            let updated = reconciliations::update_draft(
                &mut cx.tx,
                locked.id,
                UpdateReconciliation {
                    start_date,
                    end_date: input.end_date,
                    ending_balance_cents: Cents(input.ending_balance_cents),
                    source_kind: locked.source_kind,
                    snapshot_at: locked.snapshot_at,
                    snapshot_balance_cents: locked.snapshot_balance_cents,
                },
                cx.now,
            )
            .await
            .map_err(map_write_err)?
            .ok_or(CommandError::NotFound("reconciliation"))?;
            (updated, false)
        }
        None => {
            let start_date = period.start_date.min(input.end_date);
            let created_row = reconciliations::create(
                &mut cx.tx,
                cx.company_id,
                NewReconciliation {
                    account_id: account.id,
                    period_id: period.id,
                    start_date,
                    end_date: input.end_date,
                    ending_balance_cents: Cents(input.ending_balance_cents),
                    source_kind: ReconciliationSourceKind::Manual,
                    snapshot_at: None,
                    snapshot_balance_cents: None,
                },
                cx.now,
            )
            .await
            .map_err(map_write_err)?;
            (created_row, true)
        }
    };

    // Reverse removed items instead of deleting them.
    let remove_set: HashSet<Uuid> = would_remove_ids.iter().copied().collect();
    for item in &existing_cleared_items {
        if let Some(lid) = item.journal_line_id
            && remove_set.contains(&lid)
        {
            reconciliations::end_item(
                &mut cx.tx,
                item.id,
                ReconciliationItemLifecycle::Reversed,
                actor_kind,
                actor_id,
                "agent_draft_updated",
                false,
                cx.now,
            )
            .await?;
        }
    }

    // Insert newly added items, releasing from any later draft if needed.
    for lid in &would_add_ids {
        let line = candidate_by_id
            .get(lid)
            .copied()
            .ok_or(CommandError::NotFound("journal_line"))?;
        if let Some(owner) = reconciliations::find_active_item_owner(&mut cx.tx, *lid).await?
            && owner.reconciliation_id != recon.id
        {
            if owner.reconciliation_status == ReconciliationStatus::Draft
                && owner.reconciliation_end_date > recon.end_date
            {
                reconciliations::end_item(
                    &mut cx.tx,
                    owner.item_id,
                    ReconciliationItemLifecycle::Reversed,
                    actor_kind,
                    actor_id,
                    "claimed_by_earlier_reconciliation",
                    false,
                    cx.now,
                )
                .await?;
            } else {
                return Err(CommandError::ConflictWith {
                    code: "line_already_claimed",
                    detail: format!(
                        "journal line {} is already cleared by {} reconciliation {}",
                        lid, owner.reconciliation_status, owner.reconciliation_id
                    ),
                    extra: Map::new(),
                });
            }
        }
        let snapshot = build_line_snapshot(line);
        reconciliations::insert_item(
            &mut cx.tx,
            cx.company_id,
            NewReconciliationItem {
                reconciliation_id: recon.id,
                journal_line_id: line.id,
                journal_line_snapshot: &snapshot,
                cleared_on: Some(line.entry_date),
                created_by_kind: actor_kind,
                created_by_id: actor_id,
                mutation_decision_id: cx.mutation_decision_id,
                evidence: &json!({}),
            },
            cx.now,
        )
        .await
        .map_err(map_write_err)?;
    }

    let detail = compute_detail(&mut cx.tx, &recon, &account).await?;
    let cleared_ids: Vec<Uuid> = reconciliations::list_active_items(&mut cx.tx, recon.id)
        .await?
        .into_iter()
        .filter_map(|i| i.journal_line_id)
        .collect();
    let action = if created { "create" } else { "update" };

    cx.emit(
        "reconciliation.drafted",
        Some(recon.id),
        json!({
            "reconciliation_id": recon.id,
            "account_id": account.id,
            "period_id": period.id,
            "end_date": recon.end_date,
            "ending_balance_cents": recon.ending_balance_cents,
            "action": action,
            "cleared_count": cleared_ids.len(),
            "added_line_ids": would_add_ids,
            "removed_line_ids": would_remove_ids,
            "difference_cents": detail.math.difference_cents,
        }),
    )
    .await?;

    let mut out = json!({
        "dry_run": cx.preview,
        "action": action,
        "reconciliation_id": recon.id,
        "status": recon.status,
        "account": {
            "id": account.id,
            "number": account.number,
            "name": account.name,
            "sub_type": account.sub_type,
        },
        "period": {
            "id": period.id,
            "name": period.name,
        },
        "start_date": recon.start_date,
        "end_date": recon.end_date,
        "existing_cleared_line_ids": existing_cleared_ids,
        "cleared_journal_line_ids": cleared_ids,
        "selected_journal_line_ids": effective_line_ids,
        "added_line_ids": would_add_ids,
        "removed_line_ids": would_remove_ids,
        "would_add_line_ids": would_add_ids,
        "would_remove_line_ids": would_remove_ids,
        "starting_balance_cents": detail.math.starting_balance_cents,
        "ending_balance_cents": recon.ending_balance_cents,
        "cleared_delta_cents": detail.math.cleared_delta_cents,
        "computed_ending_balance_cents": detail.math.computed_ending_balance_cents,
        "difference_cents": detail.math.difference_cents,
        "balanced": detail.math.balanced,
        "credit_normal": detail.math.credit_normal,
        "pending_transaction_count": detail.pending_count,
        "coverage_pct": detail.coverage_pct,
        "complete_blocked": !detail.blockers.is_empty(),
        "complete_blockers": detail.blockers,
        "uncleared_lines": candidates.iter().map(serialize_line).collect::<Vec<_>>(),
    });
    if cx.preview
        && let Some(map) = out.as_object_mut()
    {
        map.insert(
            "existing_reconciliation_id".into(),
            if created { Value::Null } else { json!(recon.id) },
        );
    }
    Ok(out)
}

async fn complete(cx: &mut Cx<'_>, input: ById) -> Result<Value, CommandError> {
    let recon = reconciliations::get_for_update(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("reconciliation"))?;
    let account = accounts::get_by_id(&mut cx.tx, recon.account_id)
        .await?
        .ok_or(CommandError::NotFound("account"))?;
    let period = periods::get(&mut cx.tx, recon.period_id)
        .await?
        .ok_or(CommandError::NotFound("period"))?;

    let detail = compute_detail(&mut cx.tx, &recon, &account).await?;
    if let Some(first) = detail.blockers.first() {
        let messages: Vec<&str> = detail.blockers.iter().map(|b| b.message.as_str()).collect();
        return Err(CommandError::refused(first.code, messages.join("; ")));
    }

    let completed = reconciliations::mark_completed(&mut cx.tx, recon.id, actor_person_id(cx.actor), cx.now)
        .await?
        .ok_or(CommandError::NotFound("reconciliation"))?;

    cx.emit(
        "reconciliation.completed",
        Some(completed.id),
        json!({
            "reconciliation_id": completed.id,
            "account_id": completed.account_id,
            "account_name": account.name,
            "period_id": completed.period_id,
            "period_name": period.name,
            "end_date": completed.end_date,
            "ending_balance_cents": completed.ending_balance_cents,
            "completed_at": completed.completed_at,
            "completed_by": completed.completed_by,
        }),
    )
    .await?;

    let after_detail = compute_detail(&mut cx.tx, &completed, &account).await?;
    Ok(json!({
        "reconciliation": serialize_detail_record(&completed, &account, &period, &after_detail),
    }))
}

async fn void_reconciliation(cx: &mut Cx<'_>, input: ById) -> Result<Value, CommandError> {
    let recon = reconciliations::get_for_update(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("reconciliation"))?;

    let later_exists = reconciliations::later_anchor_exists(&mut cx.tx, recon.account_id, recon.end_date).await?;
    reconciliation::can_void(recon.status, later_exists).map_err(map_domain_err)?;

    let (actor_kind, actor_id) = actor_attribution(cx.actor);
    let voided_items = reconciliations::void_all_active_items(
        &mut cx.tx,
        recon.id,
        actor_kind,
        actor_id,
        "reconciliation_voided",
        cx.now,
    )
    .await?;

    let voided = reconciliations::mark_voided(&mut cx.tx, recon.id, cx.now)
        .await?
        .ok_or(CommandError::NotFound("reconciliation"))?;

    let period_before = periods::get_for_update(&mut cx.tx, voided.period_id)
        .await?
        .ok_or(CommandError::NotFound("period"))?;

    let mut period_reopened = false;
    let mut period_after = period_before.clone();
    let mut invalidated_others = Vec::new();
    if period_before.status == PeriodStatus::Closed {
        period_after = periods::set_status(&mut cx.tx, period_before.id, PeriodStatus::Open, cx.now)
            .await?
            .ok_or(CommandError::NotFound("period"))?;
        period_reopened = true;
        invalidated_others = invalidate_on_period_reopen(cx, &period_after).await?;
        cx.emit(
            "period.reopened",
            Some(period_after.id),
            json!({
                "name": period_after.name,
                "start_date": period_after.start_date,
                "end_date": period_after.end_date,
                "triggered_by_reconciliation_void_id": voided.id,
                "invalidated_reconciliation_count": invalidated_others.len(),
            }),
        )
        .await?;
        crate::notifications::enqueue_period_reopened_in_tx(
            cx,
            period_after.id,
            &period_after.name,
            period_after.start_date,
            period_after.end_date,
        )
        .await?;
    }

    let account = accounts::get_by_id(&mut cx.tx, voided.account_id)
        .await?
        .ok_or(CommandError::NotFound("account"))?;

    cx.emit(
        "reconciliation.voided",
        Some(voided.id),
        json!({
            "reconciliation_id": voided.id,
            "account_id": voided.account_id,
            "period_id": voided.period_id,
            "voided_item_count": voided_items,
            "period_reopened": period_reopened,
        }),
    )
    .await?;

    Ok(json!({
        "reconciliation": serialize_base(&voided, Some(&account), Some(&period_after)),
        "voided_item_count": voided_items,
        "period_reopened": period_reopened,
        "period": period_after,
        "invalidated_other_reconciliations": invalidated_others,
    }))
}

async fn delete_or_abandon(cx: &mut Cx<'_>, input: ById) -> Result<Value, CommandError> {
    let recon = reconciliations::get_for_update(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("reconciliation"))?;
    reconciliation::can_modify_draft(recon.status).map_err(map_domain_err)?;

    let account = accounts::get_by_id(&mut cx.tx, recon.account_id)
        .await?
        .ok_or(CommandError::NotFound("account"))?;
    let period = periods::get(&mut cx.tx, recon.period_id)
        .await?
        .ok_or(CommandError::NotFound("period"))?;

    if reconciliations::has_any_items(&mut cx.tx, recon.id).await? {
        let (actor_kind, actor_id) = actor_attribution(cx.actor);
        let voided_items = reconciliations::void_all_active_items(
            &mut cx.tx,
            recon.id,
            actor_kind,
            actor_id,
            "reconciliation_abandoned",
            cx.now,
        )
        .await?;
        let abandoned = reconciliations::mark_voided(&mut cx.tx, recon.id, cx.now)
            .await?
            .ok_or(CommandError::NotFound("reconciliation"))?;

        cx.emit(
            "reconciliation.abandoned",
            Some(abandoned.id),
            json!({
                "reconciliation_id": abandoned.id,
                "account_id": abandoned.account_id,
                "period_id": abandoned.period_id,
                "voided_item_count": voided_items,
            }),
        )
        .await?;

        return Ok(json!({
            "reconciliation": serialize_base(&abandoned, Some(&account), Some(&period)),
            "abandoned": true,
            "deleted": false,
            "voided_item_count": voided_items,
        }));
    }

    reconciliations::delete(&mut cx.tx, recon.id).await?;
    cx.emit(
        "reconciliation.deleted",
        Some(recon.id),
        json!({
            "reconciliation_id": recon.id,
            "account_id": recon.account_id,
            "period_id": recon.period_id,
        }),
    )
    .await?;

    Ok(json!({
        "reconciliation": serialize_base(&recon, Some(&account), Some(&period)),
        "abandoned": false,
        "deleted": true,
    }))
}

async fn restart(cx: &mut Cx<'_>, input: ById) -> Result<Value, CommandError> {
    let before = reconciliations::get_for_update(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("reconciliation"))?;
    reconciliation::can_restart(before.status).map_err(map_domain_err)?;

    let restarted = reconciliations::mark_restarted(&mut cx.tx, before.id, cx.now)
        .await
        .map_err(map_write_err)?
        .ok_or(CommandError::NotFound("reconciliation"))?;

    let account = accounts::get_by_id(&mut cx.tx, restarted.account_id)
        .await?
        .ok_or(CommandError::NotFound("account"))?;
    let period = periods::get(&mut cx.tx, restarted.period_id)
        .await?
        .ok_or(CommandError::NotFound("period"))?;

    cx.emit(
        "reconciliation.restarted",
        Some(restarted.id),
        json!({
            "reconciliation_id": restarted.id,
            "account_id": restarted.account_id,
            "period_id": restarted.period_id,
            "previous_status": before.status,
        }),
    )
    .await?;

    let detail = compute_detail(&mut cx.tx, &restarted, &account).await?;
    Ok(json!({
        "reconciliation": serialize_detail_record(&restarted, &account, &period, &detail),
    }))
}

// ── Event-driven invalidation & lifecycle hooks ──────────────────────────────

/// Invalidates completed reconciliations (and appends reasons on already-
/// invalidated ones) affected when a posted journal entry is reversed.
///
/// Called inside the reversal transaction from `journal::apply_reversal_side_effects`.
pub(crate) async fn invalidate_on_journal_reversal(
    cx: &mut Cx<'_>,
    original_entry_id: Uuid,
    original_entry_date: NaiveDate,
    reversal_entry_id: Uuid,
) -> Result<Vec<Uuid>, CommandError> {
    let affected = reconciliations::find_reconciliations_affected_by_reversed_entry(
        &mut cx.tx,
        original_entry_id,
        original_entry_date,
    )
    .await?;

    let mut invalidated_ids = Vec::new();
    for recon in affected {
        let mut reasons = recon.invalidation_reasons.clone();
        let added = reconciliation::append_invalidation_reason(
            &mut reasons,
            InvalidationReason {
                code: StaleReason::EntryReversed,
                detail: format!(
                    "Journal entry {original_entry_id} (dated {original_entry_date}) was reversed by {reversal_entry_id}"
                ),
                recorded_at: cx.now,
                journal_entry_id: Some(original_entry_id),
                period_id: None,
            },
        );
        if recon.status == ReconciliationStatus::Completed || added {
            let primary = recon.stale_reason.unwrap_or(StaleReason::EntryReversed);
            reconciliations::mark_invalidated(&mut cx.tx, recon.id, primary, &reasons, cx.now).await?;
            invalidated_ids.push(recon.id);
            cx.emit(
                "reconciliation.invalidated",
                Some(recon.id),
                json!({
                    "reconciliation_id": recon.id,
                    "account_id": recon.account_id,
                    "period_id": recon.period_id,
                    "stale_reason": primary,
                    "reason": StaleReason::EntryReversed,
                    "journal_entry_id": original_entry_id,
                    "reversal_entry_id": reversal_entry_id,
                }),
            )
            .await?;

            let account_name = accounts::get_by_id(&mut cx.tx, recon.account_id)
                .await?
                .map(|a| a.name)
                .unwrap_or_else(|| "Account".to_owned());
            let period_name = periods::get(&mut cx.tx, recon.period_id)
                .await?
                .map(|p| p.name)
                .unwrap_or_else(|| "Period".to_owned());
            crate::notifications::enqueue_recon_invalidated_in_tx(
                cx,
                recon.id,
                recon.account_id,
                &account_name,
                recon.period_id,
                &period_name,
                primary.as_str(),
            )
            .await?;
        }
    }

    Ok(invalidated_ids)
}

/// Lists completed reconciliations that cover `period` (for `period.reopen_impact`).
pub(crate) async fn list_affected_by_period_reopen(
    tx: &mut Tx,
    period: &Period,
) -> Result<Vec<AffectedReconciliationSummary>, CommandError> {
    Ok(reconciliations::find_completed_reconciliations_covering_period(
        tx,
        period.id,
        period.start_date,
        period.end_date,
        false,
    )
    .await?)
}

/// Invalidates every completed reconciliation covering `period` when `period`
/// is reopened, appending a `period_reopened` invalidation reason and emitting
/// `reconciliation.invalidated` for each.
pub(crate) async fn invalidate_on_period_reopen(
    cx: &mut Cx<'_>,
    period: &Period,
) -> Result<Vec<AffectedReconciliationSummary>, CommandError> {
    let affected = reconciliations::find_completed_reconciliations_covering_period(
        &mut cx.tx,
        period.id,
        period.start_date,
        period.end_date,
        true,
    )
    .await?;

    let mut invalidated = Vec::with_capacity(affected.len());
    for mut summary in affected {
        let mut reasons = summary.invalidation_reasons.clone();
        reconciliation::append_invalidation_reason(
            &mut reasons,
            InvalidationReason {
                code: StaleReason::PeriodReopened,
                detail: format!(
                    "Period '{}' ({} to {}) was reopened",
                    period.name, period.start_date, period.end_date
                ),
                recorded_at: cx.now,
                journal_entry_id: None,
                period_id: Some(period.id),
            },
        );
        let primary = summary.stale_reason.unwrap_or(StaleReason::PeriodReopened);
        reconciliations::mark_invalidated(&mut cx.tx, summary.id, primary, &reasons, cx.now).await?;
        summary.stale_reason = Some(primary);
        summary.invalidation_reasons = reasons;

        cx.emit(
            "reconciliation.invalidated",
            Some(summary.id),
            json!({
                "reconciliation_id": summary.id,
                "account_id": summary.account_id,
                "account_name": summary.account_name,
                "period_id": summary.period_id,
                "reopened_period_id": period.id,
                "stale_reason": primary,
            }),
        )
        .await?;

        crate::notifications::enqueue_recon_invalidated_in_tx(
            cx,
            summary.id,
            summary.account_id,
            &summary.account_name,
            summary.period_id,
            &period.name,
            primary.as_str(),
        )
        .await?;

        invalidated.push(summary);
    }

    Ok(invalidated)
}

/// Tombstones and detaches reconciliation items referencing lines of an opening
/// balance entry being replaced or removed, and reopens affected completed or
/// invalidated reconciliations back to draft.
pub(crate) async fn detach_and_reopen_for_opening_entry(
    cx: &mut Cx<'_>,
    opening_entry_id: Uuid,
) -> Result<Vec<Uuid>, CommandError> {
    let (actor_kind, actor_id) = actor_attribution(cx.actor);
    let reopened = reconciliations::detach_and_reopen_for_opening_entry(
        &mut cx.tx,
        opening_entry_id,
        actor_kind,
        actor_id,
        cx.now,
    )
    .await?;
    for recon_id in &reopened {
        cx.emit(
            "reconciliation.reopened",
            Some(*recon_id),
            json!({
                "reconciliation_id": recon_id,
                "reason": "opening_balance_edited",
                "opening_entry_id": opening_entry_id,
            }),
        )
        .await?;
    }
    Ok(reopened)
}
