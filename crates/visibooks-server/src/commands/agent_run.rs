//! Agent runs: run-id dispatch hooks, `agent_run.list`, `agent_run.get`, and
//! atomic `agent_run.revert`.

use std::collections::{BTreeMap, HashSet};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::agent_run::{
    self as domain, AgentRunError, RevertBlocker, RunChangesSummary, RunEventInput, RunKind,
};
use visibooks_domain::agent_session;
use visibooks_domain::bank_transaction::TransactionStatus;
use visibooks_domain::commands::{CommandSpec, RiskTier};
use visibooks_domain::ledger::{EntryStatus, EntryType};
use visibooks_domain::transfer::MatchStatus;
use visibooks_store::agent_runs::{self, AgentRunFilter, AgentRunRow};
use visibooks_store::events::{ActorKind, Event};
use visibooks_store::{Tx, bank_transactions, journal, new_id, periods, transfers};

use super::{
    CommandError, Cx, bank_transaction as bank_txn_cmd, journal as journal_cmd, parse, transfer as transfer_cmd,
};
use crate::Actor;

pub async fn run(cx: &mut Cx<'_>, name: &str, input: Value) -> Result<Value, CommandError> {
    match name {
        "agent_run.list" => list(cx, parse(input)?).await,
        "agent_run.get" => get(cx, parse(input)?).await,
        "agent_run.revert" => revert(cx, parse(input)?).await,
        _ => Err(CommandError::Unknown(name.to_owned())),
    }
}

// ── Dispatcher hooks (single small call sites in commands/mod.rs) ────────────

/// Resolves and (for writes) registers the `run_id` for a dispatched command.
///
/// Rules (issues #275 and #286):
/// - `Actor::Person`: never carries an ambient `run_id` on ordinary commands;
///   passing `run_id` is refused as invalid input. (`agent_run.revert` and
///   `automation.*` bind their own run inside their handlers.)
/// - `Actor::Agent`:
///   - When `requested_run_id` is supplied on a write command, verifies it
///     belongs to this key (`run_not_owned`), has not been reverted
///     (`run_reverted`), and (if a session run) has not ended (`run_closed`).
///   - When `requested_run_id` is omitted on a write command (other than
///     `agent_session.open`, which binds its own newly opened session), binds
///     to this key's open agent session run if one exists; otherwise starts or
///     reuses this key's implicit daily run (one per key per UTC day).
/// - `Actor::System`: every write command gets a `system` run id (either the
///   caller-supplied system `run_id` or a fresh UUIDv7).
pub(crate) async fn resolve_run_for_dispatch(
    tx: &mut Tx,
    company_id: Uuid,
    actor: &Actor,
    spec: &'static CommandSpec,
    requested_run_id: Option<Uuid>,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<Option<Uuid>, CommandError> {
    match actor {
        Actor::Person { .. } => {
            if requested_run_id.is_some() {
                return Err(CommandError::Invalid(
                    "run_id is not allowed for person commands".into(),
                ));
            }
            Ok(None)
        }
        Actor::Agent { key_id, .. } => {
            if spec.tier == RiskTier::Read {
                let Some(rid) = requested_run_id else {
                    return Ok(None);
                };
                let exists = visibooks_store::agent_sessions::get(tx, rid).await?.is_some()
                    || agent_runs::get(tx, rid).await?.is_some();
                if !exists {
                    return Err(CommandError::NotFound("agent_session"));
                }
                return Ok(Some(rid));
            }

            let Some(rid) = requested_run_id else {
                // `agent_session.open` creates its own session + run and binds `cx.run_id`.
                if spec.name == "agent_session.open" {
                    return Ok(None);
                }
                if let Some(open_session_run_id) = agent_runs::find_open_session_run_for_key(tx, *key_id).await? {
                    return Ok(Some(open_session_run_id));
                }
                let implicit = agent_runs::ensure_implicit_run(tx, company_id, *key_id, now).await?;
                return Ok(Some(implicit.id));
            };

            let run = match agent_runs::get(tx, rid).await? {
                Some(existing) => existing,
                None => {
                    let Some(sess) = visibooks_store::agent_sessions::get(tx, rid).await? else {
                        return Err(CommandError::NotFound("agent_session"));
                    };
                    if sess.status.is_ended() {
                        return Err(CommandError::refused(
                            "run_closed",
                            "this agent session has ended; open a new agent session",
                        ));
                    }
                    let ensured =
                        agent_runs::ensure_session_run(tx, company_id, rid, ActorKind::Agent, Some(*key_id), now)
                            .await?;
                    ensured.ok_or(CommandError::NotFound("agent_session"))?
                }
            };

            // The run id is client-supplied: only the agent key that owns the
            // run may attribute writes to it, a reverted run takes no more
            // writes, and an ended session refuses explicit writes.
            let owned = matches!(run.kind, RunKind::AgentSession | RunKind::AgentImplicit)
                && run.actor_kind == "agent"
                && run.actor_id == Some(*key_id);
            if !owned {
                return Err(CommandError::refused(
                    "run_not_owned",
                    "this run belongs to a different agent key; open your own agent session",
                ));
            }
            if run.reverted_by_run_id.is_some() {
                return Err(CommandError::refused(
                    "run_reverted",
                    "this run was reverted; open a new agent session",
                ));
            }
            if run.kind == RunKind::AgentSession
                && visibooks_store::agent_sessions::get(tx, rid)
                    .await?
                    .is_some_and(|s| s.status.is_ended())
            {
                return Err(CommandError::refused(
                    "run_closed",
                    "this agent session has ended; open a new agent session",
                ));
            }
            Ok(Some(rid))
        }
        Actor::System => {
            if spec.tier == RiskTier::Read {
                return Ok(requested_run_id);
            }
            let run_id = requested_run_id.unwrap_or_else(new_id);
            let ensured = agent_runs::ensure_system_run(tx, company_id, run_id, Some(spec.name), now).await?;
            if ensured.is_none() {
                return Err(CommandError::Invalid(format!(
                    "run_id {run_id} already exists with a non-system run kind"
                )));
            }
            Ok(Some(run_id))
        }
    }
}

/// Ensures `run_id` exists in an independent audit transaction (used when a
/// rejected policy decision commits outside a rolled-back command transaction).
pub(crate) async fn ensure_run_for_audit_tx(
    tx: &mut Tx,
    company_id: Uuid,
    actor: &Actor,
    run_id: Option<Uuid>,
    source: &str,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<Option<Uuid>, CommandError> {
    let Some(rid) = run_id else {
        return Ok(None);
    };
    if agent_runs::get(tx, rid).await?.is_some() {
        return Ok(Some(rid));
    }
    match actor {
        Actor::Agent { key_id, .. } => {
            if let Some(sess_run) =
                agent_runs::ensure_session_run(tx, company_id, rid, ActorKind::Agent, Some(*key_id), now).await?
            {
                return Ok(Some(sess_run.id));
            }
            // If `cx.tx` created an implicit run speculatively and has not yet
            // rolled back, avoid inserting into the same unique index from this
            // second transaction; attach to an already-committed implicit run if
            // present, otherwise leave `run_id` unset on the audit decision.
            let existing = agent_runs::find_active_implicit_run(tx, *key_id, now.date_naive()).await?;
            Ok(existing.map(|r| r.id))
        }
        Actor::System => {
            let ensured = agent_runs::ensure_system_run(tx, company_id, rid, Some(source), now).await?;
            Ok(ensured.map(|r| r.id))
        }
        Actor::Person { .. } => Ok(None),
    }
}

/// Attaches `run_id` to a committed command response object when not already set
/// by the handler itself.
pub(crate) fn attach_run_id(map: &mut Map<String, Value>, run_id: Option<Uuid>, preview: bool) {
    if let Some(id) = run_id
        && !preview
    {
        map.entry("run_id".to_owned()).or_insert_with(|| json!(id));
    }
}

// ── Serialization helpers ────────────────────────────────────────────────────

fn run_err(e: AgentRunError) -> CommandError {
    CommandError::refused(e.code(), e.to_string())
}

fn to_event_inputs(events: &[Event]) -> Vec<RunEventInput> {
    events
        .iter()
        .map(|e| RunEventInput {
            id: e.id,
            kind: e.kind.clone(),
            entity_id: e.entity_id,
            payload: e.payload.clone(),
        })
        .collect()
}

fn serialize_run_summary(row: &AgentRunRow, summary: &RunChangesSummary) -> Value {
    json!({
        "id": row.id,
        "company_id": row.company_id,
        "kind": row.kind,
        "session_id": row.session_id,
        "actor_kind": row.actor_kind,
        "actor_id": row.actor_id,
        "source": row.source,
        "status": row.status(),
        "reverts_run_id": row.reverts_run_id,
        "reverted_by_run_id": row.reverted_by_run_id,
        "reverted_at": row.reverted_at,
        "implicit_date": row.implicit_date,
        "started_at": row.started_at,
        "created_at": row.created_at,
        "updated_at": row.updated_at,
        "counts": summary.counts,
        "totals": summary.totals,
    })
}

fn serialize_run_detail(
    row: &AgentRunRow,
    summary: &RunChangesSummary,
    events: &[Event],
    decisions: &[visibooks_store::mutation_decisions::MutationDecisionRecord],
) -> Value {
    let mut obj = serialize_run_summary(row, summary);
    if let Some(map) = obj.as_object_mut() {
        map.insert(
            "changes".into(),
            json!({
                "entries": summary.entries,
                "categorizations": summary.categorizations,
                "transfer_matches": summary.transfer_matches,
                "links": summary.links,
            }),
        );
        map.insert("events".into(), json!(events));
        map.insert("mutation_decisions".into(), json!(decisions));
    }
    obj
}

// ── agent_run.list ───────────────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListInput {
    kind: Option<String>,
    status: Option<String>,
    since: Option<String>,
    limit: Option<i64>,
}

async fn list(cx: &mut Cx<'_>, input: ListInput) -> Result<Value, CommandError> {
    let kind = domain::parse_kind_filter(input.kind.as_deref()).map_err(run_err)?;
    let status = domain::parse_status_filter(input.status.as_deref()).map_err(run_err)?;
    let since = match input.since.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        None => None,
        Some(raw) => Some(agent_session::parse_timestamp("since", raw).map_err(CommandError::Invalid)?),
    };
    let limit = domain::resolve_list_limit(input.limit).map_err(run_err)?;

    let rows = agent_runs::list(
        &mut cx.tx,
        AgentRunFilter {
            kind,
            status,
            since,
            limit,
        },
    )
    .await?;

    let run_ids: Vec<Uuid> = rows.iter().map(|r| r.id).collect();
    let events_by_run = agent_runs::events_for_runs(&mut cx.tx, &run_ids).await?;
    let decision_counts = agent_runs::mutation_decision_counts_for_runs(&mut cx.tx, &run_ids).await?;

    let mut summaries: Vec<RunChangesSummary> = Vec::with_capacity(rows.len());
    let mut serialized: Vec<Value> = Vec::with_capacity(rows.len());
    for row in &rows {
        let evs = events_by_run.get(&row.id).map(Vec::as_slice).unwrap_or(&[]);
        let dec_count = decision_counts.get(&row.id).copied().unwrap_or(0);
        let (summary, _plan) = domain::analyze_run_events(&to_event_inputs(evs), dec_count);
        serialized.push(serialize_run_summary(row, &summary));
        summaries.push(summary);
    }

    let pairs: Vec<_> = summaries.iter().map(|s| (&s.counts, &s.totals)).collect();
    let company_totals = domain::aggregate_company_totals(&pairs);

    Ok(json!({
        "runs": serialized,
        "totals": company_totals,
    }))
}

// ── agent_run.get ────────────────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct IdInput {
    id: Uuid,
}

async fn get(cx: &mut Cx<'_>, input: IdInput) -> Result<Value, CommandError> {
    let row = agent_runs::get(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("agent_run"))?;
    let events = agent_runs::events_for_run(&mut cx.tx, row.id).await?;
    let decisions = agent_runs::mutation_decisions_for_run(&mut cx.tx, row.id).await?;
    let (summary, _plan) = domain::analyze_run_events(&to_event_inputs(&events), decisions.len());
    Ok(json!({
        "run": serialize_run_detail(&row, &summary, &events, &decisions),
    }))
}

// ── agent_run.revert ─────────────────────────────────────────────────────────

#[derive(Serialize)]
struct RevertedEntryView {
    journal_entry_id: Uuid,
    reversal_entry_id: Uuid,
    total_debits_cents: Cents,
    total_credits_cents: Cents,
}

#[derive(Serialize)]
struct RevertedCategorizationView {
    bank_transaction_id: Uuid,
    journal_entry_id: Uuid,
    reversal_entry_id: Option<Uuid>,
    amount_cents: Cents,
}

#[derive(Serialize)]
struct RevertedTransferView {
    match_id: Uuid,
    left_transaction_id: Uuid,
    right_transaction_id: Uuid,
    journal_entry_id: Uuid,
    reversal_entry_id: Option<Uuid>,
    amount_cents: Cents,
}

#[derive(Serialize)]
struct RevertedLinkView {
    bank_transaction_id: Uuid,
    journal_entry_id: Uuid,
    amount_cents: Cents,
}

async fn revert(cx: &mut Cx<'_>, input: IdInput) -> Result<Value, CommandError> {
    let Actor::Person { person_id } = cx.actor else {
        return Err(CommandError::PersonOnly("agent_run.revert"));
    };
    let person_id = *person_id;

    let target_run = agent_runs::get_for_update(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("agent_run"))?;

    if target_run.kind == RunKind::Revert {
        return Err(CommandError::refused(
            "cannot_revert_revert_run",
            "cannot revert a revert run",
        ));
    }

    // Idempotent second revert: if this run was already reverted, report the
    // existing revert run without creating a duplicate revert or modifying books.
    if let Some(existing_revert_id) = target_run.reverted_by_run_id {
        let existing_events = agent_runs::events_for_run(&mut cx.tx, existing_revert_id).await?;
        let (rev_summary, _) = domain::analyze_run_events(&to_event_inputs(&existing_events), 0);

        cx.emit(
            "agent_run.revert_replayed",
            Some(target_run.id),
            json!({
                "target_run_id": target_run.id,
                "revert_run_id": existing_revert_id,
                "reverted_at": target_run.reverted_at,
            }),
        )
        .await?;

        return Ok(json!({
            "run_id": target_run.id,
            "revert_run_id": existing_revert_id,
            "already_reverted": true,
            "reverted_at": target_run.reverted_at,
            "counts": rev_summary.counts,
        }));
    }

    let run_events = agent_runs::events_for_run(&mut cx.tx, target_run.id).await?;
    let (_run_summary, plan) = domain::analyze_run_events(&to_event_inputs(&run_events), 0);

    // Collect EVERY blocker across all entities touched by the run before
    // mutating anything so the caller sees the full picture.
    let mut blockers: Vec<RevertBlocker> = Vec::new();

    if let Some(max_ev_id) = plan.max_event_id {
        let mut all_entities: Vec<Uuid> = Vec::with_capacity(
            plan.all_touched_entry_ids.len() + plan.all_touched_bank_txn_ids.len() + plan.all_touched_match_ids.len(),
        );
        all_entities.extend_from_slice(&plan.all_touched_entry_ids);
        all_entities.extend_from_slice(&plan.all_touched_bank_txn_ids);
        all_entities.extend_from_slice(&plan.all_touched_match_ids);

        let entry_set: HashSet<Uuid> = plan.all_touched_entry_ids.iter().copied().collect();
        let txn_set: HashSet<Uuid> = plan.all_touched_bank_txn_ids.iter().copied().collect();
        let match_set: HashSet<Uuid> = plan.all_touched_match_ids.iter().copied().collect();

        let later_events =
            agent_runs::later_events_on_entities(&mut cx.tx, max_ev_id, target_run.id, &all_entities).await?;
        for ev in later_events {
            if entry_set.contains(&ev.entity_id) && domain::is_post_run_entry_mutation_event(&ev.kind) {
                let code = if ev.kind == "journal.reversed" {
                    "entry_already_reversed"
                } else {
                    "entry_edited_since_run"
                };
                blockers.push(RevertBlocker {
                    code,
                    entity_type: "journal_entry",
                    entity_id: ev.entity_id,
                    detail: format!(
                        "journal entry {} was modified after this run ({} event #{})",
                        ev.entity_id, ev.kind, ev.id
                    ),
                });
            }
            if txn_set.contains(&ev.entity_id) && domain::is_post_run_bank_txn_mutation_event(&ev.kind) {
                blockers.push(RevertBlocker {
                    code: "bank_transaction_changed_since_run",
                    entity_type: "bank_transaction",
                    entity_id: ev.entity_id,
                    detail: format!(
                        "bank transaction {} was modified after this run ({} event #{})",
                        ev.entity_id, ev.kind, ev.id
                    ),
                });
            }
            if match_set.contains(&ev.entity_id) && domain::is_post_run_transfer_mutation_event(&ev.kind) {
                blockers.push(RevertBlocker {
                    code: "transfer_match_changed_since_run",
                    entity_type: "transaction_match",
                    entity_id: ev.entity_id,
                    detail: format!(
                        "transfer match {} was modified after this run ({} event #{})",
                        ev.entity_id, ev.kind, ev.id
                    ),
                });
            }
        }

        // Line-segment batch assignments carry entry IDs in payload rather than entity_id.
        let seg_edits = agent_runs::later_line_segment_events_for_entries(
            &mut cx.tx,
            max_ev_id,
            target_run.id,
            &plan.all_touched_entry_ids,
        )
        .await?;
        for (je_id, ev_id) in seg_edits {
            blockers.push(RevertBlocker {
                code: "entry_edited_since_run",
                entity_type: "journal_entry",
                entity_id: je_id,
                detail: format!("journal entry {je_id} had line segments modified after this run (event #{ev_id})"),
            });
        }
    }

    if plan.is_empty() {
        let blockers = domain::dedupe_blockers(blockers);
        if !blockers.is_empty() {
            return Err(revert_blocked_error(target_run.id, blockers));
        }
        let detail = if plan.not_reverted.is_empty() {
            "this run did not post any reversible ledger entries, categorizations, or matches".to_owned()
        } else {
            let kinds: Vec<&str> = plan.not_reverted.iter().map(|e| e.kind.as_str()).collect();
            format!(
                "this run did not post any reversible ledger entries, categorizations, or matches; \
                 its other changes ({}) cannot be reverted as a run and must be undone individually",
                kinds.join(", ")
            )
        };
        return Err(CommandError::refused("nothing_to_revert", detail));
    }

    // Check adjusting entries, external bank postings, and active subledger applications.
    for (orig_id, adj_id) in agent_runs::find_adjustments_for_entries(&mut cx.tx, &plan.all_touched_entry_ids).await? {
        blockers.push(RevertBlocker {
            code: "entry_has_adjustments",
            entity_type: "journal_entry",
            entity_id: orig_id,
            detail: format!("journal entry {orig_id} has linked adjustment entry {adj_id}"),
        });
    }

    for (je_id, external_txn_id) in agent_runs::find_external_active_postings_for_entries(
        &mut cx.tx,
        &plan.all_touched_entry_ids,
        &plan.all_touched_bank_txn_ids,
    )
    .await?
    {
        blockers.push(RevertBlocker {
            code: "entry_matched_since_run",
            entity_type: "journal_entry",
            entity_id: je_id,
            detail: format!("journal entry {je_id} is linked to bank transaction {external_txn_id} outside this run"),
        });
    }

    for app in agent_runs::find_later_applications_for_entries(
        &mut cx.tx,
        &plan.all_touched_entry_ids,
        &plan.all_touched_bank_txn_ids,
    )
    .await?
    {
        blockers.push(RevertBlocker {
            code: "later_application",
            entity_type: app.entity_type,
            entity_id: app.entity_id,
            detail: app.detail,
        });
    }

    // Lock and validate every bank transaction, transfer match, and journal entry
    // in canonical lock order (`transaction_matches` -> `imported_transactions` -> `journal_entries` -> `periods`).
    for item in &plan.transfer_matches {
        let Some(m) = transfers::get_for_update(&mut cx.tx, item.match_id).await? else {
            blockers.push(RevertBlocker {
                code: "transfer_match_changed_since_run",
                entity_type: "transaction_match",
                entity_id: item.match_id,
                detail: format!("transfer match {} no longer exists", item.match_id),
            });
            continue;
        };
        if m.status != MatchStatus::Confirmed || m.journal_entry_id != Some(item.journal_entry_id) {
            blockers.push(RevertBlocker {
                code: "transfer_match_changed_since_run",
                entity_type: "transaction_match",
                entity_id: item.match_id,
                detail: format!(
                    "transfer match {} is no longer confirmed on entry {} (current status: {})",
                    item.match_id,
                    item.journal_entry_id,
                    m.status.as_str()
                ),
            });
        }
        for side_id in [item.left_transaction_id, item.right_transaction_id] {
            match bank_transactions::get_for_update(&mut cx.tx, side_id).await? {
                Some(txn)
                    if txn.status == TransactionStatus::Matched
                        && txn.journal_entry_id == Some(item.journal_entry_id) => {}
                Some(txn) => blockers.push(RevertBlocker {
                    code: "bank_transaction_changed_since_run",
                    entity_type: "bank_transaction",
                    entity_id: side_id,
                    detail: format!(
                        "bank transaction {side_id} is no longer matched to transfer entry {} (current status: {})",
                        item.journal_entry_id,
                        txn.status.as_str()
                    ),
                }),
                None => blockers.push(RevertBlocker {
                    code: "bank_transaction_changed_since_run",
                    entity_type: "bank_transaction",
                    entity_id: side_id,
                    detail: format!("bank transaction {side_id} no longer exists"),
                }),
            }
        }
    }

    for item in &plan.categorizations {
        match bank_transactions::get_for_update(&mut cx.tx, item.bank_transaction_id).await? {
            Some(txn)
                if txn.status == TransactionStatus::Categorized
                    && txn.journal_entry_id == Some(item.journal_entry_id) =>
            {
                if let Some(expected_posting_id) = item.posting_id {
                    let active_posting =
                        agent_runs::find_active_posting_id_for_transaction(&mut cx.tx, item.bank_transaction_id)
                            .await?;
                    if active_posting != Some(expected_posting_id) {
                        blockers.push(RevertBlocker {
                            code: "bank_transaction_changed_since_run",
                            entity_type: "bank_transaction",
                            entity_id: item.bank_transaction_id,
                            detail: format!(
                                "bank transaction {} active posting link changed since this run",
                                item.bank_transaction_id
                            ),
                        });
                    }
                }
            }
            Some(txn) => blockers.push(RevertBlocker {
                code: "bank_transaction_changed_since_run",
                entity_type: "bank_transaction",
                entity_id: item.bank_transaction_id,
                detail: format!(
                    "bank transaction {} is no longer categorized to entry {} (current status: {})",
                    item.bank_transaction_id,
                    item.journal_entry_id,
                    txn.status.as_str()
                ),
            }),
            None => blockers.push(RevertBlocker {
                code: "bank_transaction_changed_since_run",
                entity_type: "bank_transaction",
                entity_id: item.bank_transaction_id,
                detail: format!("bank transaction {} no longer exists", item.bank_transaction_id),
            }),
        }
    }

    for item in &plan.existing_entry_matches {
        match bank_transactions::get_for_update(&mut cx.tx, item.bank_transaction_id).await? {
            Some(txn)
                if txn.status == TransactionStatus::Matched && txn.journal_entry_id == Some(item.journal_entry_id) =>
            {
                if let Some(expected_posting_id) = item.posting_id {
                    let active_posting =
                        agent_runs::find_active_posting_id_for_transaction(&mut cx.tx, item.bank_transaction_id)
                            .await?;
                    if active_posting != Some(expected_posting_id) {
                        blockers.push(RevertBlocker {
                            code: "bank_transaction_changed_since_run",
                            entity_type: "bank_transaction",
                            entity_id: item.bank_transaction_id,
                            detail: format!(
                                "bank transaction {} active match posting changed since this run",
                                item.bank_transaction_id
                            ),
                        });
                    }
                }
            }
            Some(txn) => blockers.push(RevertBlocker {
                code: "bank_transaction_changed_since_run",
                entity_type: "bank_transaction",
                entity_id: item.bank_transaction_id,
                detail: format!(
                    "bank transaction {} is no longer matched to entry {} (current status: {})",
                    item.bank_transaction_id,
                    item.journal_entry_id,
                    txn.status.as_str()
                ),
            }),
            None => blockers.push(RevertBlocker {
                code: "bank_transaction_changed_since_run",
                entity_type: "bank_transaction",
                entity_id: item.bank_transaction_id,
                detail: format!("bank transaction {} no longer exists", item.bank_transaction_id),
            }),
        }
    }

    // Check every journal entry that will be reversed (categorizations, transfers, standalone).
    let mut entries_to_reverse: Vec<Uuid> = Vec::new();
    for item in &plan.categorizations {
        entries_to_reverse.push(item.journal_entry_id);
    }
    for item in &plan.transfer_matches {
        entries_to_reverse.push(item.journal_entry_id);
    }
    for item in &plan.standalone_entries {
        entries_to_reverse.push(item.journal_entry_id);
    }
    entries_to_reverse.sort();
    entries_to_reverse.dedup();

    let mut locked_standalone_entries: BTreeMap<Uuid, visibooks_store::journal::JournalEntryRow> = BTreeMap::new();
    let standalone_set: HashSet<Uuid> = plan.standalone_entries.iter().map(|e| e.journal_entry_id).collect();
    let mut locked_periods: BTreeMap<Uuid, visibooks_store::periods::Period> = BTreeMap::new();

    for je_id in entries_to_reverse {
        let Some(je) = journal::get_for_update(&mut cx.tx, je_id).await? else {
            blockers.push(RevertBlocker {
                code: "entry_not_found",
                entity_type: "journal_entry",
                entity_id: je_id,
                detail: format!("journal entry {je_id} no longer exists"),
            });
            continue;
        };

        if je.status == EntryStatus::Reversed || je.reversed_by_id.is_some() {
            blockers.push(RevertBlocker {
                code: "entry_already_reversed",
                entity_type: "journal_entry",
                entity_id: je.id,
                detail: format!("journal entry {} has already been reversed", je.id),
            });
        } else if je.status != EntryStatus::Posted {
            blockers.push(RevertBlocker {
                code: "entry_not_posted",
                entity_type: "journal_entry",
                entity_id: je.id,
                detail: format!(
                    "journal entry {} is not posted (current status: {})",
                    je.id,
                    je.status.as_str()
                ),
            });
        } else if je.entry_type == EntryType::Reversing {
            blockers.push(RevertBlocker {
                code: "entry_is_reversing",
                entity_type: "journal_entry",
                entity_id: je.id,
                detail: format!("journal entry {} is a reversing entry and cannot be reversed", je.id),
            });
        }

        let period = if let Some(p) = locked_periods.get(&je.period_id) {
            Some(p)
        } else {
            if let Some(p) = periods::get_for_update(&mut cx.tx, je.period_id).await? {
                locked_periods.insert(p.id, p);
            }
            locked_periods.get(&je.period_id)
        };
        match period {
            Some(p) if p.status.accepts_edits() => {}
            Some(p) => blockers.push(RevertBlocker {
                code: "period_closed",
                entity_type: "period",
                entity_id: p.id,
                detail: format!(
                    "period '{}' ({} to {}) covering journal entry {} is closed",
                    p.name, p.start_date, p.end_date, je.id
                ),
            }),
            None => blockers.push(RevertBlocker {
                code: "period_closed",
                entity_type: "journal_entry",
                entity_id: je.id,
                detail: format!("period {} covering journal entry {} was not found", je.period_id, je.id),
            }),
        }

        if standalone_set.contains(&je.id) {
            locked_standalone_entries.insert(je.id, je);
        }
    }

    let blockers = domain::dedupe_blockers(blockers);
    if !blockers.is_empty() {
        return Err(revert_blocked_error(target_run.id, blockers));
    }

    // All checks passed: create the revert run and execute every reversal/unlink
    // in one transaction through the existing reversal and undo paths.
    let revert_run = agent_runs::create_revert_run(&mut cx.tx, cx.company_id, target_run.id, person_id, cx.now).await?;
    let prev_run_id = cx.run_id.replace(revert_run.id);

    let exec_res = execute_revert_plan(
        cx,
        &target_run,
        &revert_run,
        &plan,
        locked_standalone_entries,
        locked_periods,
    )
    .await;

    if exec_res.is_err() {
        cx.run_id = prev_run_id;
    }

    exec_res
}

fn revert_blocked_error(run_id: Uuid, blockers: Vec<RevertBlocker>) -> CommandError {
    let count = blockers.len();
    let mut extra = Map::new();
    extra.insert("run_id".into(), json!(run_id));
    extra.insert("blockers".into(), json!(blockers));
    CommandError::refused_with(
        "revert_blocked",
        format!("cannot revert run {run_id}: {count} blocker(s) prevent reversal"),
        extra,
    )
}

async fn execute_revert_plan(
    cx: &mut Cx<'_>,
    target_run: &AgentRunRow,
    revert_run: &AgentRunRow,
    plan: &domain::RevertPlan,
    mut locked_standalone_entries: BTreeMap<Uuid, visibooks_store::journal::JournalEntryRow>,
    locked_periods: BTreeMap<Uuid, visibooks_store::periods::Period>,
) -> Result<Value, CommandError> {
    let mut reverted_links: Vec<RevertedLinkView> = Vec::with_capacity(plan.existing_entry_matches.len());
    let mut reverted_categorizations: Vec<RevertedCategorizationView> = Vec::with_capacity(plan.categorizations.len());
    let mut reverted_transfers: Vec<RevertedTransferView> = Vec::with_capacity(plan.transfer_matches.len());
    let mut reverted_entries: Vec<RevertedEntryView> = Vec::with_capacity(plan.standalone_entries.len());

    // 1. Detach existing-entry bank matches first (leaves pre-existing entries intact).
    for item in &plan.existing_entry_matches {
        let outcome = bank_txn_cmd::unlink_one(cx, item.bank_transaction_id).await?;
        reverted_links.push(RevertedLinkView {
            bank_transaction_id: outcome.transaction.id,
            journal_entry_id: outcome.journal_entry_id,
            amount_cents: item.amount_cents,
        });
    }

    // 2. Unlink categorized bank rows (returns row to pending, closes active
    //    posting link, releases clearing settlements, reverses its journal entry).
    for item in &plan.categorizations {
        let outcome = bank_txn_cmd::unlink_one(cx, item.bank_transaction_id).await?;
        reverted_categorizations.push(RevertedCategorizationView {
            bank_transaction_id: outcome.transaction.id,
            journal_entry_id: outcome.journal_entry_id,
            reversal_entry_id: outcome.reversal_entry_id,
            amount_cents: item.amount_cents,
        });
    }

    // 3. Unlink confirmed transfer matches (returns both rows to pending, marks
    //    match ended, reverses the transfer journal entry).
    for item in &plan.transfer_matches {
        let outcome = transfer_cmd::unlink_by_id_in_tx(cx, item.match_id).await?;
        reverted_transfers.push(RevertedTransferView {
            match_id: outcome.transaction_match.id,
            left_transaction_id: outcome.transaction_match.left_transaction.id,
            right_transaction_id: outcome.transaction_match.right_transaction.id,
            journal_entry_id: item.journal_entry_id,
            reversal_entry_id: outcome.reversal_entry_id,
            amount_cents: item.amount_cents,
        });
    }

    // 4. Reverse standalone posted journal entries via the canonical reversal path.
    for item in &plan.standalone_entries {
        let je = locked_standalone_entries
            .remove(&item.journal_entry_id)
            .ok_or(CommandError::NotFound("journal_entry"))?;
        let period = locked_periods
            .get(&je.period_id)
            .ok_or_else(|| CommandError::refused("period_not_found", "period not found"))?;
        let (_updated_orig, reversal) = journal_cmd::reverse_entry_in_tx(cx, je, period, None).await?;
        reverted_entries.push(RevertedEntryView {
            journal_entry_id: item.journal_entry_id,
            reversal_entry_id: reversal.id,
            total_debits_cents: item.total_debits_cents,
            total_credits_cents: item.total_credits_cents,
        });
    }

    agent_runs::mark_reverted(&mut cx.tx, target_run.id, revert_run.id, cx.now)
        .await?
        .ok_or_else(|| CommandError::Conflict(format!("run {} was already reverted", target_run.id)))?;

    let counts = json!({
        "entries_reversed": reverted_entries.len() + reverted_categorizations.len() + reverted_transfers.len(),
        "standalone_entries_reversed": reverted_entries.len(),
        "categorizations_unlinked": reverted_categorizations.len(),
        "transfer_matches_unlinked": reverted_transfers.len(),
        "existing_entry_matches_unlinked": reverted_links.len(),
    });

    cx.emit(
        "agent_run.reverted",
        Some(target_run.id),
        json!({
            "target_run_id": target_run.id,
            "revert_run_id": revert_run.id,
            "counts": counts,
            "reverted_entry_ids": reverted_entries.iter().map(|e| e.journal_entry_id).collect::<Vec<_>>(),
            "reverted_categorization_ids": reverted_categorizations.iter().map(|c| c.bank_transaction_id).collect::<Vec<_>>(),
            "reverted_transfer_match_ids": reverted_transfers.iter().map(|t| t.match_id).collect::<Vec<_>>(),
            "reverted_link_ids": reverted_links.iter().map(|l| l.bank_transaction_id).collect::<Vec<_>>(),
            "not_reverted": plan.not_reverted,
            "draft_entry_ids_left": plan.draft_entry_ids,
        }),
    )
    .await?;

    Ok(json!({
        "run_id": target_run.id,
        "revert_run_id": revert_run.id,
        "already_reverted": false,
        "reverted_at": cx.now,
        "reverted": {
            "entries": reverted_entries,
            "categorizations": reverted_categorizations,
            "transfer_matches": reverted_transfers,
            "links": reverted_links,
        },
        "counts": counts,
        // Changes revert leaves in place, listed so nothing is silently skipped.
        "not_reverted": {
            "events": plan.not_reverted,
            "draft_entry_ids": plan.draft_entry_ids,
        },
    }))
}
