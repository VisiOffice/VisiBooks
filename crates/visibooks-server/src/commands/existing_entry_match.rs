use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::bank_transaction::TransactionStatus;
use visibooks_domain::existing_entry_match::{
    self as domain, IneligibilityReason, MATCH_EXISTING_ENTRY_V1, MATCH_LINEAGE_RELATIONSHIP, MatchEntryInput,
    MatchEntryLine, MatchTransactionInput,
};
use visibooks_domain::ledger::{EntryKind, EntrySource, EntryStatus, EntryType};
use visibooks_store::bank_transactions::{self, OpenPostingLink, WriteError};
use visibooks_store::events::ActorKind;
use visibooks_store::existing_entry_match::{self as store_match, EvaluatedMatchCandidate};
use visibooks_store::journal::{self, AccountSummary};
use visibooks_store::mutation_decisions::{self, NewMutationDecision};

use super::{CommandError, Cx, bank_transaction, journal as journal_cmd, parse};
use crate::Actor;

pub async fn run(cx: &mut Cx<'_>, name: &str, input: Value) -> Result<Value, CommandError> {
    match name {
        "bank_transaction.match_candidates" => match_candidates(cx, parse(input)?).await,
        "bank_transaction.match" => match_transaction(cx, parse(input)?).await,
        _ => Err(CommandError::Unknown(name.to_owned())),
    }
}

fn write_err(e: WriteError) -> CommandError {
    match e {
        WriteError::DuplicateActivePosting => CommandError::refused(
            "duplicate_active_posting",
            "transaction already has an active posting link",
        ),
        WriteError::InvalidStatusTransition => CommandError::refused(
            "invalid_status_transition",
            "invalid imported transaction status transition",
        ),
        WriteError::ForeignKeyViolation(c) => {
            CommandError::refused("reference_not_found", format!("invalid reference ({c})"))
        }
        other => CommandError::Internal(anyhow::anyhow!("{other}")),
    }
}

#[derive(Serialize)]
struct MatchCandidateView {
    id: Uuid,
    journal_entry_id: Uuid,
    period_id: Uuid,
    entry_date: NaiveDate,
    memo: Option<String>,
    status: EntryStatus,
    entry_type: EntryType,
    source: EntrySource,
    kind: EntryKind,
    contact_id: Option<Uuid>,
    posted_at: Option<DateTime<Utc>>,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
    total_debits: Cents,
    total_credits: Cents,
    account_summaries: Vec<AccountSummary>,
    date_distance_days: i64,
    eligible: bool,
    reasons: Vec<IneligibilityReason>,
}

impl From<EvaluatedMatchCandidate> for MatchCandidateView {
    fn from(c: EvaluatedMatchCandidate) -> Self {
        Self {
            id: c.id,
            journal_entry_id: c.id,
            period_id: c.period_id,
            entry_date: c.entry_date,
            memo: c.memo,
            status: c.status,
            entry_type: c.entry_type,
            source: c.source,
            kind: c.kind,
            contact_id: c.contact_id,
            posted_at: c.posted_at,
            created_at: c.created_at,
            updated_at: c.updated_at,
            total_debits: c.total_debits,
            total_credits: c.total_credits,
            account_summaries: c.account_summaries,
            date_distance_days: c.date_distance_days,
            eligible: c.decision.eligible,
            reasons: c.decision.reasons,
        }
    }
}

// ── bank_transaction.match_candidates ─────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MatchCandidatesInput {
    id: Uuid,
    limit: Option<usize>,
    #[serde(default)]
    include_ineligible: bool,
}

async fn match_candidates(cx: &mut Cx<'_>, input: MatchCandidatesInput) -> Result<Value, CommandError> {
    let limit = domain::validate_candidates_limit(input.limit).map_err(|e| CommandError::Invalid(e.to_string()))?;

    let txn = bank_transactions::get(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("bank_transaction"))?;

    let row_reasons = domain::check_row_prerequisites(txn.status, txn.feed_account_gl_account_id);
    let candidates =
        store_match::list_candidates(&mut cx.tx, cx.company_id, &txn, limit, input.include_ineligible).await?;

    let count = candidates.len();
    let views: Vec<MatchCandidateView> = candidates.into_iter().map(MatchCandidateView::from).collect();

    Ok(json!({
        "transaction": {
            "id": txn.id,
            "feed_account_id": txn.feed_account_id,
            "feed_account_gl_account_id": txn.feed_account_gl_account_id,
            "posted_on": txn.posted_on,
            "description": txn.description,
            "amount_cents": txn.amount_cents,
            "status": txn.status,
        },
        "eligible": row_reasons.is_empty(),
        "reasons": row_reasons,
        "count": count,
        "candidates": views,
    }))
}

// ── bank_transaction.match ────────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MatchInput {
    id: Uuid,
    journal_entry_id: Uuid,
}

fn actor_decision_meta(actor: &Actor) -> (ActorKind, Option<Uuid>, &'static str) {
    match actor {
        Actor::Person { person_id } => (ActorKind::Person, Some(*person_id), "bank_transaction.match"),
        Actor::Agent { key_id, .. } => (ActorKind::Agent, Some(*key_id), "agent.bank_transaction.match"),
        Actor::System => (ActorKind::System, None, "system.bank_transaction.match"),
    }
}

async fn match_transaction(cx: &mut Cx<'_>, input: MatchInput) -> Result<Value, CommandError> {
    // Lock imported_transactions first, then journal_entries — the same lock
    // order used by `bank_transaction.unlink` — so concurrent matches against
    // the same row or the same entry serialize cleanly without deadlock.
    let before = bank_transactions::get_for_update(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("bank_transaction"))?;
    let entry = journal::get_for_update(&mut cx.tx, input.journal_entry_id)
        .await?
        .ok_or(CommandError::NotFound("journal_entry"))?;

    // Idempotent replay: already matched to this exact journal entry.
    if before.status == TransactionStatus::Matched && before.journal_entry_id == Some(entry.id) {
        return Err(CommandError::NoChange("bank_transaction.match"));
    }

    let lines = journal::list_lines(&mut cx.tx, entry.id).await?;
    let claimed_on_feed_gl_account = match before.feed_account_gl_account_id {
        Some(gl_id) => store_match::is_claimed_on_gl_account(&mut cx.tx, entry.id, gl_id, before.id).await?,
        None => false,
    };

    let txn_input = MatchTransactionInput {
        id: before.id,
        company_id: cx.company_id,
        status: before.status,
        posted_on: before.posted_on,
        amount_cents: before.amount_cents,
        feed_gl_account_id: before.feed_account_gl_account_id,
    };
    let entry_input = MatchEntryInput {
        id: entry.id,
        company_id: cx.company_id,
        status: entry.status,
        entry_date: entry.entry_date,
        lines: lines
            .iter()
            .map(|l| MatchEntryLine {
                account_id: l.account_id,
                side: l.side,
                amount: l.amount,
            })
            .collect(),
        claimed_on_feed_gl_account,
    };

    let decision = domain::evaluate_match(&txn_input, &entry_input);
    let evidence_json = serde_json::to_value(&decision.evidence).map_err(|e| CommandError::Internal(e.into()))?;
    let (initiator_kind, initiator_id, source) = actor_decision_meta(cx.actor);

    if !decision.is_eligible() {
        // Persist the rejected MATCH_EXISTING_ENTRY_V1 audit decision outside
        // `cx.tx` (which rolls back on error) when committing, never in preview.
        if !cx.preview {
            let mut audit_tx = cx.store.begin(cx.company_id).await?;
            let audit_run_id = super::agent_run::ensure_run_for_audit_tx(
                &mut audit_tx,
                cx.company_id,
                cx.actor,
                cx.run_id,
                source,
                cx.now,
            )
            .await?;
            mutation_decisions::record(
                &mut audit_tx,
                NewMutationDecision {
                    company_id: cx.company_id,
                    policy_name: decision.policy_name,
                    policy_version: decision.policy_version,
                    action: decision.action,
                    outcome: decision.outcome,
                    reason: decision.reason,
                    source,
                    evidence: &evidence_json,
                    initiator_kind,
                    initiator_id,
                    subject_id: Some(before.id),
                    run_id: audit_run_id,
                    at: cx.now,
                },
            )
            .await?;
            audit_tx.commit().await?;
        }
        return Err(CommandError::refused("match_ineligible", decision.refusal_detail()));
    }

    let recorded_decision = mutation_decisions::record(
        &mut cx.tx,
        NewMutationDecision {
            company_id: cx.company_id,
            policy_name: decision.policy_name,
            policy_version: decision.policy_version,
            action: decision.action,
            outcome: decision.outcome,
            reason: decision.reason,
            source,
            evidence: &evidence_json,
            initiator_kind,
            initiator_id,
            subject_id: Some(before.id),
            run_id: cx.run_id,
            at: cx.now,
        },
    )
    .await?;

    let posting_evidence = json!({
        "relationship": MATCH_LINEAGE_RELATIONSHIP,
        "policy_id": MATCH_EXISTING_ENTRY_V1,
    });
    let (updated, posting) = bank_transactions::link_to_journal_entry(
        &mut cx.tx,
        cx.company_id,
        before.id,
        TransactionStatus::Matched,
        entry.id,
        &OpenPostingLink {
            created_by_kind: Some(initiator_kind),
            created_by_id: initiator_id,
            mutation_decision_id: Some(recorded_decision.id),
            rule_type: None,
            rule_id: None,
            rule_version: None,
            rule_version_id: None,
            evidence: &posting_evidence,
        },
        cx.now,
    )
    .await
    .map_err(write_err)?;

    let prev_decision_id = cx.mutation_decision_id.replace(recorded_decision.id);
    let emit_res = cx
        .emit(
            "bank_transaction.matched",
            Some(updated.id),
            json!({
                "bank_transaction_id": updated.id,
                "feed_account_id": updated.feed_account_id,
                "feed_account_gl_account_id": updated.feed_account_gl_account_id,
                "journal_entry_id": entry.id,
                "posting_id": posting.id,
                "from_status": before.status,
                "to_status": updated.status,
                "amount_cents": updated.amount_cents,
                "posted_on": updated.posted_on,
                "entry_date": entry.entry_date,
                "match_decision_id": recorded_decision.id,
                "mutation_decision_id": recorded_decision.id,
                "mutation_policy": decision,
            }),
        )
        .await;
    cx.mutation_decision_id = prev_decision_id;
    emit_res?;

    let journal_entry = journal_cmd::serialize_detail(cx, entry).await?;
    let transaction = bank_transaction::serialize_transaction_view(updated)?;

    Ok(json!({
        "transaction": transaction,
        "journal_entry": journal_entry,
        "posting": posting,
        "match_decision_id": recorded_decision.id,
        "decision": decision,
    }))
}
