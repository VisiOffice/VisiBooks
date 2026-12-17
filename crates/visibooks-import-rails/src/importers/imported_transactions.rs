//! Imports Rails `books_imported_transactions` and `books_transaction_postings`
//! (team-owned) into VisiBooks `imported_transactions` and `transaction_postings`.
//!
//! - Runs after `connections`, `feed_accounts`, `contacts`, `journal_entries`,
//!   and `rule_versions`.
//! - Translates Rails `amount_minor` directly to `amount_cents` (`Cents`).
//! - Maps all foreign keys through `import_id_map`; bad or orphaned rows are
//!   flagged and skipped without aborting the company import.

use std::collections::HashMap;

use chrono::{DateTime, NaiveDate, Utc};
use serde_json::{Value, json};
use sqlx::Row;
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::bank_transaction::{PostingLifecycleStatus, TransactionStatus};
use visibooks_domain::connection as domain_conn;
use visibooks_domain::feed_health as domain_feed_health;
use visibooks_store::bank_transactions::{self, ImportPostingRow, ImportTransactionRow, WriteError};
use visibooks_store::events::ActorKind;
use visibooks_store::feed_health::{self as store_feed_health, NewProviderAcknowledgement};

use crate::ImportContext;
use crate::importers::agent_keys::RAILS_TABLE_API_KEYS;
use crate::importers::connections::{RAILS_TABLE_CONNECTIONS, RAILS_TABLE_FEED_ACCOUNTS};
use crate::importers::contacts::RAILS_TABLE_CONTACTS;
use crate::importers::journal_entries::RAILS_TABLE_JOURNAL_ENTRIES;
use crate::importers::people::RAILS_TABLE_USERS;
use crate::importers::recurring::{RAILS_TABLE_RECURRING_ENTRIES, RAILS_TABLE_RULE_VERSIONS};
use crate::importers::rules::RAILS_TABLE_CATEGORIZATION_RULES;
use crate::importers::{BoxFuture, TableImporter};
use crate::report::TableOutcome;

pub const RAILS_TABLE_IMPORTED_TRANSACTIONS: &str = "books_imported_transactions";
pub const RAILS_TABLE_TRANSACTION_POSTINGS: &str = "books_transaction_postings";
const RAILS_TABLE_MUTATION_DECISIONS: &str = "books_mutation_decisions";

/// Translates Rails `Books::ImportedTransaction.statuses`:
/// `{ pending: 0, categorized: 1, matched: 2, ignored: 3, resolved: 4 }`.
fn translate_transaction_status(raw: i32) -> Option<TransactionStatus> {
    Some(match raw {
        0 => TransactionStatus::Pending,
        1 => TransactionStatus::Categorized,
        2 => TransactionStatus::Matched,
        3 => TransactionStatus::Ignored,
        4 => TransactionStatus::Resolved,
        _ => return None,
    })
}

/// Translates Rails `Books::TransactionPosting.lifecycle_statuses`:
/// `{ active: 0, reversed: 1, voided: 2 }`.
fn translate_posting_status(raw: i32) -> Option<PostingLifecycleStatus> {
    Some(match raw {
        0 => PostingLifecycleStatus::Active,
        1 => PostingLifecycleStatus::Reversed,
        2 => PostingLifecycleStatus::Voided,
        _ => return None,
    })
}

fn trim_non_empty(raw: Option<String>) -> Option<String> {
    raw.and_then(|s| {
        let t = s.trim();
        if t.is_empty() { None } else { Some(t.to_owned()) }
    })
}

fn resolve_polymorphic_actor(
    rails_row_id: i64,
    field: &str,
    actor_type: Option<&str>,
    actor_id: Option<i64>,
    users_map: &HashMap<i64, Uuid>,
    api_keys_map: &HashMap<i64, Uuid>,
    outcome: &mut TableOutcome,
) -> (Option<ActorKind>, Option<Uuid>) {
    let Some(kind_raw) = actor_type.map(str::trim).filter(|s| !s.is_empty()) else {
        return (None, None);
    };
    match kind_raw {
        "User" => match actor_id.and_then(|id| users_map.get(&id).copied()) {
            Some(uid) => (Some(ActorKind::Person), Some(uid)),
            None => {
                outcome.flag(
                    rails_row_id,
                    "unmapped_actor",
                    format!(
                        "Rails transaction_posting {rails_row_id} {field} User {:?} not in import_id_map; cleared",
                        actor_id
                    ),
                );
                (None, None)
            }
        },
        "Books::ApiKey" | "ApiKey" => match actor_id.and_then(|id| api_keys_map.get(&id).copied()) {
            Some(kid) => (Some(ActorKind::Agent), Some(kid)),
            None => {
                outcome.flag(
                    rails_row_id,
                    "unmapped_actor",
                    format!(
                        "Rails transaction_posting {rails_row_id} {field} ApiKey {:?} not in import_id_map; cleared",
                        actor_id
                    ),
                );
                (None, None)
            }
        },
        "System" | "system" => (Some(ActorKind::System), None),
        other => {
            outcome.flag(
                rails_row_id,
                "unknown_actor_type",
                format!("Rails transaction_posting {rails_row_id} has unsupported {field}_type '{other}'; cleared"),
            );
            (None, None)
        }
    }
}

pub struct ImportedTransactionsImporter;

impl TableImporter for ImportedTransactionsImporter {
    fn table_name(&self) -> &'static str {
        RAILS_TABLE_IMPORTED_TRANSACTIONS
    }

    fn import<'a>(&'a self, cx: &'a mut ImportContext) -> BoxFuture<'a, anyhow::Result<TableOutcome>> {
        Box::pin(async move {
            let mut outcome = TableOutcome::new(RAILS_TABLE_IMPORTED_TRANSACTIONS);

            if !cx.rails_table_exists(RAILS_TABLE_IMPORTED_TRANSACTIONS).await? {
                return Ok(outcome);
            }

            let rows = sqlx::query(
                "SELECT id, connection_id, feed_account_id, external_id, posted_on,
                        description, amount_minor, currency, raw_payload, memo,
                        contact_id, journal_entry_id, batch_ref, status, resolution_type,
                        created_at::timestamptz AS created_at,
                        updated_at::timestamptz AS updated_at
                 FROM books_imported_transactions
                 WHERE owner_type = $1 AND owner_id = $2
                 ORDER BY id",
            )
            .bind(cx.rails_owner_type)
            .bind(cx.rails_company_id)
            .fetch_all(&mut *cx.rails_tx)
            .await?;

            if rows.is_empty() {
                return Ok(outcome);
            }

            let conn_map = cx.load_id_map(RAILS_TABLE_CONNECTIONS).await?;
            let feed_map = cx.load_id_map(RAILS_TABLE_FEED_ACCOUNTS).await?;
            let contact_map = cx.load_id_map(RAILS_TABLE_CONTACTS).await?;
            let je_map = cx.load_id_map(RAILS_TABLE_JOURNAL_ENTRIES).await?;
            let users_map = cx.load_id_map(RAILS_TABLE_USERS).await?;
            let existing_map = cx.load_id_map(RAILS_TABLE_IMPORTED_TRANSACTIONS).await?;

            for row in &rows {
                let rails_id: i64 = row.get("id");
                let rails_conn_id: Option<i64> = row.get("connection_id");
                let rails_feed_id: Option<i64> = row.get("feed_account_id");
                let raw_ext_id: String = row.get("external_id");
                let posted_on: NaiveDate = row.get("posted_on");
                let description: Option<String> = row.get("description");
                let amount_minor: i64 = row.get("amount_minor");
                let raw_currency: String = row.get("currency");
                let raw_payload: Option<Value> = row.get("raw_payload");
                let memo: Option<String> = row.get("memo");
                let rails_contact_id: Option<i64> = row.get("contact_id");
                let rails_je_id: Option<i64> = row.get("journal_entry_id");
                let raw_batch_ref: Option<String> = row.get("batch_ref");
                let raw_status: i32 = row.get("status");
                let raw_resolution_type: Option<String> = row.get("resolution_type");
                let created_at: DateTime<Utc> = row.get("created_at");
                let updated_at: DateTime<Utc> = row.get("updated_at");

                let Some(connection_id) = rails_conn_id.and_then(|id| conn_map.get(&id).copied()) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "connection_not_imported",
                        format!(
                            "Rails imported_transaction {rails_id} references connection {:?} which was not imported; skipped",
                            rails_conn_id
                        ),
                    );
                    continue;
                };

                let Some(feed_account_id) = rails_feed_id.and_then(|id| feed_map.get(&id).copied()) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "feed_account_not_imported",
                        format!(
                            "Rails imported_transaction {rails_id} references feed_account {:?} which was not imported; skipped",
                            rails_feed_id
                        ),
                    );
                    continue;
                };

                let ext_id = raw_ext_id.trim();
                if ext_id.is_empty() || ext_id.chars().count() > 255 {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "invalid_external_id",
                        format!("Rails imported_transaction {rails_id} has invalid external_id; skipped"),
                    );
                    continue;
                }

                let currency = match domain_conn::validate_currency(&raw_currency) {
                    Ok(c) => c,
                    Err(_) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "unsupported_currency",
                            format!(
                                "Rails imported_transaction {rails_id} has unsupported currency '{raw_currency}'; skipped"
                            ),
                        );
                        continue;
                    }
                };

                let Some(status) = translate_transaction_status(raw_status) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "unknown_status",
                        format!("Rails imported_transaction {rails_id} has unknown status enum {raw_status}; skipped"),
                    );
                    continue;
                };

                let contact_id = match rails_contact_id {
                    None => None,
                    Some(rcid) => match contact_map.get(&rcid).copied() {
                        Some(cid) => Some(cid),
                        None => {
                            outcome.flag(
                                rails_id,
                                "missing_contact",
                                format!(
                                    "Rails imported_transaction {rails_id} references contact {rcid} not in import_id_map; imported without contact"
                                ),
                            );
                            None
                        }
                    },
                };

                let mapped_je_id = match rails_je_id {
                    None => None,
                    Some(rje) => je_map.get(&rje).copied(),
                };

                let journal_entry_id = if status.requires_journal_entry() {
                    match mapped_je_id {
                        Some(je_id) => Some(je_id),
                        None => {
                            outcome.record_skipped();
                            outcome.flag(
                                rails_id,
                                "missing_journal_entry",
                                format!(
                                    "Rails imported_transaction {rails_id} ({status}) references journal_entry {:?} which is missing or not imported; skipped",
                                    rails_je_id
                                ),
                            );
                            continue;
                        }
                    }
                } else if status.forbids_journal_entry() {
                    if rails_je_id.is_some() {
                        outcome.flag(
                            rails_id,
                            "dangling_journal_entry_cleared",
                            format!(
                                "Rails imported_transaction {rails_id} ({status}) had journal_entry_id {:?}; cleared to satisfy status invariant",
                                rails_je_id
                            ),
                        );
                    }
                    None
                } else {
                    if rails_je_id.is_some() && mapped_je_id.is_none() {
                        outcome.flag(
                            rails_id,
                            "missing_journal_entry",
                            format!(
                                "Rails imported_transaction {rails_id} ({status}) references unmapped journal_entry {:?}; imported without link",
                                rails_je_id
                            ),
                        );
                    }
                    mapped_je_id
                };

                let batch_ref = trim_non_empty(raw_batch_ref);
                let resolution_type = trim_non_empty(raw_resolution_type);
                let mut payload = raw_payload.unwrap_or_else(|| json!({}));
                let legacy_ack = domain_feed_health::extract_legacy_rails_ack(&payload);
                if legacy_ack.is_some()
                    && let Some(obj) = payload.as_object_mut()
                {
                    // Issue #46: keep raw_payload strictly what the provider said;
                    // migrate legacy Rails `visibooks` acknowledgements to their own table.
                    obj.remove("visibooks");
                }
                let existing_id = existing_map.get(&rails_id).copied();

                let imp = ImportTransactionRow {
                    connection_id,
                    feed_account_id,
                    external_id: ext_id,
                    posted_on,
                    description: description.as_deref(),
                    amount: Cents(amount_minor),
                    currency,
                    raw_payload: &payload,
                    memo: memo.as_deref(),
                    contact_id,
                    journal_entry_id,
                    batch_ref: batch_ref.as_deref(),
                    status,
                    resolution_type: resolution_type.as_deref(),
                    created_at,
                    updated_at,
                };

                match bank_transactions::upsert_imported_transaction_for_import(
                    &mut cx.target_tx,
                    cx.company_id,
                    existing_id,
                    &imp,
                )
                .await
                {
                    Ok((new_id, upsert)) => {
                        cx.record_id(RAILS_TABLE_IMPORTED_TRANSACTIONS, rails_id, new_id)
                            .await?;
                        if let Some(ack) = legacy_ack {
                            let already = store_feed_health::has_matching_latest_acknowledgement(
                                &mut cx.target_tx,
                                new_id,
                                &ack.provider_status,
                                ack.provider_amount_cents,
                            )
                            .await?;
                            if !already {
                                let (actor_kind, actor_id) = match ack
                                    .acknowledged_by_rails_user_id
                                    .and_then(|uid| users_map.get(&uid).copied())
                                {
                                    Some(person_id) => (ActorKind::Person, Some(person_id)),
                                    None => (ActorKind::System, None),
                                };
                                let ack_at = ack.acknowledged_at.unwrap_or(updated_at);
                                store_feed_health::insert_acknowledgement(
                                    &mut cx.target_tx,
                                    cx.company_id,
                                    &NewProviderAcknowledgement {
                                        imported_transaction_id: new_id,
                                        provider_status: &ack.provider_status,
                                        provider_amount_cents: ack.provider_amount_cents,
                                        note: &ack.note,
                                        actor_kind,
                                        actor_id,
                                        acknowledged_at: ack_at,
                                    },
                                    ack_at,
                                )
                                .await?;
                            }
                        }
                        outcome.record_upsert(upsert);
                    }
                    Err(WriteError::DuplicateExternalId) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "duplicate_external_id",
                            format!(
                                "Rails imported_transaction {rails_id} collides on (feed_account_id, external_id '{ext_id}'); skipped"
                            ),
                        );
                    }
                    Err(WriteError::Db(e)) => return Err(e),
                    Err(other) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "import_constraint_error",
                            format!("Rails imported_transaction {rails_id} failed constraint: {other}; skipped"),
                        );
                    }
                }
            }

            Ok(outcome)
        })
    }
}

pub struct TransactionPostingsImporter;

impl TableImporter for TransactionPostingsImporter {
    fn table_name(&self) -> &'static str {
        RAILS_TABLE_TRANSACTION_POSTINGS
    }

    fn import<'a>(&'a self, cx: &'a mut ImportContext) -> BoxFuture<'a, anyhow::Result<TableOutcome>> {
        Box::pin(async move {
            let mut outcome = TableOutcome::new(RAILS_TABLE_TRANSACTION_POSTINGS);

            if !cx.rails_table_exists(RAILS_TABLE_TRANSACTION_POSTINGS).await? {
                return Ok(outcome);
            }

            let rows = sqlx::query(
                "SELECT id, imported_transaction_id, journal_entry_id, lifecycle_status,
                        created_by_type, created_by_id, ended_by_type, ended_by_id,
                        ended_at::timestamptz AS ended_at, end_reason,
                        mutation_decision_id, rule_type, rule_id, rule_version, rule_version_id,
                        evidence,
                        created_at::timestamptz AS created_at,
                        updated_at::timestamptz AS updated_at
                 FROM books_transaction_postings
                 WHERE owner_type = $1 AND owner_id = $2
                 ORDER BY id",
            )
            .bind(cx.rails_owner_type)
            .bind(cx.rails_company_id)
            .fetch_all(&mut *cx.rails_tx)
            .await?;

            if rows.is_empty() {
                return Ok(outcome);
            }

            let txn_map = cx.load_id_map(RAILS_TABLE_IMPORTED_TRANSACTIONS).await?;
            let je_map = cx.load_id_map(RAILS_TABLE_JOURNAL_ENTRIES).await?;
            let users_map = cx.load_id_map(RAILS_TABLE_USERS).await?;
            let api_keys_map = cx.load_id_map(RAILS_TABLE_API_KEYS).await?;
            let decision_map = cx.load_id_map(RAILS_TABLE_MUTATION_DECISIONS).await?;
            let rule_versions_map = cx.load_id_map(RAILS_TABLE_RULE_VERSIONS).await?;
            let recurring_map = cx.load_id_map(RAILS_TABLE_RECURRING_ENTRIES).await?;
            let categorization_rules_map = cx.load_id_map(RAILS_TABLE_CATEGORIZATION_RULES).await?;
            let existing_map = cx.load_id_map(RAILS_TABLE_TRANSACTION_POSTINGS).await?;

            for row in &rows {
                let rails_id: i64 = row.get("id");
                let rails_txn_id: i64 = row.get("imported_transaction_id");
                let rails_je_id: i64 = row.get("journal_entry_id");
                let raw_status: i32 = row.get("lifecycle_status");
                let created_by_type: Option<String> = row.get("created_by_type");
                let created_by_id: Option<i64> = row.get("created_by_id");
                let ended_by_type: Option<String> = row.get("ended_by_type");
                let ended_by_id: Option<i64> = row.get("ended_by_id");
                let raw_ended_at: Option<DateTime<Utc>> = row.get("ended_at");
                let raw_end_reason: Option<String> = row.get("end_reason");
                let rails_decision_id: Option<i64> = row.get("mutation_decision_id");
                let raw_rule_type: Option<String> = row.get("rule_type");
                let rails_rule_id: Option<i64> = row.get("rule_id");
                let raw_rule_version: Option<i32> = row.get("rule_version");
                let rails_rule_version_id: Option<i64> = row.get("rule_version_id");
                let raw_evidence: Option<Value> = row.get("evidence");
                let created_at: DateTime<Utc> = row.get("created_at");
                let updated_at: DateTime<Utc> = row.get("updated_at");

                let Some(&imported_transaction_id) = txn_map.get(&rails_txn_id) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "imported_transaction_not_imported",
                        format!(
                            "Rails transaction_posting {rails_id} references imported_transaction {rails_txn_id} which was not imported; skipped"
                        ),
                    );
                    continue;
                };

                let Some(&journal_entry_id) = je_map.get(&rails_je_id) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "journal_entry_not_imported",
                        format!(
                            "Rails transaction_posting {rails_id} references journal_entry {rails_je_id} which was not imported; skipped"
                        ),
                    );
                    continue;
                };

                let Some(lifecycle_status) = translate_posting_status(raw_status) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "unknown_lifecycle_status",
                        format!(
                            "Rails transaction_posting {rails_id} has unknown lifecycle_status enum {raw_status}; skipped"
                        ),
                    );
                    continue;
                };

                let (created_by_kind, created_by_uuid) = resolve_polymorphic_actor(
                    rails_id,
                    "created_by",
                    created_by_type.as_deref(),
                    created_by_id,
                    &users_map,
                    &api_keys_map,
                    &mut outcome,
                );

                let (ended_by_kind, ended_by_uuid, ended_at, end_reason) = if lifecycle_status
                    == PostingLifecycleStatus::Active
                {
                    if raw_ended_at.is_some() || trim_non_empty(raw_end_reason).is_some() {
                        outcome.flag(
                            rails_id,
                            "active_posting_ended_metadata_cleared",
                            format!("Rails active transaction_posting {rails_id} had ended_at/end_reason set; cleared"),
                        );
                    }
                    (None, None, None, None)
                } else {
                    let (ek, eid) = resolve_polymorphic_actor(
                        rails_id,
                        "ended_by",
                        ended_by_type.as_deref(),
                        ended_by_id,
                        &users_map,
                        &api_keys_map,
                        &mut outcome,
                    );
                    let trimmed_reason = trim_non_empty(raw_end_reason);
                    let (ea, er) = match (raw_ended_at, trimmed_reason) {
                        (Some(ts), Some(reason)) => (Some(ts), Some(reason)),
                        (ts_opt, reason_opt) => {
                            outcome.flag(
                                    rails_id,
                                    "missing_end_metadata",
                                    format!(
                                        "Rails closed transaction_posting {rails_id} ({lifecycle_status}) was missing ended_at or end_reason; defaulted"
                                    ),
                                );
                            (
                                Some(ts_opt.unwrap_or(updated_at)),
                                Some(reason_opt.unwrap_or_else(|| "rails_import_unknown".to_owned())),
                            )
                        }
                    };
                    (ek, eid, ea, er)
                };

                let mutation_decision_id = rails_decision_id.and_then(|id| decision_map.get(&id).copied());
                let rule_type = trim_non_empty(raw_rule_type);
                let rule_id = match (rule_type.as_deref(), rails_rule_id) {
                    (Some("Books::RecurringJournalEntry"), Some(rid)) => recurring_map.get(&rid).copied(),
                    (Some("Books::CategorizationRule"), Some(rid)) => categorization_rules_map.get(&rid).copied(),
                    _ => None,
                };
                let rule_version = raw_rule_version.filter(|&v| v >= 1);
                let rule_version_id = rails_rule_version_id.and_then(|id| rule_versions_map.get(&id).copied());
                let evidence = raw_evidence.unwrap_or_else(|| json!({}));

                let existing_id = existing_map.get(&rails_id).copied();
                let imp = ImportPostingRow {
                    imported_transaction_id,
                    journal_entry_id,
                    lifecycle_status,
                    created_by_kind,
                    created_by_id: created_by_uuid,
                    ended_by_kind,
                    ended_by_id: ended_by_uuid,
                    ended_at,
                    end_reason: end_reason.as_deref(),
                    mutation_decision_id,
                    rule_type: rule_type.as_deref(),
                    rule_id,
                    rule_version,
                    rule_version_id,
                    evidence: &evidence,
                    created_at,
                    updated_at,
                };

                match bank_transactions::upsert_transaction_posting_for_import(
                    &mut cx.target_tx,
                    cx.company_id,
                    existing_id,
                    &imp,
                )
                .await
                {
                    Ok((new_id, upsert)) => {
                        cx.record_id(RAILS_TABLE_TRANSACTION_POSTINGS, rails_id, new_id).await?;
                        outcome.record_upsert(upsert);
                    }
                    Err(WriteError::DuplicateActivePosting) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "duplicate_active_posting",
                            format!(
                                "Rails transaction_posting {rails_id} violates one-active-posting-link invariant for imported_transaction {rails_txn_id}; skipped"
                            ),
                        );
                    }
                    Err(WriteError::Db(e)) => return Err(e),
                    Err(other) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "import_constraint_error",
                            format!("Rails transaction_posting {rails_id} failed constraint: {other}; skipped"),
                        );
                    }
                }
            }

            Ok(outcome)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enum_translations_match_rails_models() {
        assert_eq!(translate_transaction_status(0), Some(TransactionStatus::Pending));
        assert_eq!(translate_transaction_status(1), Some(TransactionStatus::Categorized));
        assert_eq!(translate_transaction_status(2), Some(TransactionStatus::Matched));
        assert_eq!(translate_transaction_status(3), Some(TransactionStatus::Ignored));
        assert_eq!(translate_transaction_status(4), Some(TransactionStatus::Resolved));
        assert_eq!(translate_transaction_status(5), None);

        assert_eq!(translate_posting_status(0), Some(PostingLifecycleStatus::Active));
        assert_eq!(translate_posting_status(1), Some(PostingLifecycleStatus::Reversed));
        assert_eq!(translate_posting_status(2), Some(PostingLifecycleStatus::Voided));
        assert_eq!(translate_posting_status(3), None);
    }
}
