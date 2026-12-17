//! CSV-to-live feed overlap review commands (`feed_overlap.candidates`,
//! `feed_overlap.decide`) and persisted overlap-hold resolution for post-import
//! automation.

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as BASE64_URL;
use chrono::{DateTime, Duration, Utc};
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::Sha256;
use subtle::ConstantTimeEq;
use uuid::Uuid;
use visibooks_domain::feed_overlap::{
    self as domain, CANDIDATE_LIMIT, DATE_WINDOW_DAYS, OverlapDecisionKind, OverlapHoldStatus, OverlapRowSnapshot,
    OverlapRuleError, OverlapSnapshot, PAGE_SIZE, PREVIEW_TOKEN_TTL_MINUTES, RESOLUTION_FEED_OVERLAP_DUPLICATE,
};
use visibooks_store::bank_transactions::{self, ImportedTransaction};
use visibooks_store::feed_overlaps::{self, UpsertDecision, WriteError};
use visibooks_store::{accounts, connections};

use super::{CommandError, Cx, parse};
use crate::Actor;

type HmacSha256 = Hmac<Sha256>;

const OVERLAP_TOKEN_PURPOSE: &[u8] = b"visibooks-feed-overlap-v1";
const OVERLAP_TOKEN_VERSION: u8 = 1;

pub async fn run(cx: &mut Cx<'_>, name: &str, input: Value) -> Result<Value, CommandError> {
    match name {
        "feed_overlap.candidates" => candidates(cx, parse(input)?).await,
        "feed_overlap.decide" => decide(cx, parse(input)?).await,
        _ => Err(CommandError::Unknown(name.to_owned())),
    }
}

fn rule_err(e: OverlapRuleError) -> CommandError {
    match e {
        OverlapRuleError::NotPendingOrPosted | OverlapRuleError::StaleEvidence => {
            CommandError::conflict_with("stale_evidence", e.to_string(), Map::new())
        }
        OverlapRuleError::ExclusionBlocked(blockers) => {
            let msg = format!("Remove linked records before excluding: {}.", blockers.join(", "));
            let mut extra = Map::new();
            extra.insert("exclusion_blockers".into(), json!(blockers));
            CommandError::conflict_with("exclusion_blocked", msg, extra)
        }
        OverlapRuleError::OriginalRequired | OverlapRuleError::OriginalForbiddenForKeep => {
            CommandError::Invalid(e.to_string())
        }
        other => CommandError::refused(other.code(), other.to_string()),
    }
}

fn write_err(e: WriteError) -> CommandError {
    match e {
        WriteError::OriginalAlreadyExcluded | WriteError::DuplicateIncomingDecision => CommandError::conflict_with(
            "stale_evidence",
            "Another review changed one of these transactions. Refresh the review.",
            Map::new(),
        ),
        WriteError::InvalidDecisionConstraint => CommandError::Invalid(e.to_string()),
        WriteError::ForeignKeyViolation(c) => {
            CommandError::refused("reference_not_found", format!("invalid reference ({c})"))
        }
        WriteError::Db(err) => CommandError::Internal(err),
    }
}

fn stale_token_err() -> CommandError {
    CommandError::conflict_with(
        "stale_evidence",
        "This review expired. Refresh and compare the rows again.",
        Map::new(),
    )
}

fn to_row_snapshot(txn: &ImportedTransaction) -> OverlapRowSnapshot {
    OverlapRowSnapshot {
        id: txn.id,
        feed_id: txn.feed_account_id,
        date: txn.posted_on,
        amount_cents: txn.amount_cents,
        currency: txn.currency.clone(),
        description: txn.description.clone(),
        status: txn.status,
        journal_entry_id: txn.journal_entry_id,
        resolution_type: txn.resolution_type.clone(),
        updated_at: domain::format_timestamp_micros(txn.updated_at),
    }
}

async fn build_snapshot_in_tx(
    cx: &mut Cx<'_>,
    account_id: Uuid,
    incoming: &ImportedTransaction,
) -> Result<OverlapSnapshot, CommandError> {
    let raw_candidates = feed_overlaps::list_candidates_for_incoming(
        &mut cx.tx,
        account_id,
        incoming.id,
        incoming.posted_on,
        incoming.amount_cents,
        &incoming.currency,
        CANDIDATE_LIMIT + 1,
    )
    .await?;

    let more_candidates = raw_candidates.len() > CANDIDATE_LIMIT;
    let candidates = raw_candidates
        .iter()
        .take(CANDIDATE_LIMIT)
        .map(to_row_snapshot)
        .collect();

    Ok(OverlapSnapshot {
        company_id: cx.company_id,
        feed_id: incoming.feed_account_id,
        account_id,
        incoming: to_row_snapshot(incoming),
        candidates,
        more_candidates,
    })
}

// ── Signed 30-minute preview token ────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PreviewTokenPayload {
    v: u8,
    exp: i64,
    company_id: Uuid,
    feed_id: Uuid,
    account_id: Uuid,
    incoming_id: Uuid,
    candidate_ids: Vec<Uuid>,
    digest: String,
}

fn sign_preview_token(key: &[u8; 32], snapshot: &OverlapSnapshot, digest: &str, now: DateTime<Utc>) -> String {
    let payload = PreviewTokenPayload {
        v: OVERLAP_TOKEN_VERSION,
        exp: (now + Duration::minutes(PREVIEW_TOKEN_TTL_MINUTES)).timestamp(),
        company_id: snapshot.company_id,
        feed_id: snapshot.feed_id,
        account_id: snapshot.account_id,
        incoming_id: snapshot.incoming.id,
        candidate_ids: snapshot.candidates.iter().map(|c| c.id).collect(),
        digest: digest.to_owned(),
    };
    let encoded = BASE64_URL.encode(serde_json::to_vec(&payload).expect("serialize preview token payload"));
    let mut mac = HmacSha256::new_from_slice(key).expect("hmac key");
    mac.update(OVERLAP_TOKEN_PURPOSE);
    mac.update(&[0]);
    mac.update(encoded.as_bytes());
    let sig = hex::encode(mac.finalize().into_bytes());
    format!("{encoded}.{sig}")
}

fn verify_preview_token(
    key: &[u8; 32],
    token: &str,
    company_id: Uuid,
    feed_id: Uuid,
    incoming_id: Uuid,
    now: DateTime<Utc>,
) -> Result<PreviewTokenPayload, CommandError> {
    let (encoded, sig_hex) = token.split_once('.').ok_or_else(stale_token_err)?;
    let mut mac = HmacSha256::new_from_slice(key).expect("hmac key");
    mac.update(OVERLAP_TOKEN_PURPOSE);
    mac.update(&[0]);
    mac.update(encoded.as_bytes());
    let expected_sig = hex::encode(mac.finalize().into_bytes());

    if !bool::from(expected_sig.as_bytes().ct_eq(sig_hex.as_bytes())) {
        return Err(stale_token_err());
    }

    let payload_bytes = BASE64_URL.decode(encoded).map_err(|_| stale_token_err())?;
    let payload: PreviewTokenPayload = serde_json::from_slice(&payload_bytes).map_err(|_| stale_token_err())?;

    if payload.v != OVERLAP_TOKEN_VERSION
        || payload.company_id != company_id
        || payload.feed_id != feed_id
        || payload.incoming_id != incoming_id
        || now.timestamp() > payload.exp
    {
        return Err(stale_token_err());
    }

    Ok(payload)
}

// ── Persisted overlap hold query for automation ───────────────────────────────

/// Returns both sides of every unresolved CSV-to-live overlap in `cx.company_id`
/// from the persisted `feed_overlap_holds` / `feed_overlap_candidates` tables.
///
/// Only rows marked `dirty` (evidence changed while a `keep` decision existed)
/// have their snapshot digest re-evaluated before querying persisted holds.
pub(crate) async fn deferred_transaction_ids_in_tx(cx: &mut Cx<'_>) -> Result<Vec<Uuid>, CommandError> {
    let dirty_holds = feed_overlaps::list_dirty_holds(&mut cx.tx).await?;
    for hold in dirty_holds {
        let decision = feed_overlaps::find_decision_for_incoming(&mut cx.tx, hold.incoming_transaction_id).await?;
        let Some(decision) = decision.filter(|d| d.decision == OverlapDecisionKind::Keep) else {
            feed_overlaps::set_hold_status(
                &mut cx.tx,
                hold.incoming_transaction_id,
                OverlapHoldStatus::Held,
                None,
                cx.now,
            )
            .await?;
            continue;
        };

        let Some(incoming) = bank_transactions::get(&mut cx.tx, hold.incoming_transaction_id).await? else {
            continue;
        };
        let snapshot = build_snapshot_in_tx(cx, hold.account_id, &incoming).await?;
        let digest = domain::snapshot_digest(&snapshot);
        let next_status = if domain::is_kept_for_snapshot(Some((decision.decision, &decision.snapshot_digest)), &digest)
        {
            OverlapHoldStatus::Kept
        } else {
            OverlapHoldStatus::Held
        };
        feed_overlaps::set_hold_status(
            &mut cx.tx,
            hold.incoming_transaction_id,
            next_status,
            Some(&digest),
            cx.now,
        )
        .await?;
    }

    Ok(feed_overlaps::list_held_deferred_transaction_ids(&mut cx.tx).await?)
}

// ── feed_overlap.candidates ───────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CandidatesInput {
    feed_account_id: Uuid,
    after: Option<Uuid>,
}

async fn candidates(cx: &mut Cx<'_>, input: CandidatesInput) -> Result<Value, CommandError> {
    let feed = connections::get_feed_account(&mut cx.tx, input.feed_account_id)
        .await?
        .ok_or(CommandError::NotFound("feed_account"))?;
    let conn = connections::get_connection(&mut cx.tx, feed.connection_id)
        .await?
        .ok_or(CommandError::NotFound("connection"))?;

    let account_id = domain::validate_live_feed(conn.provider, feed.account_id).map_err(rule_err)?;
    let ledger = accounts::get_by_id(&mut cx.tx, account_id)
        .await?
        .ok_or_else(|| rule_err(OverlapRuleError::InvalidFeedAccount))?;

    let (page, next_after) =
        feed_overlaps::list_pending_page_for_feed(&mut cx.tx, feed.id, input.after, PAGE_SIZE).await?;
    let scanned = page.len();
    let token_key = cx.credential_cipher.derive_purpose_key(OVERLAP_TOKEN_PURPOSE);

    let mut rows = Vec::new();
    for entry in page {
        // Fast path via persisted holds: skip rows with no candidates or an
        // up-to-date `kept` hold without querying candidate rows.
        match entry.hold_status {
            None | Some(OverlapHoldStatus::Kept) => continue,
            Some(OverlapHoldStatus::Held | OverlapHoldStatus::Dirty) => {}
        }

        let snapshot = build_snapshot_in_tx(cx, account_id, &entry.transaction).await?;
        if snapshot.candidates.is_empty() {
            continue;
        }
        let digest = domain::snapshot_digest(&snapshot);

        if entry.hold_status == Some(OverlapHoldStatus::Dirty) {
            let saved = feed_overlaps::find_decision_for_incoming(&mut cx.tx, entry.transaction.id).await?;
            let saved_pair = saved.as_ref().map(|d| (d.decision, d.snapshot_digest.as_str()));
            if domain::is_kept_for_snapshot(saved_pair, &digest) {
                continue;
            }
        }

        let exclusion_blockers = feed_overlaps::list_exclusion_blockers(&mut cx.tx, entry.transaction.id).await?;
        let token = sign_preview_token(&token_key, &snapshot, &digest, cx.now);

        rows.push(json!({
            "company_id": snapshot.company_id,
            "feed_id": snapshot.feed_id,
            "account_id": snapshot.account_id,
            "incoming": snapshot.incoming,
            "candidates": snapshot.candidates,
            "more_candidates": snapshot.more_candidates,
            "exclusion_blockers": exclusion_blockers,
            "evidence_digest": digest,
            "token": token,
        }));
    }

    Ok(json!({
        "feed": {
            "id": feed.id,
            "name": feed.name,
            "connection_id": feed.connection_id,
            "provider": conn.provider,
            "status": conn.status,
            "last_synced_at": conn.last_synced_at,
            "last_error": conn.last_error,
        },
        "ledger": {
            "id": ledger.id,
            "number": ledger.number,
            "name": ledger.name,
        },
        "date_window": DATE_WINDOW_DAYS,
        "rows": rows,
        "scanned": scanned,
        "next_after": next_after,
    }))
}

// ── feed_overlap.decide ───────────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DecideInput {
    feed_account_id: Uuid,
    transaction_id: Uuid,
    token: String,
    decision: OverlapDecisionKind,
    original_transaction_id: Option<Uuid>,
}

async fn decide(cx: &mut Cx<'_>, input: DecideInput) -> Result<Value, CommandError> {
    let Actor::Person { person_id } = *cx.actor else {
        return Err(CommandError::PersonOnly("feed_overlap.decide"));
    };

    let initial_feed = connections::get_feed_account(&mut cx.tx, input.feed_account_id)
        .await?
        .ok_or(CommandError::NotFound("feed_account"))?;
    let conn = connections::get_connection(&mut cx.tx, initial_feed.connection_id)
        .await?
        .ok_or(CommandError::NotFound("connection"))?;
    if conn.provider == visibooks_domain::connection::Provider::Csv {
        return Err(rule_err(OverlapRuleError::InvalidFeedAccount));
    }

    let token_key = cx.credential_cipher.derive_purpose_key(OVERLAP_TOKEN_PURPOSE);
    let shown = verify_preview_token(
        &token_key,
        &input.token,
        cx.company_id,
        initial_feed.id,
        input.transaction_id,
        cx.now,
    )?;

    // Serialize review decisions per ledger, including decisions on other live
    // feeds mapped to the same GL account, then lock CSV feeds, this feed, and
    // every transaction row shown in preview in deterministic ID order.
    let mut accounts_to_lock = vec![shown.account_id];
    if let Some(current_acct) = initial_feed.account_id
        && current_acct != shown.account_id
    {
        accounts_to_lock.push(current_acct);
    }
    accounts_to_lock.sort();
    accounts_to_lock.dedup();
    for acct_id in &accounts_to_lock {
        feed_overlaps::lock_account(&mut cx.tx, *acct_id).await?;
    }

    if let Some(current_acct) = initial_feed.account_id {
        feed_overlaps::lock_csv_feeds_for_account(&mut cx.tx, current_acct).await?;
    }
    feed_overlaps::lock_feed_account(&mut cx.tx, initial_feed.id).await?;

    // Re-read the feed after locking and verify mapping is still valid and matches preview.
    let feed = connections::get_feed_account(&mut cx.tx, initial_feed.id)
        .await?
        .ok_or(CommandError::NotFound("feed_account"))?;
    let Some(account_id) = feed.account_id else {
        return Err(rule_err(OverlapRuleError::StaleEvidence));
    };
    if account_id != shown.account_id {
        return Err(rule_err(OverlapRuleError::StaleEvidence));
    }
    if accounts::get_by_id(&mut cx.tx, account_id).await?.is_none() {
        return Err(rule_err(OverlapRuleError::InvalidFeedAccount));
    }

    let mut lock_txn_ids = Vec::with_capacity(1 + shown.candidate_ids.len());
    lock_txn_ids.push(input.transaction_id);
    lock_txn_ids.extend_from_slice(&shown.candidate_ids);
    lock_txn_ids.sort();
    lock_txn_ids.dedup();
    feed_overlaps::lock_transactions_ordered(&mut cx.tx, &lock_txn_ids).await?;

    let mut incoming = bank_transactions::get(&mut cx.tx, input.transaction_id)
        .await?
        .filter(|t| t.feed_account_id == feed.id)
        .ok_or(CommandError::NotFound("bank_transaction"))?;

    if !domain::is_incoming_eligible(incoming.status, incoming.journal_entry_id) {
        return Err(rule_err(OverlapRuleError::NotPendingOrPosted));
    }

    let mut current = build_snapshot_in_tx(cx, account_id, &incoming).await?;
    let mut current_digest = domain::snapshot_digest(&current);
    if !bool::from(shown.digest.as_bytes().ct_eq(current_digest.as_bytes())) {
        return Err(rule_err(OverlapRuleError::StaleEvidence));
    }

    let blockers = if input.decision == OverlapDecisionKind::Exclude {
        feed_overlaps::list_exclusion_blockers(&mut cx.tx, incoming.id).await?
    } else {
        Vec::new()
    };

    let chosen_original = domain::validate_decision(input.decision, input.original_transaction_id, &current, &blockers)
        .map_err(rule_err)?;

    match input.decision {
        OverlapDecisionKind::Exclude => {
            incoming = feed_overlaps::mark_transaction_excluded(&mut cx.tx, incoming.id, cx.now)
                .await
                .map_err(|e| CommandError::Internal(e.into()))?
                .ok_or(CommandError::NotFound("bank_transaction"))?;
        }
        OverlapDecisionKind::Keep => {
            if let Some(existing) = feed_overlaps::find_decision_for_incoming(&mut cx.tx, incoming.id).await?
                && domain::is_kept_for_snapshot(Some((existing.decision, &existing.snapshot_digest)), &current_digest)
            {
                return Err(CommandError::conflict_with(
                    "stale_evidence",
                    "This incoming row was already kept for this evidence. Refresh the review.",
                    Map::new(),
                ));
            }
            if incoming.resolution_type.as_deref() == Some(RESOLUTION_FEED_OVERLAP_DUPLICATE) {
                incoming = feed_overlaps::clear_overlap_resolution_type(&mut cx.tx, incoming.id, cx.now)
                    .await
                    .map_err(|e| CommandError::Internal(e.into()))?
                    .ok_or(CommandError::NotFound("bank_transaction"))?;
                current = build_snapshot_in_tx(cx, account_id, &incoming).await?;
                current_digest = domain::snapshot_digest(&current);
            }
        }
    }

    let saved = feed_overlaps::upsert_decision(
        &mut cx.tx,
        cx.company_id,
        &UpsertDecision {
            incoming_transaction_id: incoming.id,
            original_transaction_id: chosen_original,
            actor_id: Some(person_id),
            decision: input.decision,
            snapshot_digest: &current_digest,
        },
        cx.now,
    )
    .await
    .map_err(write_err)?;

    if input.decision == OverlapDecisionKind::Keep {
        feed_overlaps::set_hold_status(
            &mut cx.tx,
            incoming.id,
            OverlapHoldStatus::Kept,
            Some(&current_digest),
            cx.now,
        )
        .await?;
    }

    cx.emit(
        "feed_overlap_reviewed",
        Some(incoming.id),
        json!({
            "incoming_transaction_id": incoming.id,
            "original_transaction_id": chosen_original,
            "decision": input.decision,
            "feed_account_id": feed.id,
            "account_id": account_id,
            "snapshot_digest": saved.snapshot_digest,
        }),
    )
    .await?;

    Ok(json!({
        "decision": saved.decision,
        "transaction_id": incoming.id,
        "record": saved,
        "transaction": {
            "id": incoming.id,
            "status": incoming.status,
            "resolution_type": incoming.resolution_type,
        },
    }))
}
