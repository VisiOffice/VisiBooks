use std::collections::{BTreeMap, HashSet};

use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value, json};
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::bank_transaction::{
    self as domain, BankTransactionCursor, BankTransactionError, DEFAULT_LIST_LIMIT, END_REASON_TRANSACTION_UNLINKED,
    IMPLEMENTED_SUGGESTION_ENGINES, MAX_LIST_LIMIT, PostingLifecycleStatus, SuggestionTransaction, TransactionStatus,
    TransactionSuggestions, UNIMPLEMENTED_SUGGESTION_ENGINES,
};
use visibooks_domain::connection::Provider;
use visibooks_domain::ledger::EntryStatus;
use visibooks_store::bank_transactions::{
    self, ClosePostingLink, ImportedTransaction, ListFilter, TransactionPosting, WriteError,
};
use visibooks_store::events::ActorKind;
use visibooks_store::{connections, journal, periods};

use super::{CommandError, Cx, contact, journal as journal_cmd, parse};
use crate::Actor;

pub async fn run(cx: &mut Cx<'_>, name: &str, input: Value) -> Result<Value, CommandError> {
    match name {
        "bank_transaction.list" => list(cx, parse(input)?).await,
        "bank_transaction.get" => get(cx, parse(input)?).await,
        "bank_transaction.suggestions" => suggestions(cx, parse(input)?).await,
        "bank_transaction.ignore" => ignore(cx, parse(input)?).await,
        "bank_transaction.bulk_ignore" => bulk_ignore(cx, parse(input)?).await,
        "bank_transaction.restore" => restore(cx, parse(input)?).await,
        "bank_transaction.unlink" => unlink(cx, parse(input)?).await,
        "bank_transaction.bulk_unlink" => bulk_unlink(cx, parse(input)?).await,
        "bank_transaction.update" => update(cx, parse(input)?).await,
        "bank_transaction.invert" => invert(cx, parse(input)?).await,
        "bank_transaction.bulk_invert" => bulk_invert(cx, parse(input)?).await,
        "bank_transaction.delete" => delete(cx, parse(input)?).await,
        "bank_transaction.bulk_delete" => bulk_delete(cx, parse(input)?).await,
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

fn domain_err(e: BankTransactionError) -> CommandError {
    match e {
        BankTransactionError::MemoTooLong | BankTransactionError::ReasonTooLong => CommandError::Invalid(e.to_string()),
        BankTransactionError::InvalidCursor => CommandError::Invalid(e.to_string()),
        other => CommandError::refused(other.code(), other.to_string()),
    }
}

fn write_err(e: WriteError) -> CommandError {
    match e {
        WriteError::DuplicateExternalId => CommandError::refused(
            "duplicate_external_id",
            "a transaction with this external_id already exists on this feed account",
        ),
        WriteError::DuplicateActivePosting => CommandError::refused(
            "duplicate_active_posting",
            "transaction already has an active posting link",
        ),
        WriteError::CoreFieldsImmutable => CommandError::refused(
            "core_fields_immutable",
            "imported transaction core fields cannot be changed after import",
        ),
        WriteError::InvalidStatusTransition => CommandError::refused(
            "invalid_status_transition",
            "invalid imported transaction status transition",
        ),
        WriteError::CannotDeleteStatus => CommandError::refused(
            "cannot_delete_transaction",
            "only pending or ignored transactions can be deleted",
        ),
        WriteError::HasPostingHistory => CommandError::refused(
            "transaction_has_posting_history",
            "cannot delete a transaction that has durable posting history",
        ),
        WriteError::ForeignKeyViolation(c) => {
            CommandError::refused("reference_not_found", format!("invalid reference ({c})"))
        }
        WriteError::Db(err) => CommandError::Internal(err),
    }
}

fn deserialize_patch<'de, T, D>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    T: Deserialize<'de>,
    D: Deserializer<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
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
struct BankTransactionView {
    id: Uuid,
    connection_id: Uuid,
    feed_account_id: Uuid,
    feed_account_name: String,
    feed_account_gl_account_id: Option<Uuid>,
    provider: Provider,
    external_id: String,
    posted_on: NaiveDate,
    description: Option<String>,
    memo: Option<String>,
    amount_cents: Cents,
    currency: String,
    status: TransactionStatus,
    resolution_type: Option<String>,
    journal_entry_id: Option<Uuid>,
    batch_ref: Option<String>,
    contact_id: Option<Uuid>,
    contact_name: Option<String>,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}

impl From<ImportedTransaction> for BankTransactionView {
    fn from(t: ImportedTransaction) -> Self {
        Self {
            id: t.id,
            connection_id: t.connection_id,
            feed_account_id: t.feed_account_id,
            feed_account_name: t.feed_account_name,
            feed_account_gl_account_id: t.feed_account_gl_account_id,
            provider: t.provider,
            external_id: t.external_id,
            posted_on: t.posted_on,
            description: t.description,
            memo: t.memo,
            amount_cents: t.amount_cents,
            currency: t.currency,
            status: t.status,
            resolution_type: t.resolution_type,
            journal_entry_id: t.journal_entry_id,
            batch_ref: t.batch_ref,
            contact_id: t.contact_id,
            contact_name: t.contact_name,
            created_at: t.created_at,
            updated_at: t.updated_at,
        }
    }
}

#[derive(Serialize)]
struct BankTransactionDetailView {
    #[serde(flatten)]
    summary: BankTransactionView,
    raw_payload: Value,
}

impl From<ImportedTransaction> for BankTransactionDetailView {
    fn from(t: ImportedTransaction) -> Self {
        let raw_payload = t.raw_payload.clone();
        Self {
            summary: BankTransactionView::from(t),
            raw_payload,
        }
    }
}

#[derive(Serialize)]
struct BulkFailure {
    id: Uuid,
    code: &'static str,
    error: String,
}

// ── bank_transaction.list ─────────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListInput {
    status: Option<TransactionStatus>,
    ids: Option<Vec<Uuid>>,
    feed_account_id: Option<Uuid>,
    account_id: Option<Uuid>,
    from: Option<NaiveDate>,
    to: Option<NaiveDate>,
    amount_cents: Option<i64>,
    query: Option<String>,
    batch_ref: Option<String>,
    cursor: Option<String>,
    limit: Option<usize>,
}

async fn list(cx: &mut Cx<'_>, input: ListInput) -> Result<Value, CommandError> {
    if let Some(ref ids) = input.ids {
        domain::validate_id_count(ids.len()).map_err(domain_err)?;
    }
    domain::validate_date_range(input.from, input.to).map_err(domain_err)?;

    let limit = input.limit.unwrap_or(DEFAULT_LIST_LIMIT);
    if limit == 0 || limit > MAX_LIST_LIMIT {
        return Err(CommandError::Invalid(format!(
            "limit must be between 1 and {MAX_LIST_LIMIT}"
        )));
    }

    let cursor = match input.cursor.as_deref() {
        Some(raw) => Some(BankTransactionCursor::decode(raw).map_err(domain_err)?),
        None => None,
    };

    let deduped_ids = input.ids.map(dedupe_ids);
    let batch_ref = input.batch_ref.as_deref().map(str::trim).filter(|s| !s.is_empty());

    let (rows, next_cursor) = bank_transactions::list(
        &mut cx.tx,
        &ListFilter {
            status: input.status,
            ids: deduped_ids.as_deref(),
            feed_account_id: input.feed_account_id,
            account_id: input.account_id,
            from: input.from,
            to: input.to,
            amount: input.amount_cents.map(Cents),
            query: input.query.as_deref(),
            batch_ref,
            cursor,
            limit,
        },
    )
    .await?;

    let count = rows.len();
    let transactions: Vec<BankTransactionView> = rows.into_iter().map(BankTransactionView::from).collect();

    Ok(json!({
        "transactions": transactions,
        "count": count,
        "next_cursor": next_cursor.map(BankTransactionCursor::encode),
    }))
}

// ── bank_transaction.get ──────────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct IdInput {
    id: Uuid,
}

async fn get(cx: &mut Cx<'_>, input: IdInput) -> Result<Value, CommandError> {
    let txn = bank_transactions::get(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("bank_transaction"))?;
    let postings = bank_transactions::list_postings_for_transaction(&mut cx.tx, txn.id).await?;

    Ok(json!({
        "transaction": BankTransactionDetailView::from(txn),
        "postings": postings,
    }))
}

// ── bank_transaction.suggestions ──────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SuggestionsInput {
    ids: Vec<Uuid>,
}

async fn suggestions(cx: &mut Cx<'_>, input: SuggestionsInput) -> Result<Value, CommandError> {
    domain::validate_id_count(input.ids.len()).map_err(domain_err)?;

    let ids = dedupe_ids(input.ids);
    let rows = bank_transactions::get_many_by_ids(&mut cx.tx, &ids).await?;
    let suggestion_txns: Vec<SuggestionTransaction> =
        rows.iter().map(ImportedTransaction::to_suggestion_input).collect();
    let target_id_set: HashSet<Uuid> = suggestion_txns.iter().map(|t| t.id).collect();

    // Engine 1: possible_duplicate_import (CSV feeds only, compared against all
    // matching rows on the same CSV feed so pagination cannot hide originals).
    let csv_targets: Vec<SuggestionTransaction> = suggestion_txns
        .iter()
        .filter(|t| t.provider == Provider::Csv)
        .cloned()
        .collect();
    let csv_candidates = bank_transactions::list_csv_duplicate_candidates(&mut cx.tx, &csv_targets).await?;
    let mut duplicate_map = domain::detect_possible_duplicate_imports(&csv_candidates, &target_id_set);

    // Engine 2: check_match (pending negative outflows against unlinked posted
    // "Check #..." journal entries crediting the same bank GL account).
    let bank_gl_ids: Vec<Uuid> = suggestion_txns
        .iter()
        .filter(|t| t.status == TransactionStatus::Pending && t.amount.0 < 0)
        .filter_map(|t| t.bank_gl_account_id)
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let check_candidates = bank_transactions::list_unlinked_check_candidates(&mut cx.tx, &bank_gl_ids).await?;
    let mut check_map = domain::compute_check_matches(&suggestion_txns, &check_candidates);

    let mut per_txn: BTreeMap<Uuid, TransactionSuggestions> = BTreeMap::new();
    for txn in &suggestion_txns {
        per_txn.insert(
            txn.id,
            TransactionSuggestions {
                possible_duplicate_import: duplicate_map.remove(&txn.id),
                check_match: check_map.remove(&txn.id),
            },
        );
    }

    Ok(json!({
        "suggestions": per_txn,
        "implemented_engines": IMPLEMENTED_SUGGESTION_ENGINES,
        "unimplemented_engines": UNIMPLEMENTED_SUGGESTION_ENGINES,
    }))
}

// ── bank_transaction.ignore & bulk_ignore ─────────────────────────────────────

async fn ignore_one(cx: &mut Cx<'_>, id: Uuid) -> Result<ImportedTransaction, CommandError> {
    let before = bank_transactions::get_for_update(&mut cx.tx, id)
        .await?
        .ok_or(CommandError::NotFound("bank_transaction"))?;
    domain::validate_ignore(before.status).map_err(domain_err)?;

    let updated = bank_transactions::set_ignored(&mut cx.tx, before.id, cx.now)
        .await
        .map_err(write_err)?
        .ok_or(CommandError::NotFound("bank_transaction"))?;

    cx.emit(
        "bank_transaction.ignored",
        Some(updated.id),
        json!({
            "bank_transaction_id": updated.id,
            "feed_account_id": updated.feed_account_id,
            "from_status": before.status,
            "to_status": updated.status,
        }),
    )
    .await?;

    Ok(updated)
}

async fn ignore(cx: &mut Cx<'_>, input: IdInput) -> Result<Value, CommandError> {
    let updated = ignore_one(cx, input.id).await?;
    Ok(json!({ "transaction": BankTransactionView::from(updated) }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BulkIdsInput {
    ids: Vec<Uuid>,
}

async fn bulk_ignore(cx: &mut Cx<'_>, input: BulkIdsInput) -> Result<Value, CommandError> {
    if input.ids.is_empty() {
        return Err(CommandError::Invalid("ids must not be empty".into()));
    }
    domain::validate_id_count(input.ids.len()).map_err(domain_err)?;
    let ids = dedupe_ids(input.ids);

    let mut successes = Vec::new();
    let mut failures = Vec::new();

    for id in ids {
        match cx
            .in_savepoint("bank_txn_ignore", move |cx| Box::pin(ignore_one(cx, id)))
            .await
        {
            Ok(updated) => successes.push(updated.id),
            Err(CommandError::Internal(err)) => return Err(CommandError::Internal(err)),
            Err(err) => failures.push(BulkFailure {
                id,
                code: err.code(),
                error: err.to_string(),
            }),
        }
    }

    if successes.is_empty() {
        return Err(CommandError::NoChange("bank_transaction.bulk_ignore"));
    }

    Ok(json!({
        "successes": successes,
        "failures": failures,
    }))
}

// ── bank_transaction.restore ──────────────────────────────────────────────────

async fn restore(cx: &mut Cx<'_>, input: IdInput) -> Result<Value, CommandError> {
    let before = bank_transactions::get_for_update(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("bank_transaction"))?;
    domain::validate_restore(before.status).map_err(domain_err)?;

    let updated = bank_transactions::restore_to_pending(&mut cx.tx, before.id, cx.now)
        .await
        .map_err(write_err)?
        .ok_or(CommandError::NotFound("bank_transaction"))?;

    cx.emit(
        "bank_transaction.restored",
        Some(updated.id),
        json!({
            "bank_transaction_id": updated.id,
            "feed_account_id": updated.feed_account_id,
            "from_status": before.status,
            "to_status": updated.status,
        }),
    )
    .await?;

    Ok(json!({ "transaction": BankTransactionView::from(updated) }))
}

// ── bank_transaction.unlink & bulk_unlink ─────────────────────────────────────

struct UnlinkOutcome {
    transaction: ImportedTransaction,
    journal_entry_id: Uuid,
    journal_entry_action: &'static str,
    reversal_entry_id: Option<Uuid>,
    closed_posting: Option<TransactionPosting>,
}

async fn unlink_one(cx: &mut Cx<'_>, id: Uuid) -> Result<UnlinkOutcome, CommandError> {
    let before = bank_transactions::get_for_update(&mut cx.tx, id)
        .await?
        .ok_or(CommandError::NotFound("bank_transaction"))?;
    domain::validate_unlink(before.status).map_err(domain_err)?;

    let je_id = before.journal_entry_id.ok_or_else(|| {
        CommandError::refused("transaction_not_linked", "transaction is not linked to a journal entry")
    })?;

    let je = journal::get_for_update(&mut cx.tx, je_id)
        .await?
        .ok_or(CommandError::NotFound("journal_entry"))?;

    let (ended_by_kind, ended_by_id) = actor_identity(cx.actor);

    let (updated, closed_posting, journal_entry_action, reversal_entry_id) = if before.status.owns_journal_entry() {
        match je.status {
            EntryStatus::Draft => {
                // Detach and close the active posting link before deleting the draft
                // so imported_transactions.journal_entry_id FK does not block deletion
                // while preserving the historical voided posting record.
                let (updated, closed_posting) = bank_transactions::unlink_from_journal_entry(
                    &mut cx.tx,
                    before.id,
                    &ClosePostingLink {
                        terminal_status: PostingLifecycleStatus::Voided,
                        ended_by_kind,
                        ended_by_id,
                        end_reason: END_REASON_TRANSACTION_UNLINKED,
                    },
                    cx.now,
                )
                .await
                .map_err(write_err)?;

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
                        "reason": END_REASON_TRANSACTION_UNLINKED,
                        "bank_transaction_id": before.id,
                    }),
                )
                .await?;

                (updated, closed_posting, "deleted", None)
            }
            EntryStatus::Posted => {
                let period = periods::get_for_update(&mut cx.tx, je.period_id)
                    .await?
                    .ok_or_else(|| CommandError::refused("period_not_found", "period not found"))?;

                // Detach this transaction first with reason `transaction_unlinked` so
                // `reverse_entry_in_tx`'s reversal side-effect does not overwrite the
                // end reason. If reversal fails (e.g. closed period), the transaction
                // or savepoint rolls everything back atomically.
                let (updated, closed_posting) = bank_transactions::unlink_from_journal_entry(
                    &mut cx.tx,
                    before.id,
                    &ClosePostingLink {
                        terminal_status: PostingLifecycleStatus::Reversed,
                        ended_by_kind,
                        ended_by_id,
                        end_reason: END_REASON_TRANSACTION_UNLINKED,
                    },
                    cx.now,
                )
                .await
                .map_err(write_err)?;

                let (_updated_orig, reversal) = journal_cmd::reverse_entry_in_tx(cx, je, &period, None).await?;
                (updated, closed_posting, "reversed", Some(reversal.id))
            }
            EntryStatus::Reversed => {
                let (updated, closed_posting) = bank_transactions::unlink_from_journal_entry(
                    &mut cx.tx,
                    before.id,
                    &ClosePostingLink {
                        terminal_status: PostingLifecycleStatus::Reversed,
                        ended_by_kind,
                        ended_by_id,
                        end_reason: END_REASON_TRANSACTION_UNLINKED,
                    },
                    cx.now,
                )
                .await
                .map_err(write_err)?;

                (updated, closed_posting, "already_reversed", je.reversed_by_id)
            }
        }
    } else {
        // Matched transactions do not own their journal entry: only drop the link.
        let terminal_status = PostingLifecycleStatus::terminal_for(je.status == EntryStatus::Reversed);
        let (updated, closed_posting) = bank_transactions::unlink_from_journal_entry(
            &mut cx.tx,
            before.id,
            &ClosePostingLink {
                terminal_status,
                ended_by_kind,
                ended_by_id,
                end_reason: END_REASON_TRANSACTION_UNLINKED,
            },
            cx.now,
        )
        .await
        .map_err(write_err)?;

        (updated, closed_posting, "detached", None)
    };

    let mut event_payload = json!({
        "bank_transaction_id": updated.id,
        "feed_account_id": updated.feed_account_id,
        "from_status": before.status,
        "to_status": updated.status,
        "journal_entry_id": je_id,
        "journal_entry_action": journal_entry_action,
        "end_reason": END_REASON_TRANSACTION_UNLINKED,
    });
    if let Some(rev_id) = reversal_entry_id {
        event_payload["reversal_entry_id"] = json!(rev_id);
    }
    if let Some(ref posting) = closed_posting {
        event_payload["posting_id"] = json!(posting.id);
        event_payload["posting_lifecycle_status"] = json!(posting.lifecycle_status);
    }

    cx.emit("bank_transaction.unlinked", Some(updated.id), event_payload)
        .await?;

    Ok(UnlinkOutcome {
        transaction: updated,
        journal_entry_id: je_id,
        journal_entry_action,
        reversal_entry_id,
        closed_posting,
    })
}

async fn unlink(cx: &mut Cx<'_>, input: IdInput) -> Result<Value, CommandError> {
    let outcome = unlink_one(cx, input.id).await?;
    Ok(json!({
        "transaction": BankTransactionView::from(outcome.transaction),
        "journal_entry_id": outcome.journal_entry_id,
        "journal_entry_action": outcome.journal_entry_action,
        "reversal_entry_id": outcome.reversal_entry_id,
        "closed_posting": outcome.closed_posting,
    }))
}

async fn bulk_unlink(cx: &mut Cx<'_>, input: BulkIdsInput) -> Result<Value, CommandError> {
    if input.ids.is_empty() {
        return Err(CommandError::Invalid("ids must not be empty".into()));
    }
    domain::validate_id_count(input.ids.len()).map_err(domain_err)?;
    let ids = dedupe_ids(input.ids);

    let mut successes = Vec::new();
    let mut failures = Vec::new();

    for id in ids {
        match cx
            .in_savepoint("bank_txn_unlink", move |cx| Box::pin(unlink_one(cx, id)))
            .await
        {
            Ok(outcome) => successes.push(outcome.transaction.id),
            Err(CommandError::Internal(err)) => return Err(CommandError::Internal(err)),
            Err(err) => failures.push(BulkFailure {
                id,
                code: err.code(),
                error: err.to_string(),
            }),
        }
    }

    if successes.is_empty() {
        return Err(CommandError::NoChange("bank_transaction.bulk_unlink"));
    }

    Ok(json!({
        "successes": successes,
        "failures": failures,
    }))
}

// ── bank_transaction.update ───────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateInput {
    id: Uuid,
    #[serde(default, deserialize_with = "deserialize_patch")]
    memo: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    contact_id: Option<Option<Uuid>>,
}

async fn update(cx: &mut Cx<'_>, input: UpdateInput) -> Result<Value, CommandError> {
    if input.memo.is_none() && input.contact_id.is_none() {
        return Err(CommandError::Invalid(
            "provide at least one of memo or contact_id".into(),
        ));
    }

    let before = bank_transactions::get_for_update(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("bank_transaction"))?;

    let next_memo = match input.memo {
        Some(raw) => domain::normalize_memo(raw.as_deref()).map_err(domain_err)?,
        None => before.memo.clone(),
    };
    let next_contact_id = match input.contact_id {
        Some(cid) => cid,
        None => before.contact_id,
    };

    if let Some(cid) = next_contact_id
        && before.contact_id != Some(cid)
    {
        contact::ensure_active_contacts(cx, [cid]).await?;
    }

    let mut changes = Map::new();
    if before.memo != next_memo {
        changes.insert("memo".into(), json!({ "from": before.memo, "to": next_memo }));
    }
    if before.contact_id != next_contact_id {
        changes.insert(
            "contact_id".into(),
            json!({ "from": before.contact_id, "to": next_contact_id }),
        );
    }

    if changes.is_empty() {
        return Err(CommandError::NoChange("bank_transaction.update"));
    }

    let updated =
        bank_transactions::update_metadata(&mut cx.tx, before.id, next_memo.as_deref(), next_contact_id, cx.now)
            .await
            .map_err(write_err)?
            .ok_or(CommandError::NotFound("bank_transaction"))?;

    cx.emit(
        "bank_transaction.updated",
        Some(updated.id),
        json!({
            "bank_transaction_id": updated.id,
            "changes": changes,
        }),
    )
    .await?;

    Ok(json!({ "transaction": BankTransactionView::from(updated) }))
}

// ── bank_transaction.invert & bulk_invert ─────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InvertInput {
    id: Uuid,
    reason: Option<String>,
}

async fn invert(cx: &mut Cx<'_>, input: InvertInput) -> Result<Value, CommandError> {
    let reason = domain::normalize_invert_reason(input.reason.as_deref()).map_err(domain_err)?;

    let before = bank_transactions::get_for_update(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("bank_transaction"))?;
    let expected_new = domain::validate_invert(before.status, before.amount_cents).map_err(domain_err)?;

    let updated = bank_transactions::invert_amount(&mut cx.tx, before.id, cx.now)
        .await
        .map_err(write_err)?
        .ok_or(CommandError::NotFound("bank_transaction"))?;
    debug_assert_eq!(updated.amount_cents, expected_new);

    cx.emit(
        "bank_transaction.inverted",
        Some(updated.id),
        json!({
            "bank_transaction_id": updated.id,
            "feed_account_id": updated.feed_account_id,
            "from_amount_cents": before.amount_cents,
            "to_amount_cents": updated.amount_cents,
            "reason": reason,
        }),
    )
    .await?;

    Ok(json!({ "transaction": BankTransactionView::from(updated) }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BulkInvertInput {
    feed_account_id: Uuid,
    reason: Option<String>,
}

async fn bulk_invert(cx: &mut Cx<'_>, input: BulkInvertInput) -> Result<Value, CommandError> {
    let reason = domain::normalize_invert_reason(input.reason.as_deref()).map_err(domain_err)?;

    let feed = connections::get_feed_account(&mut cx.tx, input.feed_account_id)
        .await?
        .ok_or(CommandError::NotFound("feed_account"))?;

    let flipped = bank_transactions::bulk_invert_feed(&mut cx.tx, feed.id, cx.now)
        .await
        .map_err(write_err)?;

    if flipped.is_empty() {
        return Err(CommandError::NoChange("bank_transaction.bulk_invert"));
    }

    let mut transaction_ids = Vec::with_capacity(flipped.len());
    for (txn_id, old_amount, new_amount) in &flipped {
        transaction_ids.push(*txn_id);
        cx.emit(
            "bank_transaction.inverted",
            Some(*txn_id),
            json!({
                "bank_transaction_id": txn_id,
                "feed_account_id": feed.id,
                "from_amount_cents": old_amount,
                "to_amount_cents": new_amount,
                "bulk": true,
                "reason": reason,
            }),
        )
        .await?;
    }

    cx.emit(
        "bank_transaction.bulk_inverted",
        Some(feed.id),
        json!({
            "feed_account_id": feed.id,
            "inverted_count": flipped.len(),
            "reason": reason,
        }),
    )
    .await?;

    Ok(json!({
        "feed_account_id": feed.id,
        "inverted_count": flipped.len(),
        "transaction_ids": transaction_ids,
    }))
}

// ── bank_transaction.delete & bulk_delete ─────────────────────────────────────

async fn delete_one(cx: &mut Cx<'_>, id: Uuid) -> Result<Uuid, CommandError> {
    let before = bank_transactions::get_for_update(&mut cx.tx, id)
        .await?
        .ok_or(CommandError::NotFound("bank_transaction"))?;

    let has_history = bank_transactions::has_posting_history(&mut cx.tx, before.id).await?;
    domain::validate_delete(before.status, has_history).map_err(domain_err)?;

    if !bank_transactions::delete(&mut cx.tx, before.id)
        .await
        .map_err(write_err)?
    {
        return Err(CommandError::NotFound("bank_transaction"));
    }

    cx.emit(
        "bank_transaction.deleted",
        Some(before.id),
        json!({
            "bank_transaction_id": before.id,
            "feed_account_id": before.feed_account_id,
            "external_id": before.external_id,
            "posted_on": before.posted_on,
            "amount_cents": before.amount_cents,
            "status": before.status,
        }),
    )
    .await?;

    Ok(before.id)
}

async fn delete(cx: &mut Cx<'_>, input: IdInput) -> Result<Value, CommandError> {
    let deleted_id = delete_one(cx, input.id).await?;
    Ok(json!({ "deleted": true, "id": deleted_id }))
}

async fn bulk_delete(cx: &mut Cx<'_>, input: BulkIdsInput) -> Result<Value, CommandError> {
    if input.ids.is_empty() {
        return Err(CommandError::Invalid("ids must not be empty".into()));
    }
    domain::validate_id_count(input.ids.len()).map_err(domain_err)?;
    let ids = dedupe_ids(input.ids);

    let mut successes = Vec::new();
    let mut failures = Vec::new();

    for id in ids {
        match cx
            .in_savepoint("bank_txn_delete", move |cx| Box::pin(delete_one(cx, id)))
            .await
        {
            Ok(deleted_id) => successes.push(deleted_id),
            Err(CommandError::Internal(err)) => return Err(CommandError::Internal(err)),
            Err(err) => failures.push(BulkFailure {
                id,
                code: err.code(),
                error: err.to_string(),
            }),
        }
    }

    if successes.is_empty() {
        return Err(CommandError::NoChange("bank_transaction.bulk_delete"));
    }

    Ok(json!({
        "successes": successes,
        "failures": failures,
    }))
}

// ── Reversal side-effect hook called by `journal::reverse_entry_in_tx` ────────

/// Detaches any `categorized` or `matched` imported transactions still pointing
/// at `original_entry_id` back to `pending` and closes their active posting
/// links as `reversed` with `lineage_end_reason`.
pub(crate) async fn detach_on_journal_reversal(
    cx: &mut Cx<'_>,
    original_entry_id: Uuid,
    reversal_entry_id: Uuid,
    lineage_end_reason: &'static str,
) -> Result<(), CommandError> {
    let linked = bank_transactions::list_for_journal_entry_for_update(&mut cx.tx, original_entry_id).await?;
    if linked.is_empty() {
        return Ok(());
    }

    let (ended_by_kind, ended_by_id) = actor_identity(cx.actor);
    for txn in linked {
        if !txn.status.can_unlink() {
            continue;
        }
        let (updated, closed_posting) = bank_transactions::unlink_from_journal_entry(
            &mut cx.tx,
            txn.id,
            &ClosePostingLink {
                terminal_status: PostingLifecycleStatus::Reversed,
                ended_by_kind,
                ended_by_id,
                end_reason: lineage_end_reason,
            },
            cx.now,
        )
        .await
        .map_err(write_err)?;

        let mut payload = json!({
            "bank_transaction_id": updated.id,
            "feed_account_id": updated.feed_account_id,
            "from_status": txn.status,
            "to_status": updated.status,
            "journal_entry_id": original_entry_id,
            "reversal_entry_id": reversal_entry_id,
            "journal_entry_action": "reversed",
            "end_reason": lineage_end_reason,
        });
        if let Some(posting) = closed_posting {
            payload["posting_id"] = json!(posting.id);
            payload["posting_lifecycle_status"] = json!(posting.lifecycle_status);
        }
        cx.emit("bank_transaction.unlinked", Some(updated.id), payload).await?;
    }
    Ok(())
}
