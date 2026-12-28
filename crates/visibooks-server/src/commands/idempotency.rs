//! Command-dispatcher idempotency helpers and the `idempotency.purge` command
//! (issue #276).
//!
//! Reuses `payvy_receipts` (`PayvyReceiptKind::CommandIdempotency`) and
//! [`visibooks_store::payvy::claim_receipt`] inside the command's own
//! transaction:
//! - Scoped per `(company_id, actor, command_name, key)`.
//! - Stores the canonical SHA-256 hash of the input and the finalized JSON
//!   result in the same transaction as the command.
//! - Same key + same input -> returns the stored result without running again
//!   (and without appending duplicate events or consuming a second confirm token).
//! - Same key + different input -> refused with `idempotency_key_reused` (409).
//! - Preview runs and `Read` commands never claim or store receipts.
//! - Failed / rolled-back commands roll back their uncommitted receipt claim so
//!   retries can succeed cleanly once the error is resolved.

use chrono::{DateTime, Duration, Utc};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use uuid::Uuid;
use visibooks_domain::commands::{CommandSpec, RiskTier};
use visibooks_domain::payvy::{
    PayvyReceiptKind, command_idempotency_receipt_key, compute_command_input_hash,
    validate_command_idempotency_retention_days, validate_idempotency_key,
};
use visibooks_store::Tx;
use visibooks_store::payvy::{self as payvy_store, ClaimOutcome, PayvyStoreError};

use super::{CommandError, Cx, parse};
use crate::{Actor, AppState};

/// Active uncommitted idempotency claim held for the duration of one command's
/// transaction.
#[derive(Debug, Clone)]
pub(crate) struct IdempotencyClaim {
    pub receipt_id: Uuid,
    pub actor_tag: String,
    pub command_name: &'static str,
}

/// Outcome of [`begin_in_tx`] inside the command transaction.
#[derive(Debug)]
pub(crate) enum BeginOutcome {
    /// Proceed with executing the command; if `Some`, attach the result before commit.
    Proceed(Option<IdempotencyClaim>),
    /// A committed receipt matched `(company, actor, command, key, input_hash)`.
    /// Roll back and return this exact stored result without executing again.
    Replay(Value),
}

/// Validates an optional client-supplied `idempotency_key` using the same rules
/// as the public v1 API (`1..=255` printable bytes, trimmed, no ASCII control
/// characters).
pub(crate) fn validate_key(raw: Option<&str>) -> Result<Option<&str>, CommandError> {
    match raw {
        None => Ok(None),
        Some(s) => validate_idempotency_key(s)
            .map(Some)
            .map_err(|r| CommandError::Invalid(r.message)),
    }
}

pub(crate) fn actor_tag(actor: &Actor) -> String {
    match actor {
        Actor::Person { person_id } => format!("person:{person_id}"),
        Actor::Agent { key_id, .. } => format!("agent:{key_id}"),
        Actor::System => "system".to_owned(),
    }
}

/// Claims or replays a command-dispatcher idempotency receipt inside `tx`.
///
/// Preview runs and `Read` commands are never recorded and always proceed with
/// `None`. Concurrent calls with the same `(company, actor, command, key)`
/// serialize on PostgreSQL's unique index inside `claim_receipt`.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn begin_in_tx(
    tx: &mut Tx,
    company_id: Uuid,
    actor: &Actor,
    spec: &'static CommandSpec,
    input: &Value,
    preview: bool,
    key: Option<&str>,
    now: DateTime<Utc>,
) -> Result<BeginOutcome, CommandError> {
    if preview || spec.tier == RiskTier::Read {
        return Ok(BeginOutcome::Proceed(None));
    }
    let Some(key) = key else {
        return Ok(BeginOutcome::Proceed(None));
    };

    let tag = actor_tag(actor);
    let receipt_key = command_idempotency_receipt_key(&tag, spec.name, key);
    let input_hash = compute_command_input_hash(input);

    match payvy_store::claim_receipt(
        tx,
        company_id,
        PayvyReceiptKind::CommandIdempotency,
        &receipt_key,
        &input_hash,
        now,
    )
    .await
    {
        Ok(ClaimOutcome::Claimed(receipt)) => Ok(BeginOutcome::Proceed(Some(IdempotencyClaim {
            receipt_id: receipt.id,
            actor_tag: tag,
            command_name: spec.name,
        }))),
        Ok(ClaimOutcome::Replay(existing)) => {
            let Some(body) = existing.response_body else {
                return Err(CommandError::Conflict(
                    "idempotency receipt is incomplete; retry with a new key".into(),
                ));
            };
            let stored: Value = serde_json::from_str(&body)
                .map_err(|e| CommandError::Internal(anyhow::anyhow!("corrupt idempotency receipt payload: {e}")))?;
            Ok(BeginOutcome::Replay(stored))
        }
        Ok(ClaimOutcome::BodyMismatch { .. }) => Err(CommandError::conflict_with(
            "idempotency_key_reused",
            "idempotency_key was already used with different input",
            Map::new(),
        )),
        Err(PayvyStoreError::Busy) => Err(CommandError::conflict_with(
            "busy",
            "ledger is busy; retry the same request",
            Map::new(),
        )),
        Err(e) => Err(CommandError::Internal(anyhow::anyhow!(e))),
    }
}

fn build_stored_value(value: &Value, events: &[i64], mutation_decision_id: Option<Uuid>) -> Value {
    let mut stored = value.clone();
    if let Value::Object(map) = &mut stored {
        if !events.is_empty() {
            map.insert("event_ids".into(), json!(events));
        }
        if let Some(decision_id) = mutation_decision_id {
            map.insert("mutation_decision_id".into(), json!(decision_id));
        }
    }
    stored
}

/// Persists the finalized command result onto the claimed receipt inside the
/// command's transaction right before commit.
pub(crate) async fn finish_in_tx(
    tx: &mut Tx,
    claim: Option<&IdempotencyClaim>,
    value: &Value,
    events: &[i64],
    mutation_decision_id: Option<Uuid>,
    now: DateTime<Utc>,
) -> Result<(), CommandError> {
    let Some(claim) = claim else {
        return Ok(());
    };
    let stored = build_stored_value(value, events, mutation_decision_id);
    let body_text = serde_json::to_string(&stored)
        .map_err(|e| CommandError::Internal(anyhow::anyhow!("failed to serialize idempotency result: {e}")))?;
    payvy_store::attach_command_result(
        tx,
        claim.receipt_id,
        &claim.actor_tag,
        claim.command_name,
        &body_text,
        now,
    )
    .await
    .map_err(|e| match e {
        PayvyStoreError::Busy => {
            CommandError::conflict_with("busy", "ledger is busy; retry the same request", Map::new())
        }
        other => CommandError::Internal(anyhow::anyhow!(other)),
    })?;
    Ok(())
}

/// Best-effort refresh of a committed receipt's cached response when
/// post-commit email outbox dispatch enriches the returned payload/events.
pub(crate) async fn refresh_after_outbox(
    state: &AppState,
    company_id: Uuid,
    claim: Option<&IdempotencyClaim>,
    value: &Value,
    events: &[i64],
    mutation_decision_id: Option<Uuid>,
    now: DateTime<Utc>,
) {
    let Some(claim) = claim else {
        return;
    };
    let stored = build_stored_value(value, events, mutation_decision_id);
    let Ok(body_text) = serde_json::to_string(&stored) else {
        return;
    };
    let Ok(mut tx) = state.store.begin(company_id).await else {
        return;
    };
    if let Err(err) = payvy_store::attach_command_result(
        &mut tx,
        claim.receipt_id,
        &claim.actor_tag,
        claim.command_name,
        &body_text,
        now,
    )
    .await
    {
        tracing::warn!(receipt_id = %claim.receipt_id, error = %err, "failed to refresh idempotency receipt after post-commit outbox dispatch");
        tx.rollback().await.ok();
        return;
    }
    if let Err(err) = tx.commit().await {
        tracing::warn!(receipt_id = %claim.receipt_id, error = %err, "failed to commit refreshed idempotency receipt");
    }
}

// ── Registered `idempotency.*` commands ──────────────────────────────────────

pub async fn run(cx: &mut Cx<'_>, name: &str, input: Value) -> Result<Value, CommandError> {
    match name {
        "idempotency.purge" => purge(cx, parse(input)?).await,
        _ => Err(CommandError::Unknown(name.to_owned())),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PurgeInput {
    #[serde(default)]
    older_than_days: Option<i64>,
}

async fn purge(cx: &mut Cx<'_>, input: PurgeInput) -> Result<Value, CommandError> {
    let retention_days = match input.older_than_days {
        Some(days) => validate_command_idempotency_retention_days(days).map_err(CommandError::Invalid)?,
        None => cx.state.idempotency_retention_days,
    };
    let cutoff = cx.now - Duration::days(retention_days);
    let deleted_count = payvy_store::purge_expired_command_receipts(&mut cx.tx, cutoff).await?;

    cx.emit(
        "idempotency.purged",
        None,
        json!({
            "deleted_count": deleted_count,
            "retention_days": retention_days,
            "cutoff": cutoff,
        }),
    )
    .await?;

    Ok(json!({
        "deleted_count": deleted_count,
        "retention_days": retention_days,
        "cutoff": cutoff,
    }))
}
