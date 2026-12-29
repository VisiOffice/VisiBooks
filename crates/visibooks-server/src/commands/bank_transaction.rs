use std::collections::{BTreeMap, HashMap, HashSet};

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
use visibooks_domain::categorization::{
    self, BankRowInput, CategorizationAccount, CategorizationError, CategorizationSpec, ControlAccountPolicy,
    SplitLineSpec,
};
use visibooks_domain::connection::Provider;
use visibooks_domain::feed_health as domain_feed_health;
use visibooks_domain::ledger::{EntrySource, EntryStatus, EntryType};
use visibooks_domain::segment::LineSegmentAssignment;
use visibooks_store::accounts::{self, Account};
use visibooks_store::bank_transactions::{
    self, ClosePostingLink, ImportedTransaction, ListFilter, OpenPostingLink, TransactionPosting, WriteError,
};
use visibooks_store::events::ActorKind;
use visibooks_store::feed_health::{self as store_feed_health, NewProviderAcknowledgement, ProviderAcknowledgement};
use visibooks_store::journal::JournalEntryRow;
use visibooks_store::{connections, feed_overlaps, journal, merchant_mappings, periods, segments};

use super::{
    CommandError, Cx, clearing, contact, journal as journal_cmd, merchant_mapping, parse, period as period_cmd,
};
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
        "bank_transaction.categorize" => categorize(cx, parse(input)?).await,
        "bank_transaction.bulk_categorize" => bulk_categorize(cx, parse(input)?).await,
        "bank_transaction.acknowledge_provider" => acknowledge_provider(cx, parse(input)?).await,
        "bank_transaction.match_candidates" | "bank_transaction.match" => {
            super::existing_entry_match::run(cx, name, input).await
        }
        "bank_transaction.invoice_candidates"
        | "bank_transaction.apply_invoice_payment"
        | "bank_transaction.apply_payment_return" => super::invoice_payment_match::run(cx, name, input).await,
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
    applied_rule_id: Option<Uuid>,
    applied_rule_name: Option<String>,
    applied_rule_version: Option<i32>,
    applied_rule_version_id: Option<Uuid>,
    categorization_attribution: Option<String>,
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
            applied_rule_id: t.applied_rule_id,
            applied_rule_name: t.applied_rule_name,
            applied_rule_version: t.applied_rule_version,
            applied_rule_version_id: t.applied_rule_version_id,
            categorization_attribution: t.categorization_attribution,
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
    let provider_acknowledgements =
        store_feed_health::list_acknowledgements_for_transaction(&mut cx.tx, txn.id).await?;

    Ok(json!({
        "transaction": BankTransactionDetailView::from(txn),
        "postings": postings,
        "provider_acknowledgements": provider_acknowledgements,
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

    // Engine 3: clearing_match (pending rows against awaiting clearing payments
    // at exact |amount|, preferring same contact then closest date; outranks
    // future invoice suggestions).
    let mut clearing_map = if let Some(clearing_acct) = clearing::resolve_active_clearing_account_optional(cx).await? {
        let awaiting = clearing::load_awaiting_payments(cx, clearing_acct.id, None, None).await?;
        let clearing_txns: Vec<visibooks_domain::clearing::ClearingMatchTransaction> = rows
            .iter()
            .map(|r| visibooks_domain::clearing::ClearingMatchTransaction {
                id: r.id,
                posted_on: r.posted_on,
                created_at: r.created_at,
                amount_cents: r.amount_cents,
                contact_id: r.contact_id,
                status: r.status,
            })
            .collect();
        visibooks_domain::clearing::compute_clearing_matches(&clearing_txns, &awaiting)
    } else {
        HashMap::new()
    };

    let mut per_txn: BTreeMap<Uuid, TransactionSuggestions> = BTreeMap::new();
    for txn in &suggestion_txns {
        per_txn.insert(
            txn.id,
            TransactionSuggestions {
                possible_duplicate_import: duplicate_map.remove(&txn.id),
                check_match: check_map.remove(&txn.id),
                clearing_match: clearing_map.remove(&txn.id),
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

pub(crate) async fn ignore_one(cx: &mut Cx<'_>, id: Uuid) -> Result<ImportedTransaction, CommandError> {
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
    // Lock the feed's mapped GL account before locking the transaction row so
    // lock order matches `feed_overlap.decide` (`accounts` -> `imported_transactions`).
    if let Some(existing) = bank_transactions::get(&mut cx.tx, input.id).await?
        && let Some(gl_account_id) = existing.feed_account_gl_account_id
    {
        feed_overlaps::lock_account(&mut cx.tx, gl_account_id).await?;
    }

    let before = bank_transactions::get_for_update(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("bank_transaction"))?;
    domain::validate_restore(before.status).map_err(domain_err)?;

    let saved_decision = feed_overlaps::find_decision_for_incoming(&mut cx.tx, before.id).await?;
    let is_overlap_excluded = saved_decision.is_some()
        || before.resolution_type.as_deref() == Some(visibooks_domain::feed_overlap::RESOLUTION_FEED_OVERLAP_DUPLICATE);

    if is_overlap_excluded && !matches!(cx.actor, Actor::Person { .. }) {
        return Err(CommandError::PersonOnly("bank_transaction.restore"));
    }

    if saved_decision.is_some() {
        feed_overlaps::delete_decision_for_incoming(&mut cx.tx, before.id).await?;
    }

    let updated = feed_overlaps::restore_transaction_clearing_overlap(&mut cx.tx, before.id, cx.now)
        .await
        .map_err(write_err)?
        .ok_or(CommandError::NotFound("bank_transaction"))?;

    if is_overlap_excluded {
        cx.emit(
            "feed_overlap_reviewed",
            Some(updated.id),
            json!({
                "decision": "restore",
                "incoming_transaction_id": updated.id,
                "original_transaction_id": saved_decision.as_ref().and_then(|d| d.original_transaction_id),
                "previous_decision": saved_decision.as_ref().map(|d| d.decision),
            }),
        )
        .await?;
    }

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

pub(crate) struct UnlinkOutcome {
    pub(crate) transaction: ImportedTransaction,
    pub(crate) journal_entry_id: Uuid,
    pub(crate) journal_entry_action: &'static str,
    pub(crate) reversal_entry_id: Option<Uuid>,
    pub(crate) closed_posting: Option<TransactionPosting>,
}

pub(crate) async fn unlink_one(cx: &mut Cx<'_>, id: Uuid) -> Result<UnlinkOutcome, CommandError> {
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
    release_clearing_settlements(cx, updated.id, &mut event_payload).await?;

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
        release_clearing_settlements(cx, updated.id, &mut payload).await?;
        cx.emit("bank_transaction.unlinked", Some(updated.id), payload).await?;
    }
    Ok(())
}

/// A bank row that no longer carries its clearing entry releases the payments
/// it settled (issue #58), so they wait in clearing again and show up in
/// `clearing_comes_back_to_zero` instead of staying settled against nothing.
async fn release_clearing_settlements(
    cx: &mut Cx<'_>,
    imported_transaction_id: Uuid,
    payload: &mut Value,
) -> Result<(), CommandError> {
    let released = visibooks_store::clearing::release_for_transaction(&mut cx.tx, imported_transaction_id).await?;
    if !released.is_empty() {
        payload["released_clearing_settlement_ids"] = json!(released.iter().map(|s| s.id).collect::<Vec<_>>());
    }
    Ok(())
}

// ── Shared categorization engine (`categorize_row`) ───────────────────────────

fn cat_err(e: CategorizationError) -> CommandError {
    match e {
        CategorizationError::MemoTooLong => CommandError::Invalid(e.to_string()),
        other => CommandError::refused(other.code(), other.to_string()),
    }
}

fn to_cat_account(a: &Account) -> CategorizationAccount {
    CategorizationAccount {
        id: a.id,
        active: a.active,
        sub_type: a.sub_type,
    }
}

/// Target of a bank transaction categorization: one category account or >= 2
/// split counter lines.
#[derive(Debug, Clone)]
pub(crate) enum CategorizationTarget {
    Single { account_id: Uuid },
    Splits(Vec<CategorizationSplit>),
}

/// One split counter line passed to [`categorize_row`].
#[derive(Debug, Clone)]
pub(crate) struct CategorizationSplit {
    pub(crate) account_id: Uuid,
    pub(crate) amount: Cents,
    pub(crate) memo: Option<String>,
    pub(crate) segments: Vec<LineSegmentAssignment>,
}

/// Full categorization parameters passed as data to [`categorize_row`].
#[derive(Debug, Clone)]
pub(crate) struct Categorization {
    pub(crate) target: CategorizationTarget,
    pub(crate) period_id: Option<Uuid>,
    pub(crate) memo: Option<String>,
    pub(crate) contact_id: Option<Uuid>,
    pub(crate) segments: Vec<LineSegmentAssignment>,
    pub(crate) source: EntrySource,
    /// Seam flag for issue #53 (merchant memory learning).
    pub(crate) learn_merchant_memory: bool,
}

/// Durable posting-link lineage metadata passed as data to [`categorize_row`]
/// so manual, bulk, agent proposal, rule (#52), merchant-memory (#53), AI
/// (#54), and matcher paths all share one posting function.
#[derive(Debug, Clone, Default)]
pub(crate) struct CategorizationLineage {
    pub(crate) actor_kind: Option<ActorKind>,
    pub(crate) actor_id: Option<Uuid>,
    pub(crate) mutation_decision_id: Option<Uuid>,
    pub(crate) rule_type: Option<String>,
    pub(crate) rule_id: Option<Uuid>,
    pub(crate) rule_version: Option<i32>,
    pub(crate) rule_version_id: Option<Uuid>,
    pub(crate) evidence: Value,
}

/// Result returned by [`categorize_row`].
pub(crate) struct CategorizeOutcome {
    pub(crate) transaction: ImportedTransaction,
    pub(crate) journal_entry: JournalEntryRow,
    pub(crate) posting: TransactionPosting,
}

/// Single posting path from a pending imported bank/card transaction to a
/// posted journal entry with durable `transaction_postings` lineage.
///
/// Callers must hold a `FOR UPDATE` lock on `row` (via
/// `bank_transactions::get_for_update`). Validates status, feed GL mapping,
/// active non-AR/AP target accounts, non-self-posting, active contact, and
/// open/auto-created period; creates and posts the entry through the existing
/// journal pipeline; marks the row `categorized`; opens the active posting
/// link; and emits `bank_transaction.categorized`.
pub(crate) async fn categorize_row(
    cx: &mut Cx<'_>,
    row: &ImportedTransaction,
    categorization: Categorization,
    lineage: CategorizationLineage,
) -> Result<CategorizeOutcome, CommandError> {
    categorize_row_with_policy(cx, row, categorization, lineage, ControlAccountPolicy::Refused).await
}

/// Same single posting path as [`categorize_row`], parameterized by
/// [`ControlAccountPolicy`] so invoice-payment and payment-return matchers
/// post through the exact same categorizer and lineage recorder while direct
/// categorization keeps refusing AR/AP control accounts.
pub(crate) async fn categorize_row_with_policy(
    cx: &mut Cx<'_>,
    row: &ImportedTransaction,
    categorization: Categorization,
    lineage: CategorizationLineage,
    control_policy: ControlAccountPolicy,
) -> Result<CategorizeOutcome, CommandError> {
    if row.status != TransactionStatus::Pending {
        return Err(cat_err(CategorizationError::NotPending(row.status)));
    }
    let bank_gl_id = row
        .feed_account_gl_account_id
        .ok_or_else(|| cat_err(CategorizationError::FeedAccountUnmapped))?;

    // Collect and load all referenced GL accounts (bank GL + target account(s)).
    let mut acct_ids = vec![bank_gl_id];
    match &categorization.target {
        CategorizationTarget::Single { account_id } => acct_ids.push(*account_id),
        CategorizationTarget::Splits(splits) => {
            for s in splits {
                acct_ids.push(s.account_id);
            }
        }
    }
    let unique_ids: Vec<Uuid> = acct_ids.into_iter().collect::<HashSet<_>>().into_iter().collect();
    let loaded = accounts::get_many_by_ids(&mut cx.tx, &unique_ids).await?;
    let by_id: HashMap<Uuid, Account> = loaded.into_iter().map(|a| (a.id, a)).collect();

    let bank_acct = by_id
        .get(&bank_gl_id)
        .ok_or_else(|| CommandError::refused("account_not_found", format!("feed GL account {bank_gl_id} not found")))?;

    let spec = match &categorization.target {
        CategorizationTarget::Single { account_id } => {
            let target = by_id
                .get(account_id)
                .ok_or_else(|| CommandError::refused("account_not_found", format!("account {account_id} not found")))?;
            CategorizationSpec::Single {
                account: to_cat_account(target),
                segments: categorization.segments.clone(),
            }
        }
        CategorizationTarget::Splits(splits) => {
            let mut split_specs = Vec::with_capacity(splits.len());
            for s in splits {
                let target = by_id.get(&s.account_id).ok_or_else(|| {
                    CommandError::refused("account_not_found", format!("account {} not found", s.account_id))
                })?;
                split_specs.push(SplitLineSpec {
                    account: to_cat_account(target),
                    amount: s.amount,
                    memo: s.memo.as_deref(),
                    segments: s.segments.clone(),
                });
            }
            CategorizationSpec::Splits {
                lines: split_specs,
                default_segments: categorization.segments.clone(),
            }
        }
    };

    let bank_row = BankRowInput {
        status: row.status,
        amount: row.amount_cents,
        feed_gl_account: Some(to_cat_account(bank_acct)),
        description: row.description.as_deref(),
    };
    let built = categorization::build_categorization_with_policy(
        &bank_row,
        &spec,
        categorization.memo.as_deref(),
        control_policy,
    )
    .map_err(cat_err)?;

    if let Some(cid) = categorization.contact_id {
        contact::ensure_active_contacts(cx, [cid]).await?;
    }

    let period = match categorization.period_id {
        Some(pid) => {
            let p = periods::get_for_update(&mut cx.tx, pid)
                .await?
                .ok_or_else(|| CommandError::refused("period_not_found", "period not found"))?;
            if !p.status.accepts_edits() {
                return Err(CommandError::refused(
                    "period_locked",
                    format!("period '{}' ({} to {}) is closed", p.name, p.start_date, p.end_date),
                ));
            }
            p
        }
        None => period_cmd::find_or_create_open_period_for_date(cx, row.posted_on).await?,
    };

    let line_count = built.lines.len();
    let mode = match &categorization.target {
        CategorizationTarget::Single { .. } => "single",
        CategorizationTarget::Splits(_) => "split",
    };
    let line_inputs: Vec<journal_cmd::LineInput> = built
        .lines
        .into_iter()
        .map(|l| journal_cmd::LineInput {
            account_id: l.account_id,
            side: l.side,
            amount: l.amount,
            memo: l.memo,
            contact_id: None,
            position: Some(l.position),
            segments: l
                .segments
                .into_iter()
                .map(|s| journal_cmd::LineSegmentInput {
                    segment_type_id: s.segment_type_id,
                    segment_id: s.segment_id,
                })
                .collect(),
        })
        .collect();

    let (posted, _totals) = journal_cmd::create_and_post_entry_in_tx(
        cx,
        journal_cmd::PostEntryParams {
            period,
            entry_date: row.posted_on,
            memo: built.memo,
            entry_type: EntryType::Standard,
            source: categorization.source,
            contact_id: categorization.contact_id,
            lines: line_inputs,
        },
    )
    .await?;

    if let Some(cid) = categorization.contact_id
        && row.contact_id != Some(cid)
    {
        bank_transactions::update_metadata(&mut cx.tx, row.id, row.memo.as_deref(), Some(cid), cx.now)
            .await
            .map_err(write_err)?;
    }

    let (default_actor_kind, default_actor_id) = actor_identity(cx.actor);
    let created_by_kind = lineage.actor_kind.or(default_actor_kind);
    let created_by_id = if lineage.actor_kind.is_some() {
        lineage.actor_id
    } else {
        lineage.actor_id.or(default_actor_id)
    };
    let mutation_decision_id = lineage.mutation_decision_id.or(cx.mutation_decision_id);
    let evidence = if lineage.evidence.is_null() {
        json!({})
    } else {
        lineage.evidence
    };

    let (updated, posting) = bank_transactions::link_to_journal_entry(
        &mut cx.tx,
        cx.company_id,
        row.id,
        TransactionStatus::Categorized,
        posted.id,
        &OpenPostingLink {
            created_by_kind,
            created_by_id,
            mutation_decision_id,
            rule_type: lineage.rule_type.as_deref(),
            rule_id: lineage.rule_id,
            rule_version: lineage.rule_version,
            rule_version_id: lineage.rule_version_id,
            evidence: &evidence,
        },
        cx.now,
    )
    .await
    .map_err(write_err)?;

    let mut event_payload = json!({
        "bank_transaction_id": updated.id,
        "feed_account_id": updated.feed_account_id,
        "journal_entry_id": posted.id,
        "posting_id": posting.id,
        "period_id": posted.period_id,
        "posted_on": updated.posted_on,
        "amount_cents": updated.amount_cents,
        "mode": mode,
        "line_count": line_count,
        "contact_id": categorization.contact_id,
    });
    if let Some(decision_id) = mutation_decision_id {
        event_payload["mutation_decision_id"] = json!(decision_id);
    }
    if let Some(rule_id) = lineage.rule_id {
        event_payload["rule_id"] = json!(rule_id);
    }
    if let Some(rule_version) = lineage.rule_version {
        event_payload["rule_version"] = json!(rule_version);
    }
    if let Some(rule_version_id) = lineage.rule_version_id {
        event_payload["rule_version_id"] = json!(rule_version_id);
    }
    if let Some(ref rule_name) = updated.applied_rule_name {
        event_payload["rule_name"] = json!(rule_name);
    }
    if let Some(ref attribution) = updated.categorization_attribution {
        event_payload["attribution"] = json!(attribution);
        event_payload["summary"] = json!(attribution);
    }
    cx.emit("bank_transaction.categorized", Some(updated.id), event_payload)
        .await?;

    // Merchant memory (#53) learns inside the categorize transaction, so a
    // failure rolls the categorization back instead of being swallowed. Splits
    // learn the contact only.
    if categorization.learn_merchant_memory {
        let learned_account = match &categorization.target {
            CategorizationTarget::Single { account_id } => Some(*account_id),
            CategorizationTarget::Splits(_) => None,
        };
        merchant_mappings::learn_from_description(
            &mut cx.tx,
            cx.company_id,
            row.description.as_deref(),
            categorization.contact_id,
            learned_account,
            merchant_mapping::actor_ref(cx.actor),
            cx.now,
        )
        .await
        .map_err(|e| CommandError::Internal(anyhow::anyhow!("merchant memory learning failed: {e}")))?;
    }

    // Seam for issue #54 (AI suggestion outcomes): once ai_suggestions lands,
    // record `accepted` if the chosen account matches the live pending
    // suggestion, otherwise `edited`, when `!cx.preview`.

    Ok(CategorizeOutcome {
        transaction: updated,
        journal_entry: posted,
        posting,
    })
}

// ── bank_transaction.categorize & bulk_categorize ─────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CategorizeSplitInput {
    account_id: Uuid,
    amount_cents: i64,
    memo: Option<String>,
    segment_id: Option<Uuid>,
    #[serde(default)]
    segments: Vec<journal_cmd::LineSegmentInput>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CategorizeInput {
    id: Uuid,
    account_id: Option<Uuid>,
    splits: Option<Vec<CategorizeSplitInput>>,
    period_id: Option<Uuid>,
    memo: Option<String>,
    contact_id: Option<Uuid>,
    segment_id: Option<Uuid>,
    #[serde(default)]
    segments: Vec<journal_cmd::LineSegmentInput>,
}

async fn resolve_segment_inputs(
    cx: &mut Cx<'_>,
    segment_id: Option<Uuid>,
    segments_input: Vec<journal_cmd::LineSegmentInput>,
) -> Result<Vec<LineSegmentAssignment>, CommandError> {
    if segment_id.is_some() && !segments_input.is_empty() {
        return Err(CommandError::Invalid(
            "provide either segment_id or segments, not both".into(),
        ));
    }
    if let Some(sid) = segment_id {
        let seg = segments::get_segment_by_id(&mut cx.tx, sid)
            .await?
            .ok_or_else(|| CommandError::refused("unknown_segment", format!("segment {sid} not found")))?;
        return Ok(vec![LineSegmentAssignment {
            segment_type_id: seg.segment_type_id,
            segment_id: seg.id,
        }]);
    }
    Ok(segments_input
        .into_iter()
        .map(|s| LineSegmentAssignment {
            segment_type_id: s.segment_type_id,
            segment_id: s.segment_id,
        })
        .collect())
}

async fn categorize(cx: &mut Cx<'_>, input: CategorizeInput) -> Result<Value, CommandError> {
    let target = match (input.account_id, input.splits) {
        (Some(_), Some(_)) | (None, None) => {
            return Err(CommandError::Invalid(
                "provide either account_id or splits, not both".into(),
            ));
        }
        (Some(account_id), None) => CategorizationTarget::Single { account_id },
        (None, Some(raw_splits)) => {
            let mut resolved_splits = Vec::with_capacity(raw_splits.len());
            for s in raw_splits {
                let segs = resolve_segment_inputs(cx, s.segment_id, s.segments).await?;
                resolved_splits.push(CategorizationSplit {
                    account_id: s.account_id,
                    amount: Cents(s.amount_cents),
                    memo: s.memo,
                    segments: segs,
                });
            }
            CategorizationTarget::Splits(resolved_splits)
        }
    };

    let entry_segments = resolve_segment_inputs(cx, input.segment_id, input.segments).await?;

    let row = bank_transactions::get_for_update(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("bank_transaction"))?;

    let outcome = categorize_row(
        cx,
        &row,
        Categorization {
            target,
            period_id: input.period_id,
            memo: input.memo,
            contact_id: input.contact_id,
            segments: entry_segments,
            source: EntrySource::Import,
            learn_merchant_memory: true,
        },
        CategorizationLineage {
            evidence: json!({ "source": "bank_transaction.categorize" }),
            ..Default::default()
        },
    )
    .await?;

    let journal_entry = journal_cmd::serialize_detail(cx, outcome.journal_entry).await?;
    Ok(json!({
        "transaction": BankTransactionView::from(outcome.transaction),
        "journal_entry": journal_entry,
        "posting": outcome.posting,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BulkCategorizeInput {
    ids: Vec<Uuid>,
    account_id: Uuid,
    memo: Option<String>,
    contact_id: Option<Uuid>,
    segment_id: Option<Uuid>,
    #[serde(default)]
    segments: Vec<journal_cmd::LineSegmentInput>,
}

async fn bulk_categorize(cx: &mut Cx<'_>, input: BulkCategorizeInput) -> Result<Value, CommandError> {
    if input.ids.is_empty() {
        return Err(CommandError::Invalid("ids must not be empty".into()));
    }
    domain::validate_id_count(input.ids.len()).map_err(domain_err)?;
    let ids = dedupe_ids(input.ids);

    // Pre-validate shared target account, contact, memo, and segments before
    // processing individual rows so batch-wide bad inputs fail fast with their
    // exact refusal code.
    let target_acct = accounts::get_by_id(&mut cx.tx, input.account_id)
        .await?
        .ok_or_else(|| CommandError::refused("account_not_found", format!("account {} not found", input.account_id)))?;
    if !target_acct.active {
        return Err(cat_err(CategorizationError::AccountInactive));
    }
    if let Some(sub_type) = target_acct.sub_type
        && categorization::is_ar_or_ap_sub_type(Some(sub_type))
    {
        return Err(cat_err(CategorizationError::ControlAccountNotAllowed { sub_type }));
    }
    if let Some(cid) = input.contact_id {
        contact::ensure_active_contacts(cx, [cid]).await?;
    }
    categorization::resolve_entry_memo(input.memo.as_deref(), None).map_err(cat_err)?;
    let entry_segments = resolve_segment_inputs(cx, input.segment_id, input.segments).await?;

    let mut successes = Vec::new();
    let mut journal_entry_ids = Vec::new();
    let mut failures = Vec::new();

    for id in ids {
        let account_id = input.account_id;
        let memo = input.memo.clone();
        let contact_id = input.contact_id;
        let segs = entry_segments.clone();

        match cx
            .in_savepoint("bank_txn_categorize", move |cx| {
                Box::pin(async move {
                    let row = bank_transactions::get_for_update(&mut cx.tx, id)
                        .await?
                        .ok_or(CommandError::NotFound("bank_transaction"))?;
                    categorize_row(
                        cx,
                        &row,
                        Categorization {
                            target: CategorizationTarget::Single { account_id },
                            period_id: None,
                            memo,
                            contact_id,
                            segments: segs,
                            source: EntrySource::Import,
                            learn_merchant_memory: true,
                        },
                        CategorizationLineage {
                            evidence: json!({ "source": "bank_transaction.bulk_categorize" }),
                            ..Default::default()
                        },
                    )
                    .await
                })
            })
            .await
        {
            Ok(outcome) => {
                successes.push(outcome.transaction.id);
                journal_entry_ids.push(outcome.journal_entry.id);
            }
            Err(CommandError::Internal(err)) => return Err(CommandError::Internal(err)),
            Err(err) => failures.push(BulkFailure {
                id,
                code: err.code(),
                error: err.to_string(),
            }),
        }
    }

    if successes.is_empty() {
        let mut extra = Map::new();
        extra.insert("failures".into(), json!(failures));
        return Err(CommandError::conflict_with(
            "no_change",
            "bank_transaction.bulk_categorize changed nothing",
            extra,
        ));
    }

    Ok(json!({
        "successes": successes,
        "journal_entry_ids": journal_entry_ids,
        "failures": failures,
    }))
}

pub(crate) fn serialize_transaction_view(txn: ImportedTransaction) -> Result<Value, CommandError> {
    serde_json::to_value(BankTransactionView::from(txn)).map_err(|e| CommandError::Internal(e.into()))
}

// ── bank_transaction.acknowledge_provider ────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AcknowledgeProviderInput {
    id: Option<Uuid>,
    ids: Option<Vec<Uuid>>,
    note: String,
}

async fn acknowledge_one(
    cx: &mut Cx<'_>,
    id: Uuid,
    note: &str,
) -> Result<(ImportedTransaction, ProviderAcknowledgement), CommandError> {
    let before = bank_transactions::get_for_update(&mut cx.tx, id)
        .await?
        .ok_or(CommandError::NotFound("bank_transaction"))?;

    let verdict = domain_feed_health::extract_provider_verdict(&before.raw_payload).ok_or_else(|| {
        let err = domain_feed_health::AcknowledgeError::NothingToAcknowledge;
        CommandError::refused(err.code(), err.to_string())
    })?;

    let (actor_kind_opt, actor_id) = actor_identity(cx.actor);
    let actor_kind = actor_kind_opt.unwrap_or(ActorKind::System);

    let ack = store_feed_health::insert_acknowledgement(
        &mut cx.tx,
        cx.company_id,
        &NewProviderAcknowledgement {
            imported_transaction_id: before.id,
            provider_status: &verdict.status,
            provider_amount_cents: verdict.amount_cents,
            note,
            actor_kind,
            actor_id,
            acknowledged_at: cx.now,
        },
        cx.now,
    )
    .await?;

    let next_memo = domain_feed_health::append_confirmed_memo(before.memo.as_deref(), note);
    let updated =
        bank_transactions::update_metadata(&mut cx.tx, before.id, Some(&next_memo), before.contact_id, cx.now)
            .await
            .map_err(write_err)?
            .ok_or(CommandError::NotFound("bank_transaction"))?;

    cx.emit(
        "feed.provider_status_acknowledged",
        Some(updated.id),
        json!({
            "imported_transaction_id": updated.id,
            "feed_account_id": updated.feed_account_id,
            "acknowledgement_id": ack.id,
            "provider_status": verdict.status,
            "provider_amount_minor": verdict.amount_cents,
            "row_amount_minor": updated.amount_cents,
            "note": note,
        }),
    )
    .await?;

    Ok((updated, ack))
}

async fn acknowledge_provider(cx: &mut Cx<'_>, input: AcknowledgeProviderInput) -> Result<Value, CommandError> {
    let note = domain_feed_health::validate_acknowledge_note(&input.note)
        .map_err(|e| CommandError::refused(e.code(), e.to_string()))?;

    match (input.id, input.ids) {
        (Some(_), Some(_)) | (None, None) => Err(CommandError::Invalid("provide exactly one of id or ids".into())),
        (Some(id), None) => {
            let (updated, ack) = acknowledge_one(cx, id, &note).await?;
            Ok(json!({
                "transaction": BankTransactionDetailView::from(updated),
                "acknowledgement": ack,
            }))
        }
        (None, Some(raw_ids)) => {
            if raw_ids.is_empty() || raw_ids.len() > domain_feed_health::MAX_ACKNOWLEDGE_BATCH {
                return Err(CommandError::Invalid(format!(
                    "ids must contain 1..={} transaction ids",
                    domain_feed_health::MAX_ACKNOWLEDGE_BATCH
                )));
            }
            let ids = dedupe_ids(raw_ids);
            let mut acknowledged = 0usize;
            let mut results = Vec::with_capacity(ids.len());

            for id in ids {
                let note_owned = note.clone();
                match cx
                    .in_savepoint("ack_provider", move |cx| {
                        Box::pin(async move { acknowledge_one(cx, id, &note_owned).await })
                    })
                    .await
                {
                    Ok((updated, ack)) => {
                        acknowledged += 1;
                        results.push(json!({
                            "transaction_id": id,
                            "ok": true,
                            "provider_status": ack.provider_status,
                            "provider_amount_minor": ack.provider_amount_cents,
                            "memo": updated.memo,
                            "acknowledgement": ack,
                        }));
                    }
                    Err(CommandError::Internal(err)) => return Err(CommandError::Internal(err)),
                    Err(err) => {
                        results.push(json!({
                            "transaction_id": id,
                            "ok": false,
                            "error": err.code(),
                            "message": err.to_string(),
                        }));
                    }
                }
            }

            if acknowledged == 0 {
                let mut extra = Map::new();
                extra.insert("acknowledged".into(), json!(0));
                extra.insert("results".into(), json!(results));
                return Err(CommandError::conflict_with(
                    "no_change",
                    "bank_transaction.acknowledge_provider changed nothing",
                    extra,
                ));
            }

            Ok(json!({
                "acknowledged": acknowledged,
                "results": results,
            }))
        }
    }
}
