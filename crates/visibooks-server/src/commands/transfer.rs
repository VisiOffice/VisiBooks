use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use uuid::Uuid;
use visibooks_domain::bank_transaction::{PostingLifecycleStatus, TransactionStatus};
use visibooks_domain::ledger::{EntrySource, EntryStatus, EntryType};
use visibooks_domain::transfer::{
    self as domain, DEFAULT_LIST_LIMIT, END_REASON_TRANSFER_UNLINKED, MAX_BULK_IDS, MAX_LIST_LIMIT, MatchCandidate,
    MatchStatus, MatchType, TransferError, TransferSide,
};
use visibooks_store::accounts::{self, Account};
use visibooks_store::bank_transactions::{self, ClosePostingLink, ImportedTransaction, OpenPostingLink};
use visibooks_store::events::ActorKind;
use visibooks_store::journal::JournalEntryRow;
use visibooks_store::transfers::{self, ListFilter, TransactionMatch, WriteError};
use visibooks_store::{connections, journal, periods, settings};

use super::{CommandError, Cx, journal as journal_cmd, parse, period as period_cmd};
use crate::Actor;

pub async fn run(cx: &mut Cx<'_>, name: &str, input: Value) -> Result<Value, CommandError> {
    match name {
        "transfer.list" => list(cx, parse(input)?).await,
        "transfer.get" => get(cx, parse(input)?).await,
        "transfer.suggest" => suggest(cx, parse(input)?).await,
        "transfer.create" => create(cx, parse(input)?).await,
        "transfer.confirm" => confirm(cx, parse(input)?).await,
        "transfer.bulk_confirm" => bulk_confirm(cx, parse(input)?).await,
        "transfer.reject" => reject(cx, parse(input)?).await,
        "transfer.bulk_reject" => bulk_reject(cx, parse(input)?).await,
        "transfer.unlink" => unlink(cx, parse(input)?).await,
        _ => Err(CommandError::Unknown(name.to_owned())),
    }
}

fn actor_identity(actor: &Actor) -> (Option<ActorKind>, Option<Uuid>) {
    match actor {
        Actor::Person { person_id } => (Some(ActorKind::Person), Some(*person_id)),
        Actor::Agent { key_id, .. } => (Some(ActorKind::Agent), Some(*key_id)),
        Actor::System => (Some(ActorKind::System), None),
    }
}

fn domain_err(e: TransferError) -> CommandError {
    match e {
        TransferError::StaleMatch(detail) => CommandError::conflict_with("stale_match", detail, Map::new()),
        TransferError::InvalidWindowDays(_) | TransferError::TooManyIds(_) => CommandError::Invalid(e.to_string()),
        other => CommandError::refused(other.code(), other.to_string()),
    }
}

fn write_err(e: WriteError) -> CommandError {
    match e {
        WriteError::DuplicatePair => CommandError::refused(
            "match_already_exists",
            "a transfer match already exists for this transaction pair",
        ),
        WriteError::TransactionAlreadyMatched => CommandError::refused(
            "transaction_already_matched",
            "one or both transactions already have an active transfer match",
        ),
        WriteError::CanonicalOrderViolation => {
            CommandError::Internal(anyhow::anyhow!("canonical order violated on transaction_matches write"))
        }
        WriteError::ForeignKeyViolation(c) => {
            CommandError::refused("reference_not_found", format!("invalid reference ({c})"))
        }
        WriteError::Db(err) => CommandError::Internal(err),
    }
}

fn bank_write_err(e: bank_transactions::WriteError) -> CommandError {
    match e {
        bank_transactions::WriteError::DuplicateActivePosting => CommandError::conflict_with(
            "stale_match",
            "one or both transactions already have an active posting link",
            Map::new(),
        ),
        bank_transactions::WriteError::InvalidStatusTransition => CommandError::conflict_with(
            "stale_match",
            "one or both transactions are no longer in the expected status",
            Map::new(),
        ),
        bank_transactions::WriteError::ForeignKeyViolation(c) => {
            CommandError::refused("reference_not_found", format!("invalid reference ({c})"))
        }
        other => CommandError::Internal(anyhow::anyhow!("bank transaction update failed: {other}")),
    }
}

fn dedupe_ids(ids: Vec<Uuid>) -> Vec<Uuid> {
    let mut seen = HashSet::with_capacity(ids.len());
    let mut out = Vec::with_capacity(ids.len());
    for id in ids {
        if seen.insert(id) {
            out.push(id);
        }
    }
    out
}

#[derive(Serialize)]
struct BulkFailure {
    id: Uuid,
    code: &'static str,
    error: String,
}

// ── Shared matcher seam for issue #55 (post-import processor) ─────────────────

/// Options for [`suggest_transfers_in_tx`].
#[derive(Debug, Default)]
pub struct SuggestOptions<'a> {
    /// Override for `company_settings.transfer_match_window_days`.
    pub window_days: Option<i32>,
    /// Transaction IDs to exclude (e.g. overlap-held rows).
    pub exclude_ids: &'a [Uuid],
    /// When `Some`, only suggest pairs where at least one side is in `focus_ids`.
    pub focus_ids: Option<&'a [Uuid]>,
}

/// Output of [`suggest_transfers_in_tx`].
pub struct SuggestOutcome {
    pub matches: Vec<TransactionMatch>,
    pub reversal_skipped_count: usize,
    pub window_days: i32,
}

/// Runs the transfer matcher inside `cx.tx`, persists newly suggested pairs in
/// canonical order, emits `transfer.suggested` for each new match, and returns
/// the created matches and stats.
///
/// Seam for issue #55 (post-import processor): call with `exclude_ids` for
/// overlap-held rows and optional `focus_ids` to suggest pairs for a newly
/// imported batch of rows. Does not return `NoChange` when zero pairs match.
pub async fn suggest_transfers_in_tx(
    cx: &mut Cx<'_>,
    opts: SuggestOptions<'_>,
) -> Result<SuggestOutcome, CommandError> {
    let window_days = match opts.window_days {
        Some(days) => domain::validate_window_days(days).map_err(domain_err)?,
        None => {
            settings::get_or_default(&mut cx.tx, cx.company_id)
                .await?
                .transfer_match_window_days
        }
    };

    if let Some(focus) = opts.focus_ids
        && focus.is_empty()
    {
        return Ok(SuggestOutcome {
            matches: Vec::new(),
            reversal_skipped_count: 0,
            window_days,
        });
    }

    let candidates = transfers::list_pending_candidates(&mut cx.tx, opts.exclude_ids).await?;
    if candidates.is_empty() {
        return Ok(SuggestOutcome {
            matches: Vec::new(),
            reversal_skipped_count: 0,
            window_days,
        });
    }

    let already_matched = transfers::list_active_transaction_ids(&mut cx.tx).await?;
    let suppressed = transfers::list_suppressed_pairs(&mut cx.tx).await?;
    let exclude_set: HashSet<Uuid> = opts.exclude_ids.iter().copied().collect();
    let focus_set: Option<HashSet<Uuid>> = opts.focus_ids.map(|ids| ids.iter().copied().collect());

    let matched = domain::find_transfer_matches(
        &candidates,
        &already_matched,
        &suppressed,
        &exclude_set,
        focus_set.as_ref(),
        window_days,
    );

    let (created_by_kind, created_by_id) = actor_identity(cx.actor);
    let mut created_matches = Vec::with_capacity(matched.pairs.len());

    for pair in matched.pairs {
        let m = transfers::create_suggested(
            &mut cx.tx,
            cx.company_id,
            pair.left_transaction_id,
            pair.right_transaction_id,
            created_by_kind,
            created_by_id,
            cx.now,
        )
        .await
        .map_err(write_err)?;

        cx.emit(
            "transfer.suggested",
            Some(m.id),
            json!({
                "match_id": m.id,
                "left_transaction_id": m.left_transaction.id,
                "right_transaction_id": m.right_transaction.id,
                "amount_cents": m.amount_cents,
                "date_distance_days": m.date_distance_days,
                "window_days": window_days,
            }),
        )
        .await?;

        created_matches.push(m);
    }

    Ok(SuggestOutcome {
        matches: created_matches,
        reversal_skipped_count: matched.reversal_skipped_count,
        window_days,
    })
}

// ── Shared confirmation helpers (used by transfer.confirm & proposal.approve) ─

pub(crate) struct ConfirmOutcome {
    pub(crate) transaction_match: TransactionMatch,
    pub(crate) journal_entry: JournalEntryRow,
    pub(crate) left_transaction: ImportedTransaction,
    pub(crate) right_transaction: ImportedTransaction,
}

async fn load_candidate_for_locked_txn(
    cx: &mut Cx<'_>,
    txn: &ImportedTransaction,
) -> Result<MatchCandidate, CommandError> {
    let feed = connections::get_feed_account(&mut cx.tx, txn.feed_account_id)
        .await?
        .ok_or(CommandError::NotFound("feed_account"))?;
    Ok(MatchCandidate {
        id: txn.id,
        feed_account_id: txn.feed_account_id,
        feed_account_kind: feed.kind,
        posted_on: txn.posted_on,
        amount: txn.amount_cents,
        description: txn.description.clone(),
        status: txn.status,
    })
}

async fn confirm_locked_match_in_tx(
    cx: &mut Cx<'_>,
    match_row: &TransactionMatch,
    left: &ImportedTransaction,
    right: &ImportedTransaction,
    proposal_id: Option<Uuid>,
) -> Result<ConfirmOutcome, CommandError> {
    let gl_ids: Vec<Uuid> = [left.feed_account_gl_account_id, right.feed_account_gl_account_id]
        .into_iter()
        .flatten()
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let loaded_accts = accounts::get_many_by_ids(&mut cx.tx, &gl_ids).await?;
    let accts_by_id: HashMap<Uuid, Account> = loaded_accts.into_iter().map(|a| (a.id, a)).collect();

    let side = |txn: &ImportedTransaction| TransferSide {
        transaction_id: txn.id,
        feed_account_id: txn.feed_account_id,
        feed_account_name: txn.feed_account_name.clone(),
        gl_account_id: txn.feed_account_gl_account_id,
        gl_account_name: txn
            .feed_account_gl_account_id
            .and_then(|id| accts_by_id.get(&id))
            .map(|a| a.name.clone()),
        posted_on: txn.posted_on,
        amount: txn.amount_cents,
        status: txn.status,
    };

    let plan = domain::plan_transfer_entry(&side(left), &side(right)).map_err(domain_err)?;

    let period = period_cmd::find_or_create_open_period_for_date(cx, plan.entry_date).await?;

    let lines: Vec<journal_cmd::LineInput> = plan
        .lines
        .iter()
        .map(|l| journal_cmd::LineInput {
            account_id: l.account_id,
            side: l.side,
            amount: l.amount,
            memo: None,
            contact_id: None,
            position: Some(l.position),
            segments: Vec::new(),
        })
        .collect();

    let (posted, _totals) = journal_cmd::create_and_post_entry_in_tx(
        cx,
        journal_cmd::PostEntryParams {
            period,
            entry_date: plan.entry_date,
            memo: Some(plan.memo.clone()),
            entry_type: EntryType::Standard,
            source: EntrySource::Import,
            contact_id: None,
            lines,
        },
    )
    .await?;

    let (actor_kind, actor_id) = actor_identity(cx.actor);

    transfers::mark_confirmed(
        &mut cx.tx,
        match_row.id,
        posted.id,
        actor_kind,
        actor_id,
        cx.mutation_decision_id,
        cx.now,
    )
    .await
    .map_err(write_err)?
    .ok_or(CommandError::NotFound("transaction_match"))?;

    let mut evidence = json!({
        "relationship": "transfer",
        "transaction_match_id": match_row.id,
    });
    if let Some(pid) = proposal_id {
        evidence["proposal_id"] = json!(pid);
    }

    let open_link = OpenPostingLink {
        created_by_kind: actor_kind,
        created_by_id: actor_id,
        mutation_decision_id: cx.mutation_decision_id,
        rule_type: None,
        rule_id: None,
        rule_version: None,
        rule_version_id: None,
        evidence: &evidence,
    };

    let (updated_left, left_posting) = bank_transactions::link_to_journal_entry(
        &mut cx.tx,
        cx.company_id,
        left.id,
        TransactionStatus::Matched,
        posted.id,
        &open_link,
        cx.now,
    )
    .await
    .map_err(bank_write_err)?;

    let (updated_right, right_posting) = bank_transactions::link_to_journal_entry(
        &mut cx.tx,
        cx.company_id,
        right.id,
        TransactionStatus::Matched,
        posted.id,
        &open_link,
        cx.now,
    )
    .await
    .map_err(bank_write_err)?;

    let hydrated = transfers::get(&mut cx.tx, match_row.id)
        .await?
        .ok_or(CommandError::NotFound("transaction_match"))?;

    let mut event_payload = json!({
        "match_id": hydrated.id,
        "left_transaction_id": updated_left.id,
        "right_transaction_id": updated_right.id,
        "journal_entry_id": posted.id,
        "period_id": posted.period_id,
        "entry_date": plan.entry_date,
        "amount_cents": plan.amount,
        "from_account_id": plan.from_account_id,
        "to_account_id": plan.to_account_id,
        "memo": plan.memo,
        "left_posting_id": left_posting.id,
        "right_posting_id": right_posting.id,
    });
    if let Some(pid) = proposal_id {
        event_payload["proposal_id"] = json!(pid);
    }

    cx.emit("transfer.confirmed", Some(hydrated.id), event_payload).await?;

    Ok(ConfirmOutcome {
        transaction_match: hydrated,
        journal_entry: posted,
        left_transaction: updated_left,
        right_transaction: updated_right,
    })
}

pub(crate) async fn confirm_by_id_in_tx(
    cx: &mut Cx<'_>,
    id: Uuid,
    proposal_id: Option<Uuid>,
) -> Result<ConfirmOutcome, CommandError> {
    let match_row = transfers::get_for_update(&mut cx.tx, id)
        .await?
        .ok_or(CommandError::NotFound("transaction_match"))?;

    match match_row.status {
        MatchStatus::Confirmed => return Err(domain_err(TransferError::MatchAlreadyConfirmed)),
        MatchStatus::Suggested => {}
        other => return Err(domain_err(TransferError::MatchNotSuggested(other))),
    }

    // Lock both imported transactions in canonical UUID order to prevent deadlocks.
    let left = bank_transactions::get_for_update(&mut cx.tx, match_row.left_transaction.id)
        .await?
        .ok_or(CommandError::NotFound("bank_transaction"))?;
    let right = bank_transactions::get_for_update(&mut cx.tx, match_row.right_transaction.id)
        .await?
        .ok_or(CommandError::NotFound("bank_transaction"))?;

    confirm_locked_match_in_tx(cx, &match_row, &left, &right, proposal_id).await
}

/// Validates a manual pair, creates (or re-opens) the `transaction_matches`
/// row, and confirms it into a posted transfer journal entry. Used by
/// `proposal.create` (in a preview savepoint) and `proposal.approve` for
/// `ProposalKind::TransferLink`.
pub(crate) async fn create_and_confirm_in_tx(
    cx: &mut Cx<'_>,
    raw_left_id: Uuid,
    raw_right_id: Uuid,
    proposal_id: Option<Uuid>,
) -> Result<ConfirmOutcome, CommandError> {
    let (left_id, right_id) = domain::canonical_pair(raw_left_id, raw_right_id).map_err(domain_err)?;

    let left = bank_transactions::get_for_update(&mut cx.tx, left_id)
        .await?
        .ok_or(CommandError::NotFound("bank_transaction"))?;
    let right = bank_transactions::get_for_update(&mut cx.tx, right_id)
        .await?
        .ok_or(CommandError::NotFound("bank_transaction"))?;

    let left_cand = load_candidate_for_locked_txn(cx, &left).await?;
    let right_cand = load_candidate_for_locked_txn(cx, &right).await?;
    domain::validate_manual_pair(&left_cand, &right_cand).map_err(domain_err)?;

    let (actor_kind, actor_id) = actor_identity(cx.actor);

    let match_row = match transfers::find_by_pair_for_update(&mut cx.tx, left_id, right_id, MatchType::Transfer).await?
    {
        Some(existing) => match existing.status {
            MatchStatus::Confirmed => return Err(domain_err(TransferError::MatchAlreadyConfirmed)),
            MatchStatus::Suggested => existing,
            MatchStatus::Rejected | MatchStatus::Ended => {
                if transfers::has_active_match_for_any(&mut cx.tx, &[left_id, right_id], Some(existing.id)).await? {
                    return Err(domain_err(TransferError::TransactionAlreadyMatched));
                }
                transfers::reopen_as_suggested(&mut cx.tx, existing.id, actor_kind, actor_id, cx.now)
                    .await
                    .map_err(write_err)?
                    .ok_or(CommandError::NotFound("transaction_match"))?
            }
        },
        None => {
            if transfers::has_active_match_for_any(&mut cx.tx, &[left_id, right_id], None).await? {
                return Err(domain_err(TransferError::TransactionAlreadyMatched));
            }
            transfers::create_suggested(
                &mut cx.tx,
                cx.company_id,
                left_id,
                right_id,
                actor_kind,
                actor_id,
                cx.now,
            )
            .await
            .map_err(write_err)?
        }
    };

    confirm_locked_match_in_tx(cx, &match_row, &left, &right, proposal_id).await
}

// ── Reversal side-effect hook called by `journal::apply_reversal_side_effects`

/// Marks any `confirmed` transfer match pointing at `original_entry_id` as
/// `ended` when the transfer journal entry is reversed directly through
/// `journal.reverse` or `journal.void_reverse`.
pub(crate) async fn end_on_journal_reversal(
    cx: &mut Cx<'_>,
    original_entry_id: Uuid,
    reversal_entry_id: Uuid,
    lineage_end_reason: &'static str,
) -> Result<(), CommandError> {
    let matches = transfers::list_confirmed_for_journal_entry_for_update(&mut cx.tx, original_entry_id).await?;
    if matches.is_empty() {
        return Ok(());
    }

    let (ended_by_kind, ended_by_id) = actor_identity(cx.actor);
    for m in matches {
        let ended = transfers::mark_ended(
            &mut cx.tx,
            m.id,
            false,
            ended_by_kind,
            ended_by_id,
            lineage_end_reason,
            cx.now,
        )
        .await
        .map_err(write_err)?
        .ok_or(CommandError::NotFound("transaction_match"))?;

        cx.emit(
            "transfer.unlinked",
            Some(ended.id),
            json!({
                "match_id": ended.id,
                "left_transaction_id": ended.left_transaction.id,
                "right_transaction_id": ended.right_transaction.id,
                "journal_entry_id": original_entry_id,
                "reversal_entry_id": reversal_entry_id,
                "journal_entry_action": "reversed",
                "end_reason": lineage_end_reason,
            }),
        )
        .await?;
    }
    Ok(())
}

// ── transfer.list & transfer.get ──────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListInput {
    status: Option<MatchStatus>,
    match_type: Option<MatchType>,
    feed_account_id: Option<Uuid>,
    transaction_id: Option<Uuid>,
    limit: Option<usize>,
}

async fn list(cx: &mut Cx<'_>, input: ListInput) -> Result<Value, CommandError> {
    let limit = input.limit.unwrap_or(DEFAULT_LIST_LIMIT);
    if limit == 0 || limit > MAX_LIST_LIMIT {
        return Err(CommandError::Invalid(format!(
            "limit must be between 1 and {MAX_LIST_LIMIT}"
        )));
    }
    let matches = transfers::list(
        &mut cx.tx,
        &ListFilter {
            status: input.status,
            match_type: input.match_type,
            feed_account_id: input.feed_account_id,
            transaction_id: input.transaction_id,
            limit,
        },
    )
    .await?;

    Ok(json!({ "matches": matches }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct IdInput {
    id: Uuid,
}

async fn get(cx: &mut Cx<'_>, input: IdInput) -> Result<Value, CommandError> {
    let m = transfers::get(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("transaction_match"))?;
    Ok(json!({ "match": m }))
}

// ── transfer.suggest ──────────────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SuggestInput {
    window_days: Option<i32>,
    exclude_ids: Option<Vec<Uuid>>,
    focus_ids: Option<Vec<Uuid>>,
}

async fn suggest(cx: &mut Cx<'_>, input: SuggestInput) -> Result<Value, CommandError> {
    let exclude = input.exclude_ids.map(dedupe_ids).unwrap_or_default();
    let focus = input.focus_ids.map(dedupe_ids);

    if exclude.len() > 1_000 {
        return Err(CommandError::Invalid(
            "exclude_ids must contain at most 1000 items".into(),
        ));
    }
    if let Some(ref f) = focus
        && f.len() > 1_000
    {
        return Err(CommandError::Invalid(
            "focus_ids must contain at most 1000 items".into(),
        ));
    }

    let outcome = suggest_transfers_in_tx(
        cx,
        SuggestOptions {
            window_days: input.window_days,
            exclude_ids: &exclude,
            focus_ids: focus.as_deref(),
        },
    )
    .await?;

    let match_ids: Vec<Uuid> = outcome.matches.iter().map(|m| m.id).collect();
    cx.emit(
        "transfer.scan_completed",
        None,
        json!({
            "suggested_count": outcome.matches.len(),
            "match_ids": match_ids,
            "reversal_skipped_count": outcome.reversal_skipped_count,
            "window_days": outcome.window_days,
        }),
    )
    .await?;

    Ok(json!({
        "matches": outcome.matches,
        "suggested_count": outcome.matches.len(),
        "reversal_skipped_count": outcome.reversal_skipped_count,
        "window_days": outcome.window_days,
    }))
}

// ── transfer.create ───────────────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateInput {
    left_transaction_id: Uuid,
    right_transaction_id: Uuid,
}

async fn create(cx: &mut Cx<'_>, input: CreateInput) -> Result<Value, CommandError> {
    let (left_id, right_id) =
        domain::canonical_pair(input.left_transaction_id, input.right_transaction_id).map_err(domain_err)?;

    let left = bank_transactions::get_for_update(&mut cx.tx, left_id)
        .await?
        .ok_or(CommandError::NotFound("bank_transaction"))?;
    let right = bank_transactions::get_for_update(&mut cx.tx, right_id)
        .await?
        .ok_or(CommandError::NotFound("bank_transaction"))?;

    let left_cand = load_candidate_for_locked_txn(cx, &left).await?;
    let right_cand = load_candidate_for_locked_txn(cx, &right).await?;

    let existing = transfers::find_by_pair_for_update(&mut cx.tx, left_id, right_id, MatchType::Transfer).await?;
    if let Some(ref ex) = existing {
        match ex.status {
            MatchStatus::Confirmed => return Err(domain_err(TransferError::MatchAlreadyConfirmed)),
            MatchStatus::Suggested => return Err(domain_err(TransferError::MatchAlreadyExists)),
            MatchStatus::Rejected | MatchStatus::Ended => {}
        }
    }

    domain::validate_manual_pair(&left_cand, &right_cand).map_err(domain_err)?;

    let exclude_existing = existing.as_ref().map(|e| e.id);
    if transfers::has_active_match_for_any(&mut cx.tx, &[left_id, right_id], exclude_existing).await? {
        return Err(domain_err(TransferError::TransactionAlreadyMatched));
    }

    let (created_by_kind, created_by_id) = actor_identity(cx.actor);
    let (m, reopened) = match existing {
        Some(ex) => (
            transfers::reopen_as_suggested(&mut cx.tx, ex.id, created_by_kind, created_by_id, cx.now)
                .await
                .map_err(write_err)?
                .ok_or(CommandError::NotFound("transaction_match"))?,
            true,
        ),
        None => (
            transfers::create_suggested(
                &mut cx.tx,
                cx.company_id,
                left_id,
                right_id,
                created_by_kind,
                created_by_id,
                cx.now,
            )
            .await
            .map_err(write_err)?,
            false,
        ),
    };

    cx.emit(
        "transfer.created",
        Some(m.id),
        json!({
            "match_id": m.id,
            "left_transaction_id": m.left_transaction.id,
            "right_transaction_id": m.right_transaction.id,
            "amount_cents": m.amount_cents,
            "date_distance_days": m.date_distance_days,
            "reopened": reopened,
        }),
    )
    .await?;

    Ok(json!({
        "match": m,
        "reopened": reopened,
    }))
}

// ── transfer.confirm & transfer.bulk_confirm ──────────────────────────────────

async fn confirm(cx: &mut Cx<'_>, input: IdInput) -> Result<Value, CommandError> {
    let outcome = confirm_by_id_in_tx(cx, input.id, None).await?;
    let je_detail = journal_cmd::serialize_detail(cx, outcome.journal_entry).await?;
    Ok(json!({
        "match": outcome.transaction_match,
        "journal_entry": je_detail,
        "transactions": [outcome.left_transaction, outcome.right_transaction],
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BulkIdsInput {
    ids: Vec<Uuid>,
}

async fn bulk_confirm(cx: &mut Cx<'_>, input: BulkIdsInput) -> Result<Value, CommandError> {
    if input.ids.is_empty() {
        return Err(CommandError::Invalid("ids must not be empty".into()));
    }
    if input.ids.len() > MAX_BULK_IDS {
        return Err(domain_err(TransferError::TooManyIds(input.ids.len())));
    }
    let ids = dedupe_ids(input.ids);

    let mut confirmed = Vec::new();
    let mut journal_entry_ids = Vec::new();
    let mut skipped = Vec::new();

    for id in ids {
        match cx
            .in_savepoint("transfer_confirm_item", move |cx| {
                Box::pin(confirm_by_id_in_tx(cx, id, None))
            })
            .await
        {
            Ok(outcome) => {
                confirmed.push(outcome.transaction_match.id);
                journal_entry_ids.push(outcome.journal_entry.id);
            }
            Err(CommandError::Internal(err)) => return Err(CommandError::Internal(err)),
            Err(err) => skipped.push(BulkFailure {
                id,
                code: err.code(),
                error: err.to_string(),
            }),
        }
    }

    if confirmed.is_empty() {
        let mut extra = Map::new();
        extra.insert("skipped".into(), json!(skipped));
        return Err(CommandError::conflict_with(
            "no_change",
            "transfer.bulk_confirm changed nothing",
            extra,
        ));
    }

    Ok(json!({
        "confirmed": confirmed.len(),
        "skipped": skipped.len(),
        "confirmed_ids": confirmed,
        "journal_entry_ids": journal_entry_ids,
        "failures": skipped,
    }))
}

// ── transfer.reject & transfer.bulk_reject ────────────────────────────────────

async fn reject_by_id_in_tx(cx: &mut Cx<'_>, id: Uuid) -> Result<TransactionMatch, CommandError> {
    let before = transfers::get_for_update(&mut cx.tx, id)
        .await?
        .ok_or(CommandError::NotFound("transaction_match"))?;

    if before.status != MatchStatus::Suggested {
        return Err(domain_err(TransferError::MatchNotSuggested(before.status)));
    }

    let (rejected_by_kind, rejected_by_id) = actor_identity(cx.actor);
    let updated = transfers::mark_rejected(&mut cx.tx, before.id, rejected_by_kind, rejected_by_id, cx.now)
        .await
        .map_err(write_err)?
        .ok_or(CommandError::NotFound("transaction_match"))?;

    cx.emit(
        "transfer.rejected",
        Some(updated.id),
        json!({
            "match_id": updated.id,
            "left_transaction_id": updated.left_transaction.id,
            "right_transaction_id": updated.right_transaction.id,
        }),
    )
    .await?;

    Ok(updated)
}

async fn reject(cx: &mut Cx<'_>, input: IdInput) -> Result<Value, CommandError> {
    let updated = reject_by_id_in_tx(cx, input.id).await?;
    Ok(json!({ "match": updated }))
}

async fn bulk_reject(cx: &mut Cx<'_>, input: BulkIdsInput) -> Result<Value, CommandError> {
    if input.ids.is_empty() {
        return Err(CommandError::Invalid("ids must not be empty".into()));
    }
    if input.ids.len() > MAX_BULK_IDS {
        return Err(domain_err(TransferError::TooManyIds(input.ids.len())));
    }
    let ids = dedupe_ids(input.ids);

    let mut rejected = Vec::new();
    let mut skipped = Vec::new();

    for id in ids {
        match cx
            .in_savepoint("transfer_reject_item", move |cx| Box::pin(reject_by_id_in_tx(cx, id)))
            .await
        {
            Ok(updated) => rejected.push(updated.id),
            Err(CommandError::Internal(err)) => return Err(CommandError::Internal(err)),
            Err(err) => skipped.push(BulkFailure {
                id,
                code: err.code(),
                error: err.to_string(),
            }),
        }
    }

    if rejected.is_empty() {
        let mut extra = Map::new();
        extra.insert("skipped".into(), json!(skipped));
        return Err(CommandError::conflict_with(
            "no_change",
            "transfer.bulk_reject changed nothing",
            extra,
        ));
    }

    Ok(json!({
        "rejected": rejected.len(),
        "skipped": skipped.len(),
        "rejected_ids": rejected,
        "failures": skipped,
    }))
}

// ── transfer.unlink ───────────────────────────────────────────────────────────

pub(crate) struct UnlinkTransferOutcome {
    pub(crate) transaction_match: TransactionMatch,
    pub(crate) journal_entry_id: Option<Uuid>,
    pub(crate) journal_entry_action: &'static str,
    pub(crate) reversal_entry_id: Option<Uuid>,
}

pub(crate) async fn unlink_by_id_in_tx(cx: &mut Cx<'_>, id: Uuid) -> Result<UnlinkTransferOutcome, CommandError> {
    let before = transfers::get_for_update(&mut cx.tx, id)
        .await?
        .ok_or(CommandError::NotFound("transaction_match"))?;

    if before.status != MatchStatus::Confirmed {
        return Err(domain_err(TransferError::MatchNotConfirmed(before.status)));
    }

    // Lock both imported transactions in canonical UUID order.
    let left = bank_transactions::get_for_update(&mut cx.tx, before.left_transaction.id)
        .await?
        .ok_or(CommandError::NotFound("bank_transaction"))?;
    let right = bank_transactions::get_for_update(&mut cx.tx, before.right_transaction.id)
        .await?
        .ok_or(CommandError::NotFound("bank_transaction"))?;

    let je_id = before
        .journal_entry_id
        .or(left.journal_entry_id)
        .or(right.journal_entry_id);

    let (ended_by_kind, ended_by_id) = actor_identity(cx.actor);

    let (journal_entry_action, reversal_entry_id) = if let Some(entry_id) = je_id {
        let je = journal::get_for_update(&mut cx.tx, entry_id)
            .await?
            .ok_or(CommandError::NotFound("journal_entry"))?;

        match je.status {
            EntryStatus::Posted => {
                let period = periods::get_for_update(&mut cx.tx, je.period_id)
                    .await?
                    .ok_or_else(|| CommandError::refused("period_not_found", "period not found"))?;

                // Unlink both transactions and mark the match ended BEFORE
                // reversing so `apply_reversal_side_effects` does not overwrite
                // `end_reason = "transfer_unlinked"`. If reversal fails (e.g.
                // closed period), the transaction rolls back atomically.
                for txn in [&left, &right] {
                    if txn.status.can_unlink() && txn.journal_entry_id == Some(je.id) {
                        bank_transactions::unlink_from_journal_entry(
                            &mut cx.tx,
                            txn.id,
                            &ClosePostingLink {
                                terminal_status: PostingLifecycleStatus::Reversed,
                                ended_by_kind,
                                ended_by_id,
                                end_reason: END_REASON_TRANSFER_UNLINKED,
                            },
                            cx.now,
                        )
                        .await
                        .map_err(bank_write_err)?;
                    }
                }

                transfers::mark_ended(
                    &mut cx.tx,
                    before.id,
                    false,
                    ended_by_kind,
                    ended_by_id,
                    END_REASON_TRANSFER_UNLINKED,
                    cx.now,
                )
                .await
                .map_err(write_err)?
                .ok_or(CommandError::NotFound("transaction_match"))?;

                let (_updated_orig, reversal) = journal_cmd::reverse_entry_in_tx(cx, je, &period, None).await?;
                ("reversed", Some(reversal.id))
            }
            EntryStatus::Draft => {
                for txn in [&left, &right] {
                    if txn.status.can_unlink() && txn.journal_entry_id == Some(je.id) {
                        bank_transactions::unlink_from_journal_entry(
                            &mut cx.tx,
                            txn.id,
                            &ClosePostingLink {
                                terminal_status: PostingLifecycleStatus::Voided,
                                ended_by_kind,
                                ended_by_id,
                                end_reason: END_REASON_TRANSFER_UNLINKED,
                            },
                            cx.now,
                        )
                        .await
                        .map_err(bank_write_err)?;
                    }
                }

                // Clear `journal_entry_id` before deleting the draft entry so
                // `transaction_matches_journal_entry_fk` does not block delete.
                transfers::mark_ended(
                    &mut cx.tx,
                    before.id,
                    true,
                    ended_by_kind,
                    ended_by_id,
                    END_REASON_TRANSFER_UNLINKED,
                    cx.now,
                )
                .await
                .map_err(write_err)?
                .ok_or(CommandError::NotFound("transaction_match"))?;

                if let Some(adjusts_id) = je.adjusts_entry_id {
                    journal::lock_id(&mut cx.tx, adjusts_id).await?;
                }
                periods::get_for_update(&mut cx.tx, je.period_id).await?;
                if !journal::delete(&mut cx.tx, je.id).await? {
                    return Err(CommandError::NotFound("journal_entry"));
                }
                cx.emit(
                    "journal.deleted",
                    Some(je.id),
                    json!({
                        "journal_entry_id": je.id,
                        "period_id": je.period_id,
                        "entry_date": je.entry_date,
                        "memo": je.memo,
                        "reason": END_REASON_TRANSFER_UNLINKED,
                        "match_id": before.id,
                    }),
                )
                .await?;

                ("deleted", None)
            }
            EntryStatus::Reversed => {
                for txn in [&left, &right] {
                    if txn.status.can_unlink() && txn.journal_entry_id == Some(je.id) {
                        bank_transactions::unlink_from_journal_entry(
                            &mut cx.tx,
                            txn.id,
                            &ClosePostingLink {
                                terminal_status: PostingLifecycleStatus::Reversed,
                                ended_by_kind,
                                ended_by_id,
                                end_reason: END_REASON_TRANSFER_UNLINKED,
                            },
                            cx.now,
                        )
                        .await
                        .map_err(bank_write_err)?;
                    }
                }

                transfers::mark_ended(
                    &mut cx.tx,
                    before.id,
                    false,
                    ended_by_kind,
                    ended_by_id,
                    END_REASON_TRANSFER_UNLINKED,
                    cx.now,
                )
                .await
                .map_err(write_err)?
                .ok_or(CommandError::NotFound("transaction_match"))?;

                ("already_reversed", je.reversed_by_id)
            }
        }
    } else {
        transfers::mark_ended(
            &mut cx.tx,
            before.id,
            false,
            ended_by_kind,
            ended_by_id,
            END_REASON_TRANSFER_UNLINKED,
            cx.now,
        )
        .await
        .map_err(write_err)?
        .ok_or(CommandError::NotFound("transaction_match"))?;
        ("none", None)
    };

    let hydrated = transfers::get(&mut cx.tx, before.id)
        .await?
        .ok_or(CommandError::NotFound("transaction_match"))?;

    let mut payload = json!({
        "match_id": hydrated.id,
        "left_transaction_id": hydrated.left_transaction.id,
        "right_transaction_id": hydrated.right_transaction.id,
        "journal_entry_id": je_id,
        "journal_entry_action": journal_entry_action,
        "end_reason": END_REASON_TRANSFER_UNLINKED,
    });
    if let Some(rev_id) = reversal_entry_id {
        payload["reversal_entry_id"] = json!(rev_id);
    }

    cx.emit("transfer.unlinked", Some(hydrated.id), payload).await?;

    Ok(UnlinkTransferOutcome {
        transaction_match: hydrated,
        journal_entry_id: je_id,
        journal_entry_action,
        reversal_entry_id,
    })
}

async fn unlink(cx: &mut Cx<'_>, input: IdInput) -> Result<Value, CommandError> {
    let outcome = unlink_by_id_in_tx(cx, input.id).await?;
    Ok(json!({
        "match": outcome.transaction_match,
        "journal_entry_id": outcome.journal_entry_id,
        "journal_entry_action": outcome.journal_entry_action,
        "reversal_entry_id": outcome.reversal_entry_id,
    }))
}
