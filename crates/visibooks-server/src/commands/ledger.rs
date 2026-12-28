use std::collections::HashSet;

use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;
use visibooks_domain::account::{self, AccountSubType, AccountType, NormalBalance};
use visibooks_domain::bank_transaction::TransactionStatus;
use visibooks_domain::ledger::{EntrySource, EntryStatus, EntryType};
use visibooks_domain::lineage::{
    self as domain_lineage, AuthorizationRecord, CashBasisApplicationEvidence, EvidenceEvent, LifecycleLink,
    LifecycleState, LineAccounting, LineageEvidence, LineageLifecycle, LineageResolution, LineageSubject,
    OpeningBoundary, OriginRecord, RecordRef, RuleRecord,
};
use visibooks_domain::opening_balance::OPENING_EQUITY_ACCOUNT_NAME;
use visibooks_store::accounts::{self, Account, NewAccount, WriteError as AccountWriteError};
use visibooks_store::bank_transactions::{self, TransactionPosting};
use visibooks_store::events::ActorKind;
use visibooks_store::journal::{self, JournalEntryRow};
use visibooks_store::lineage::{
    self as store_lineage, RAILS_TABLE_ACCOUNTS, RAILS_TABLE_AGENT_PROPOSALS, RAILS_TABLE_CATEGORIZATION_RULES,
    RAILS_TABLE_CSV_UPLOADS, RAILS_TABLE_IMPORTED_TRANSACTIONS, RAILS_TABLE_JOURNAL_ENTRIES, RAILS_TABLE_JOURNAL_LINES,
    RAILS_TABLE_OPENING_BALANCE_VERSIONS, RAILS_TABLE_RECURRING_ENTRIES, RAILS_TABLE_RULE_VERSIONS,
    RAILS_TABLE_SCHEDULED_ENTRIES,
};
use visibooks_store::{access, csv_uploads, opening_balances, rules};

use super::{CommandError, Cx, parse};

pub async fn run(cx: &mut Cx<'_>, name: &str, input: Value) -> Result<Value, CommandError> {
    match name {
        "ledger.check_invariants" => {
            let _: Empty = parse(input)?;
            check_invariants(cx).await
        }
        "ledger.lineage" => lineage(cx, parse(input)?).await,
        _ => Err(CommandError::Unknown(name.to_owned())),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Empty {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LineageInput {
    journal_entry_id: Option<Uuid>,
    journal_line_id: Option<Uuid>,
    bank_transaction_id: Option<Uuid>,
}

async fn check_invariants(cx: &mut Cx<'_>) -> Result<Value, CommandError> {
    let company = access::get_company(&mut cx.tx, cx.company_id)
        .await?
        .ok_or(CommandError::NotFound("company"))?;
    let reader = crate::invariants::CrossCompanyReader::from_cx(cx);
    let report =
        crate::invariants::run_default_checks_with_reader(&mut cx.tx, cx.company_id, company.name, cx.now, &reader)
            .await?;
    serde_json::to_value(report).map_err(|e| CommandError::Internal(e.into()))
}

async fn lineage(cx: &mut Cx<'_>, input: LineageInput) -> Result<Value, CommandError> {
    let subject =
        domain_lineage::select_subject(input.journal_entry_id, input.journal_line_id, input.bank_transaction_id)
            .map_err(|e| CommandError::refused(e.code(), e.to_string()))?;

    let resolution = match subject {
        LineageSubject::JournalEntry(entry_id) => {
            let entry = journal::get(&mut cx.tx, entry_id)
                .await?
                .ok_or(CommandError::NotFound("journal_entry"))?;
            resolve_journal_entry(cx, &entry, None).await?
        }
        LineageSubject::JournalLine(line_id) => resolve_journal_line_lineage(cx, line_id).await?,
        LineageSubject::BankTransaction(txn_id) => resolve_bank_transaction(cx, txn_id).await?,
    };

    serde_json::to_value(resolution).map_err(|e| CommandError::Internal(e.into()))
}

/// Resolves full persisted accounting lineage for one journal line within the
/// current company scope. Shared by `ledger.lineage` and
/// `report.profit_loss_explanation` so both use the exact same resolver.
pub(crate) async fn resolve_journal_line_lineage(
    cx: &mut Cx<'_>,
    line_id: Uuid,
) -> Result<LineageResolution, CommandError> {
    let line = store_lineage::get_journal_line(&mut cx.tx, line_id)
        .await?
        .ok_or(CommandError::NotFound("journal_line"))?;
    let entry = journal::get(&mut cx.tx, line.journal_entry_id)
        .await?
        .ok_or(CommandError::NotFound("journal_entry"))?;

    let mut line_ref = RecordRef::typed("journal_line", line.id);
    if let Some(m) = store_lineage::lookup_import_origin(&mut cx.tx, RAILS_TABLE_JOURNAL_LINES, line.id).await? {
        line_ref = line_ref.with_rails_origin(m.rails_table, m.rails_id);
    }

    let mut entry_ref = RecordRef::typed("journal_entry", entry.id);
    if let Some(m) = store_lineage::lookup_import_origin(&mut cx.tx, RAILS_TABLE_JOURNAL_ENTRIES, entry.id).await? {
        entry_ref = entry_ref.with_rails_origin(m.rails_table, m.rails_id);
    }

    let mut account_ref = RecordRef::named("account", line.account_id, Some(line.account_name.clone()));
    if let Some(m) = store_lineage::lookup_import_origin(&mut cx.tx, RAILS_TABLE_ACCOUNTS, line.account_id).await? {
        account_ref = account_ref.with_rails_origin(m.rails_table, m.rails_id);
    }

    let accounting = LineAccounting::from_line(entry_ref, account_ref, line.side, line.amount, line.memo);
    resolve_journal_entry(cx, &entry, Some((line_ref, accounting))).await
}

async fn attach_rails_origin(
    cx: &mut Cx<'_>,
    r: RecordRef,
    rails_table: &str,
    id: Uuid,
) -> Result<RecordRef, CommandError> {
    if let Some(m) = store_lineage::lookup_import_origin(&mut cx.tx, rails_table, id).await? {
        Ok(r.with_rails_origin(m.rails_table, m.rails_id))
    } else {
        Ok(r)
    }
}

fn push_unique_actor(
    actors: &mut Vec<RecordRef>,
    seen: &mut HashSet<(String, Option<Uuid>, Option<String>)>,
    r: RecordRef,
) {
    let key = (
        r.record_type.clone(),
        r.id,
        r.id.is_none().then(|| r.name.clone()).flatten(),
    );
    if seen.insert(key) {
        actors.push(r);
    }
}

fn parse_uuid_field(v: &Value, field: &str) -> Option<Uuid> {
    v.get(field)
        .and_then(Value::as_str)
        .and_then(|s| Uuid::parse_str(s).ok())
}

async fn resolve_journal_entry(
    cx: &mut Cx<'_>,
    entry: &JournalEntryRow,
    line_override: Option<(RecordRef, LineAccounting)>,
) -> Result<LineageResolution, CommandError> {
    let import_origin = store_lineage::lookup_import_origin(&mut cx.tx, RAILS_TABLE_JOURNAL_ENTRIES, entry.id).await?;
    let rails_entry_id = import_origin.as_ref().map(|m| m.rails_id);

    let mut entry_subject = RecordRef::typed("journal_entry", entry.id);
    if let Some(ref m) = import_origin {
        entry_subject = entry_subject.with_rails_origin(m.rails_table.clone(), m.rails_id);
    }

    let events = store_lineage::events_for_journal_entry(&mut cx.tx, entry.id, rails_entry_id).await?;
    let ob_versions = store_lineage::opening_balance_versions_for_entry(&mut cx.tx, entry.id).await?;
    let scheduled = store_lineage::scheduled_entries_for_journal_entry(&mut cx.tx, entry.id).await?;
    let proposals = store_lineage::proposals_for_journal_entry(&mut cx.tx, entry.id, rails_entry_id).await?;
    let csv_upload = match entry.csv_upload_id {
        Some(upload_id) => csv_uploads::get(&mut cx.tx, upload_id).await?,
        None => None,
    };
    let reversed_by_summary = match entry.reversed_by_id {
        Some(rev_id) => store_lineage::get_entry_summary(&mut cx.tx, rev_id).await?,
        None => None,
    };
    let reversal_of_summary = match entry.reversal_of_id {
        Some(orig_id) => store_lineage::get_entry_summary(&mut cx.tx, orig_id).await?,
        None => None,
    };
    let child_adjustments = store_lineage::adjustments_for_entry(&mut cx.tx, entry.id).await?;
    let posting_links = bank_transactions::list_postings_for_journal_entry(&mut cx.tx, entry.id).await?;
    let (doc_origins, doc_applications) =
        store_lineage::document_origins_and_applications_for_entry(&mut cx.tx, entry.id).await?;

    // Collect mutation decision IDs and subject IDs from events, proposals, and posting links.
    let mut decision_id_set: HashSet<Uuid> = HashSet::new();
    for ev in &events {
        if let Some(did) = ev.mutation_decision_id {
            decision_id_set.insert(did);
        }
        if let Some(did) = parse_uuid_field(&ev.payload, "mutation_decision_id") {
            decision_id_set.insert(did);
        }
    }
    let mut subject_ids = vec![entry.id];
    for p in &proposals {
        subject_ids.push(p.id);
        if let Some(did) = parse_uuid_field(&p.result, "mutation_decision_id") {
            decision_id_set.insert(did);
        }
    }
    for pl in &posting_links {
        if let Some(did) = pl.mutation_decision_id {
            decision_id_set.insert(did);
        }
    }
    let decision_ids: Vec<Uuid> = decision_id_set.into_iter().collect();
    let decisions = store_lineage::mutation_decisions_for(&mut cx.tx, &decision_ids, &subject_ids).await?;

    // Determine whether this entry was void-reversed (when reversed) and
    // whether this entry is itself a void reversal (when reversal_of_id is set).
    let entry_id_str = entry.id.to_string();
    let is_void_reversed = entry.status == EntryStatus::Reversed
        && (events.iter().any(|ev| {
            ev.kind == "journal.reversed"
                && (ev.entity_id == Some(entry.id)
                    || ev.payload.get("journal_entry_id").and_then(Value::as_str) == Some(entry_id_str.as_str()))
                && ev.payload.get("void_reversal").and_then(Value::as_bool) == Some(true)
        }) || reversed_by_summary
            .as_ref()
            .is_some_and(|rev| rev.entry_date != entry.entry_date));

    let is_self_void_reversal = entry.reversal_of_id.is_some()
        && (events.iter().any(|ev| {
            ev.kind == "journal.reversed"
                && ev.payload.get("reversal_id").and_then(Value::as_str) == Some(entry_id_str.as_str())
                && ev.payload.get("void_reversal").and_then(Value::as_bool) == Some(true)
        }) || reversal_of_summary
            .as_ref()
            .is_some_and(|orig| orig.entry_date != entry.entry_date));

    // Assemble persisted origins.
    let mut origins: Vec<OriginRecord> = Vec::new();
    let mut has_domain_origin = false;

    for v in &ob_versions {
        let rec_ref = attach_rails_origin(
            cx,
            RecordRef::typed("opening_balance_version", v.id),
            RAILS_TABLE_OPENING_BALANCE_VERSIONS,
            v.id,
        )
        .await?;
        let mut o = OriginRecord::new(rec_ref, "opening_boundary");
        o.lifecycle_status = Some(v.lifecycle_status.as_str().to_owned());
        o.ended_at = v.ended_at;
        o.end_reason = v.end_reason.clone();
        o.boundary = Some(OpeningBoundary {
            version_number: v.version_number,
            ledger_start_date: v.ledger_start_date,
            source: v.source.as_str().to_owned(),
            supersedes_id: v.supersedes_id,
            snapshot: v.snapshot.clone(),
            evidence: v.evidence.clone(),
        });
        origins.push(o);
        has_domain_origin = true;
    }

    let mut rules: Vec<RuleRecord> = Vec::new();
    for s in &scheduled {
        let se_ref = attach_rails_origin(
            cx,
            RecordRef::typed("scheduled_entry", s.scheduled_entry_id),
            RAILS_TABLE_SCHEDULED_ENTRIES,
            s.scheduled_entry_id,
        )
        .await?;
        let re_ref = attach_rails_origin(
            cx,
            RecordRef::named(
                "recurring_journal_entry",
                s.recurring_entry_id,
                Some(s.recurring_name.clone()),
            ),
            RAILS_TABLE_RECURRING_ENTRIES,
            s.recurring_entry_id,
        )
        .await?;
        let version_record = match s.rule_version_id {
            Some(rv_id) => Some(
                attach_rails_origin(
                    cx,
                    RecordRef::typed("recurring_rule_version", rv_id),
                    RAILS_TABLE_RULE_VERSIONS,
                    rv_id,
                )
                .await?,
            ),
            None => None,
        };

        let mut o = OriginRecord::new(se_ref, "posted_as");
        o.lifecycle_status = Some(if entry.status == EntryStatus::Reversed {
            "reversed".to_owned()
        } else {
            "active".to_owned()
        });
        o.scheduled_date = Some(s.scheduled_date);
        o.recurring_entry = Some(re_ref.clone());
        o.rule_version = s.version_number;
        origins.push(o);
        has_domain_origin = true;

        rules.push(RuleRecord {
            record: re_ref,
            relationship: "scheduled_by".to_owned(),
            version: s.version_number,
            version_record,
            definition_sha256: s.definition_sha256.clone(),
            snapshot: s.snapshot.clone(),
        });
    }

    if let Some(ref upload) = csv_upload {
        let upload_ref = attach_rails_origin(
            cx,
            RecordRef::named("csv_upload", upload.id, Some(upload.filename.clone())),
            RAILS_TABLE_CSV_UPLOADS,
            upload.id,
        )
        .await?;
        let mut o = OriginRecord::new(upload_ref, "imported_from");
        o.sha256 = Some(upload.sha256.clone());
        o.grouping_mode = Some(upload.grouping_mode.as_str().to_owned());
        origins.push(o);
        has_domain_origin = true;
    }

    for doc in &doc_origins {
        let doc_ref = RecordRef::named(doc.record_type, doc.id, doc.label.clone());
        origins.push(OriginRecord::new(doc_ref, doc.relationship));
        has_domain_origin = true;
    }

    for pl in &posting_links {
        let txn_ref = attach_rails_origin(
            cx,
            RecordRef::typed("bank_transaction", pl.imported_transaction_id),
            RAILS_TABLE_IMPORTED_TRANSACTIONS,
            pl.imported_transaction_id,
        )
        .await?;
        let mut o = OriginRecord::new(txn_ref, "bank_transaction_posting");
        o.lifecycle_status = Some(pl.lifecycle_status.as_str().to_owned());
        o.ended_at = pl.ended_at;
        o.end_reason = pl.end_reason.clone();
        o.rule_version = pl.rule_version;
        origins.push(o);
        has_domain_origin = true;
    }

    rules.extend(collect_categorization_rule_records(cx, &posting_links, &events).await?);

    for p in &proposals {
        let prop_ref = attach_rails_origin(
            cx,
            RecordRef::named("agent_proposal", p.id, p.title.clone()),
            RAILS_TABLE_AGENT_PROPOSALS,
            p.id,
        )
        .await?;
        let mut o = OriginRecord::new(prop_ref, "approved_from_proposal");
        o.proposal_kind = Some(p.kind.clone());
        o.rationale = Some(p.rationale.clone());
        o.proposed_by = p
            .proposed_by
            .map(|id| RecordRef::named("agent_key", id, p.proposed_by_name.clone()));
        o.reviewed_by = p
            .reviewed_by
            .map(|id| RecordRef::named("person", id, p.reviewed_by_name.clone()));
        o.reviewed_at = p.reviewed_at;
        o.executed_at = p.executed_at;
        origins.push(o);
        has_domain_origin = true;
    }

    if let Some(adjusts_id) = entry.adjusts_entry_id {
        let target_ref = attach_rails_origin(
            cx,
            RecordRef::typed("journal_entry", adjusts_id),
            RAILS_TABLE_JOURNAL_ENTRIES,
            adjusts_id,
        )
        .await?;
        let mut o = OriginRecord::new(target_ref, "adjustment_of");
        o.adjustment_reason = entry.adjustment_reason.clone();
        origins.push(o);
        has_domain_origin = true;
    }

    if let Some(orig_id) = entry.reversal_of_id {
        let orig_ref = attach_rails_origin(
            cx,
            RecordRef::typed("journal_entry", orig_id),
            RAILS_TABLE_JOURNAL_ENTRIES,
            orig_id,
        )
        .await?;
        let mut o = OriginRecord::new(orig_ref, "reversal_of");
        if is_self_void_reversal {
            o.void_reversal = Some(true);
        }
        origins.push(o);
        has_domain_origin = true;
    }

    if !has_domain_origin
        && let Some(dup_from_id) = events
            .iter()
            .find(|ev| ev.kind == "journal.duplicated")
            .and_then(|ev| parse_uuid_field(&ev.payload, "duplicated_from_id"))
    {
        let dup_ref = attach_rails_origin(
            cx,
            RecordRef::typed("journal_entry", dup_from_id),
            RAILS_TABLE_JOURNAL_ENTRIES,
            dup_from_id,
        )
        .await?;
        origins.push(OriginRecord::new(dup_ref, "duplicated_from"));
        has_domain_origin = true;
    }

    if !has_domain_origin && entry.source == EntrySource::Manual {
        origins.push(OriginRecord::new(
            RecordRef::singleton("manual_entry"),
            "entered_manually",
        ));
    }

    if let Some(ref m) = import_origin {
        let mut o = OriginRecord::new(
            RecordRef::rails_import(m.rails_table.clone(), m.rails_id),
            "imported_from_rails",
        );
        o.imported_at = Some(m.imported_at);
        origins.push(o);
    }

    // Assemble persisted authorizations.
    let mut authorizations: Vec<AuthorizationRecord> = Vec::new();
    let mut covered_proposal_ids: HashSet<Uuid> = HashSet::new();

    for d in &decisions {
        if let Some(sid) = d.record.subject_id {
            covered_proposal_ids.insert(sid);
        }
        if let Some(pid) = parse_uuid_field(&d.record.evidence, "proposal_id") {
            covered_proposal_ids.insert(pid);
        }

        let initiator = match (d.record.initiator_kind.as_str(), d.record.initiator_id) {
            ("person", Some(id)) => Some(RecordRef::named("person", id, d.initiator_name.clone())),
            ("agent", Some(id)) => Some(RecordRef::named("agent_key", id, d.initiator_name.clone())),
            ("system", _) => Some(RecordRef::singleton("system")),
            _ => None,
        };

        authorizations.push(AuthorizationRecord::MutationDecision {
            id: d.record.id,
            policy_name: d.record.policy_name.clone(),
            policy_version: d.record.policy_version,
            policy_id: format!("{}_V{}", d.record.policy_name, d.record.policy_version),
            action: d.record.action.clone(),
            outcome: d.record.outcome.clone(),
            reason: d.record.reason.clone(),
            source: d.record.source.clone(),
            initiator,
            evidence: d.record.evidence.clone(),
            created_at: d.record.created_at,
        });
    }

    for p in &proposals {
        if !covered_proposal_ids.contains(&p.id)
            && let Some(reviewer_id) = p.reviewed_by
        {
            let prop_ref = attach_rails_origin(
                cx,
                RecordRef::named("agent_proposal", p.id, p.title.clone()),
                RAILS_TABLE_AGENT_PROPOSALS,
                p.id,
            )
            .await?;
            authorizations.push(AuthorizationRecord::ProposalApproval {
                proposal: prop_ref,
                approved_by: RecordRef::named("person", reviewer_id, p.reviewed_by_name.clone()),
                reviewed_at: p.reviewed_at,
                executed_at: p.executed_at,
            });
        }
    }

    // Assemble persisted actors.
    let mut actors: Vec<RecordRef> = Vec::new();
    let mut seen_actors: HashSet<(String, Option<Uuid>, Option<String>)> = HashSet::new();

    if let Some(created_by) = entry.created_by {
        let name = store_lineage::get_person_display_name(&mut cx.tx, created_by).await?;
        push_unique_actor(
            &mut actors,
            &mut seen_actors,
            RecordRef::named("person", created_by, name),
        );
    }

    for v in &ob_versions {
        if let Some(cb) = v.created_by {
            push_unique_actor(
                &mut actors,
                &mut seen_actors,
                RecordRef::named("person", cb, v.created_by_name.clone()),
            );
        }
        if let Some(eb) = v.ended_by {
            push_unique_actor(
                &mut actors,
                &mut seen_actors,
                RecordRef::named("person", eb, v.ended_by_name.clone()),
            );
        }
    }

    if let Some(ref upload) = csv_upload
        && let Some(cb) = upload.created_by
    {
        let name = store_lineage::get_person_display_name(&mut cx.tx, cb).await?;
        push_unique_actor(&mut actors, &mut seen_actors, RecordRef::named("person", cb, name));
    }

    for p in &proposals {
        if let Some(agent_id) = p.proposed_by {
            push_unique_actor(
                &mut actors,
                &mut seen_actors,
                RecordRef::named("agent_key", agent_id, p.proposed_by_name.clone()),
            );
        }
        if let Some(reviewer_id) = p.reviewed_by {
            push_unique_actor(
                &mut actors,
                &mut seen_actors,
                RecordRef::named("person", reviewer_id, p.reviewed_by_name.clone()),
            );
        }
    }

    for pl in &posting_links {
        push_posting_actors(&mut actors, &mut seen_actors, pl);
    }

    for ev in &events {
        match (ev.actor_kind.as_str(), ev.actor_id) {
            ("person", Some(id)) => {
                push_unique_actor(
                    &mut actors,
                    &mut seen_actors,
                    RecordRef::named("person", id, ev.actor_name.clone()),
                );
            }
            ("agent", Some(id)) => {
                push_unique_actor(
                    &mut actors,
                    &mut seen_actors,
                    RecordRef::named("agent_key", id, ev.actor_name.clone()),
                );
            }
            ("system", None) if ev.command.is_some() => {
                push_unique_actor(
                    &mut actors,
                    &mut seen_actors,
                    RecordRef {
                        record_type: "system".to_owned(),
                        id: None,
                        name: ev.command.clone(),
                        rails_table: None,
                        rails_id: None,
                    },
                );
            }
            _ => {}
        }
    }

    // Build durable lifecycle link history.
    let mut links: Vec<LifecycleLink> = Vec::new();

    for v in &ob_versions {
        let rec_ref = attach_rails_origin(
            cx,
            RecordRef::typed("opening_balance_version", v.id),
            RAILS_TABLE_OPENING_BALANCE_VERSIONS,
            v.id,
        )
        .await?;
        links.push(LifecycleLink {
            relationship: "opening_boundary".to_owned(),
            record: rec_ref,
            lifecycle_status: v.lifecycle_status.as_str().to_owned(),
            version_number: Some(v.version_number),
            ended_at: v.ended_at,
            end_reason: v.end_reason.clone(),
        });
    }

    for s in &scheduled {
        let se_ref = attach_rails_origin(
            cx,
            RecordRef::typed("scheduled_entry", s.scheduled_entry_id),
            RAILS_TABLE_SCHEDULED_ENTRIES,
            s.scheduled_entry_id,
        )
        .await?;
        links.push(LifecycleLink {
            relationship: "scheduled_entry".to_owned(),
            record: se_ref,
            lifecycle_status: if entry.status == EntryStatus::Reversed {
                "reversed".to_owned()
            } else {
                "active".to_owned()
            },
            version_number: s.version_number,
            ended_at: reversed_by_summary.as_ref().and_then(|r| r.posted_at),
            end_reason: if entry.status == EntryStatus::Reversed {
                Some(if is_void_reversed {
                    "journal_entry_void_reversed".to_owned()
                } else {
                    "journal_entry_reversed".to_owned()
                })
            } else {
                None
            },
        });
    }

    if let Some(orig_id) = entry.reversal_of_id {
        let orig_ref = attach_rails_origin(
            cx,
            RecordRef::typed("journal_entry", orig_id),
            RAILS_TABLE_JOURNAL_ENTRIES,
            orig_id,
        )
        .await?;
        links.push(LifecycleLink {
            relationship: "reversal_of".to_owned(),
            record: orig_ref,
            lifecycle_status: "active".to_owned(),
            version_number: None,
            ended_at: None,
            end_reason: None,
        });
    }

    if let Some(rev_id) = entry.reversed_by_id {
        let rev_ref = attach_rails_origin(
            cx,
            RecordRef::typed("journal_entry", rev_id),
            RAILS_TABLE_JOURNAL_ENTRIES,
            rev_id,
        )
        .await?;
        links.push(LifecycleLink {
            relationship: "reversed_by".to_owned(),
            record: rev_ref,
            lifecycle_status: if is_void_reversed {
                "voided".to_owned()
            } else {
                "reversed".to_owned()
            },
            version_number: None,
            ended_at: reversed_by_summary.as_ref().and_then(|r| r.posted_at),
            end_reason: Some(if is_void_reversed {
                "journal_entry_void_reversed".to_owned()
            } else {
                "journal_entry_reversed".to_owned()
            }),
        });
    }

    if let Some(adjusts_id) = entry.adjusts_entry_id {
        let target_ref = attach_rails_origin(
            cx,
            RecordRef::typed("journal_entry", adjusts_id),
            RAILS_TABLE_JOURNAL_ENTRIES,
            adjusts_id,
        )
        .await?;
        links.push(LifecycleLink {
            relationship: "adjusts".to_owned(),
            record: target_ref,
            lifecycle_status: "active".to_owned(),
            version_number: None,
            ended_at: None,
            end_reason: None,
        });
    }

    for adj in &child_adjustments {
        let adj_ref = attach_rails_origin(
            cx,
            RecordRef::typed("journal_entry", adj.id),
            RAILS_TABLE_JOURNAL_ENTRIES,
            adj.id,
        )
        .await?;
        let status_str = match adj.status {
            EntryStatus::Draft => "draft",
            EntryStatus::Posted => "active",
            EntryStatus::Reversed => "reversed",
        };
        links.push(LifecycleLink {
            relationship: "adjusted_by".to_owned(),
            record: adj_ref,
            lifecycle_status: status_str.to_owned(),
            version_number: None,
            ended_at: None,
            end_reason: None,
        });
    }

    for doc in &doc_origins {
        links.push(LifecycleLink {
            relationship: doc.relationship.to_owned(),
            record: RecordRef::named(doc.record_type, doc.id, doc.label.clone()),
            lifecycle_status: if entry.status == EntryStatus::Reversed {
                "reversed".to_owned()
            } else {
                "active".to_owned()
            },
            version_number: None,
            ended_at: None,
            end_reason: None,
        });
    }

    for app in &doc_applications {
        links.push(LifecycleLink {
            relationship: app.application_type.to_owned(),
            record: RecordRef::typed(app.application_type, app.application_id),
            lifecycle_status: app.lifecycle_status.clone(),
            version_number: None,
            ended_at: None,
            end_reason: None,
        });
    }

    for pl in &posting_links {
        let txn_ref = attach_rails_origin(
            cx,
            RecordRef::typed("bank_transaction", pl.imported_transaction_id),
            RAILS_TABLE_IMPORTED_TRANSACTIONS,
            pl.imported_transaction_id,
        )
        .await?;
        links.push(LifecycleLink {
            relationship: "bank_transaction_posting".to_owned(),
            record: txn_ref,
            lifecycle_status: pl.lifecycle_status.as_str().to_owned(),
            version_number: pl.rule_version,
            ended_at: pl.ended_at,
            end_reason: pl.end_reason.clone(),
        });
    }

    let lifecycle = LineageLifecycle {
        status: domain_lineage::classify_lifecycle_state(entry.status, is_void_reversed),
        entry_status: Some(entry.status),
        transaction_status: None,
        posted_at: entry.posted_at,
        reversal_of_id: entry.reversal_of_id,
        reversed_by_id: entry.reversed_by_id,
        adjusts_entry_id: entry.adjusts_entry_id,
        links,
    };

    let policy_expected = events
        .iter()
        .any(|ev| domain_lineage::event_expects_authorization(&ev.kind, &ev.actor_kind))
        || !proposals.is_empty();

    let evidence = LineageEvidence {
        events: events
            .into_iter()
            .map(|ev| EvidenceEvent {
                id: ev.id,
                kind: ev.kind,
                command: ev.command,
                actor_kind: ev.actor_kind,
                actor_id: ev.actor_id,
                mutation_decision_id: ev.mutation_decision_id,
                created_at: ev.at,
                payload: ev.payload,
            })
            .collect(),
        posting_links: posting_links
            .iter()
            .map(serialize_posting_link)
            .collect::<Result<Vec<_>, _>>()?,
        cash_basis_applications: doc_applications
            .into_iter()
            .map(|app| CashBasisApplicationEvidence {
                application_type: app.application_type.to_owned(),
                application_id: app.application_id,
                parent: RecordRef::typed(app.parent_type, app.parent_id),
                applied_amount: app.applied_amount,
                source_total: app.source_total,
                cash_date: app.cash_date,
                lifecycle_status: app.lifecycle_status,
            })
            .collect(),
    };

    let (subject, accounting) = match line_override {
        Some((line_ref, acc)) => (line_ref, Some(acc)),
        None => (entry_subject, None),
    };

    Ok(domain_lineage::build_resolution(
        subject,
        lifecycle,
        accounting,
        entry.source,
        entry.entry_type,
        entry.reversal_of_id.is_some(),
        policy_expected,
        origins,
        authorizations,
        actors,
        rules,
        evidence,
    ))
}

/// Finds the company's opening-equity offset account, if one exists.
///
/// Single ledger-core entry point so features (opening balances, loan
/// activation, etc.) never look up an account by the literal name
/// `"Opening Equity"`.
pub(crate) async fn find_opening_equity_account(cx: &mut Cx<'_>) -> Result<Option<Account>, CommandError> {
    Ok(opening_balances::find_opening_equity_account(&mut cx.tx).await?)
}

/// Returns `existing` (requiring it to be active) or auto-creates the
/// company's opening-equity offset account and emits `account.created`.
pub(crate) async fn ensure_opening_equity_account(
    cx: &mut Cx<'_>,
    existing: Option<Account>,
) -> Result<Account, CommandError> {
    if let Some(acct) = existing {
        if !acct.active {
            return Err(CommandError::refused(
                "account_inactive",
                format!(
                    "account {} ({}) is inactive and cannot receive opening balance offset",
                    acct.number, acct.name
                ),
            ));
        }
        return Ok(acct);
    }

    let used_numbers = accounts::list_numbers(&mut cx.tx).await?;
    let number = account::next_available_number(AccountType::Equity, used_numbers.iter().map(String::as_str))
        .map_err(|e| CommandError::refused(e.code(), e.to_string()))?;

    let created = accounts::create(
        &mut cx.tx,
        cx.company_id,
        NewAccount {
            number: &number,
            name: OPENING_EQUITY_ACCOUNT_NAME,
            account_type: AccountType::Equity,
            sub_type: Some(AccountSubType::OwnersEquity),
            normal_balance: NormalBalance::Credit,
            cash_flow_category: None,
            is_1099_reportable: false,
            parent_id: None,
            counterparty_company_id: None,
            faces_owner: false,
        },
        cx.now,
    )
    .await
    .map_err(|e| match e {
        AccountWriteError::DuplicateNumber => {
            CommandError::refused("duplicate_account_number", "account number already exists")
        }
        AccountWriteError::DuplicateAccountsPayable => CommandError::refused(
            "duplicate_accounts_payable",
            "company already has an accounts_payable account",
        ),
        AccountWriteError::Db(err) => CommandError::Internal(err),
    })?;

    cx.emit(
        "account.created",
        Some(created.id),
        json!({
            "account_id": created.id,
            "number": created.number,
            "name": created.name,
            "account_type": created.account_type,
            "sub_type": created.sub_type,
            "auto_created": true,
        }),
    )
    .await?;

    Ok(created)
}

/// Resolves the company's active opening-equity offset account, creating it if
/// missing. Single ledger-core resolver shared across opening balances and
/// feature opening entries (such as existing-loan activation).
pub(crate) async fn resolve_opening_equity_account(cx: &mut Cx<'_>) -> Result<Account, CommandError> {
    let existing = find_opening_equity_account(cx).await?;
    ensure_opening_equity_account(cx, existing).await
}

fn push_posting_actors(
    actors: &mut Vec<RecordRef>,
    seen: &mut HashSet<(String, Option<Uuid>, Option<String>)>,
    pl: &TransactionPosting,
) {
    match (pl.created_by_kind, pl.created_by_id) {
        (Some(ActorKind::Person), Some(id)) => {
            push_unique_actor(actors, seen, RecordRef::named("person", id, pl.created_by_name.clone()));
        }
        (Some(ActorKind::Agent), Some(id)) => {
            push_unique_actor(
                actors,
                seen,
                RecordRef::named("agent_key", id, pl.created_by_name.clone()),
            );
        }
        (Some(ActorKind::System), _) => {
            push_unique_actor(actors, seen, RecordRef::singleton("system"));
        }
        _ => {}
    }
    match (pl.ended_by_kind, pl.ended_by_id) {
        (Some(ActorKind::Person), Some(id)) => {
            push_unique_actor(actors, seen, RecordRef::named("person", id, pl.ended_by_name.clone()));
        }
        (Some(ActorKind::Agent), Some(id)) => {
            push_unique_actor(
                actors,
                seen,
                RecordRef::named("agent_key", id, pl.ended_by_name.clone()),
            );
        }
        (Some(ActorKind::System), _) => {
            push_unique_actor(actors, seen, RecordRef::singleton("system"));
        }
        _ => {}
    }
}

fn serialize_posting_link(pl: &TransactionPosting) -> Result<Value, CommandError> {
    serde_json::to_value(pl).map_err(|e| CommandError::Internal(e.into()))
}

async fn resolve_bank_transaction(cx: &mut Cx<'_>, txn_id: Uuid) -> Result<LineageResolution, CommandError> {
    let txn = bank_transactions::get(&mut cx.tx, txn_id)
        .await?
        .ok_or(CommandError::NotFound("bank_transaction"))?;

    let import_origin =
        store_lineage::lookup_import_origin(&mut cx.tx, RAILS_TABLE_IMPORTED_TRANSACTIONS, txn.id).await?;
    let rails_txn_id = import_origin.as_ref().map(|m| m.rails_id);

    let mut subject = RecordRef::typed("bank_transaction", txn.id);
    if let Some(ref m) = import_origin {
        subject = subject.with_rails_origin(m.rails_table.clone(), m.rails_id);
    }

    let postings = bank_transactions::list_postings_for_transaction(&mut cx.tx, txn.id).await?;
    let events = store_lineage::events_for_bank_transaction(&mut cx.tx, txn.id, rails_txn_id).await?;

    let mut decision_id_set: HashSet<Uuid> = HashSet::new();
    for ev in &events {
        if let Some(did) = ev.mutation_decision_id {
            decision_id_set.insert(did);
        }
        if let Some(did) = parse_uuid_field(&ev.payload, "mutation_decision_id") {
            decision_id_set.insert(did);
        }
    }
    for pl in &postings {
        if let Some(did) = pl.mutation_decision_id {
            decision_id_set.insert(did);
        }
    }
    let decision_ids: Vec<Uuid> = decision_id_set.into_iter().collect();
    let decisions = store_lineage::mutation_decisions_for(&mut cx.tx, &decision_ids, &[txn.id]).await?;

    let mut origins = vec![OriginRecord::new(
        RecordRef::named("feed_account", txn.feed_account_id, Some(txn.feed_account_name.clone())),
        "imported_from_feed",
    )];
    if let Some(ref m) = import_origin {
        let mut o = OriginRecord::new(
            RecordRef::rails_import(m.rails_table.clone(), m.rails_id),
            "imported_from_rails",
        );
        o.imported_at = Some(m.imported_at);
        origins.push(o);
    }

    let mut authorizations = Vec::new();
    for d in &decisions {
        let initiator = match (d.record.initiator_kind.as_str(), d.record.initiator_id) {
            ("person", Some(id)) => Some(RecordRef::named("person", id, d.initiator_name.clone())),
            ("agent", Some(id)) => Some(RecordRef::named("agent_key", id, d.initiator_name.clone())),
            ("system", _) => Some(RecordRef::singleton("system")),
            _ => None,
        };
        authorizations.push(AuthorizationRecord::MutationDecision {
            id: d.record.id,
            policy_name: d.record.policy_name.clone(),
            policy_version: d.record.policy_version,
            policy_id: format!("{}_V{}", d.record.policy_name, d.record.policy_version),
            action: d.record.action.clone(),
            outcome: d.record.outcome.clone(),
            reason: d.record.reason.clone(),
            source: d.record.source.clone(),
            initiator,
            evidence: d.record.evidence.clone(),
            created_at: d.record.created_at,
        });
    }

    let mut actors = Vec::new();
    let mut seen_actors = HashSet::new();
    for pl in &postings {
        push_posting_actors(&mut actors, &mut seen_actors, pl);
    }
    for ev in &events {
        match (ev.actor_kind.as_str(), ev.actor_id) {
            ("person", Some(id)) => {
                push_unique_actor(
                    &mut actors,
                    &mut seen_actors,
                    RecordRef::named("person", id, ev.actor_name.clone()),
                );
            }
            ("agent", Some(id)) => {
                push_unique_actor(
                    &mut actors,
                    &mut seen_actors,
                    RecordRef::named("agent_key", id, ev.actor_name.clone()),
                );
            }
            ("system", None) if ev.command.is_some() => {
                push_unique_actor(
                    &mut actors,
                    &mut seen_actors,
                    RecordRef {
                        record_type: "system".to_owned(),
                        id: None,
                        name: ev.command.clone(),
                        rails_table: None,
                        rails_id: None,
                    },
                );
            }
            _ => {}
        }
    }

    let mut links = Vec::new();
    for pl in &postings {
        let je_ref = attach_rails_origin(
            cx,
            RecordRef::typed("journal_entry", pl.journal_entry_id),
            RAILS_TABLE_JOURNAL_ENTRIES,
            pl.journal_entry_id,
        )
        .await?;
        links.push(LifecycleLink {
            relationship: "journal_entry_posting".to_owned(),
            record: je_ref,
            lifecycle_status: pl.lifecycle_status.as_str().to_owned(),
            version_number: pl.rule_version,
            ended_at: pl.ended_at,
            end_reason: pl.end_reason.clone(),
        });
    }

    let lifecycle_state = match txn.status {
        TransactionStatus::Pending => LifecycleState::Pending,
        TransactionStatus::Ignored => LifecycleState::Ignored,
        TransactionStatus::Categorized | TransactionStatus::Matched | TransactionStatus::Resolved => {
            LifecycleState::Active
        }
    };

    let lifecycle = LineageLifecycle {
        status: lifecycle_state,
        entry_status: None,
        transaction_status: Some(txn.status),
        posted_at: None,
        reversal_of_id: None,
        reversed_by_id: None,
        adjusts_entry_id: None,
        links,
    };

    let policy_expected = events
        .iter()
        .any(|ev| domain_lineage::event_expects_authorization(&ev.kind, &ev.actor_kind))
        || postings
            .iter()
            .any(|pl| pl.created_by_kind == Some(ActorKind::Agent) || pl.ended_by_kind == Some(ActorKind::Agent));

    let rules = collect_categorization_rule_records(cx, &postings, &events).await?;

    let evidence = LineageEvidence {
        events: events
            .into_iter()
            .map(|ev| EvidenceEvent {
                id: ev.id,
                kind: ev.kind,
                command: ev.command,
                actor_kind: ev.actor_kind,
                actor_id: ev.actor_id,
                mutation_decision_id: ev.mutation_decision_id,
                created_at: ev.at,
                payload: ev.payload,
            })
            .collect(),
        posting_links: postings
            .iter()
            .map(serialize_posting_link)
            .collect::<Result<Vec<_>, _>>()?,
        cash_basis_applications: Vec::new(),
    };

    Ok(domain_lineage::build_resolution(
        subject,
        lifecycle,
        None,
        EntrySource::Import,
        EntryType::Standard,
        false,
        policy_expected,
        origins,
        authorizations,
        actors,
        rules,
        evidence,
    ))
}

async fn collect_categorization_rule_records(
    cx: &mut Cx<'_>,
    posting_links: &[TransactionPosting],
    events: &[visibooks_store::events::Event],
) -> Result<Vec<RuleRecord>, CommandError> {
    let mut out = Vec::new();
    let mut seen: HashSet<(Uuid, &'static str)> = HashSet::new();

    for pl in posting_links {
        if let Some(rv_id) = pl.rule_version_id
            && seen.insert((rv_id, "categorized_by_rule"))
            && let Some(rv) = rules::get_version_with_rule(&mut cx.tx, rv_id).await?
        {
            let rule_ref = attach_rails_origin(
                cx,
                RecordRef::named("categorization_rule", rv.rule_id, Some(rv.rule_name)),
                RAILS_TABLE_CATEGORIZATION_RULES,
                rv.rule_id,
            )
            .await?;
            let version_ref = attach_rails_origin(
                cx,
                RecordRef::typed("rule_version", rv.version_id),
                RAILS_TABLE_RULE_VERSIONS,
                rv.version_id,
            )
            .await?;
            out.push(RuleRecord {
                record: rule_ref,
                relationship: "categorized_by_rule".to_owned(),
                version: Some(rv.version_number),
                version_record: Some(version_ref),
                definition_sha256: Some(rv.definition_sha256),
                snapshot: Some(rv.snapshot),
            });
        }
    }

    for ev in events {
        if ev.kind == "bank_transaction.ignored"
            && let Some(rv_id) = parse_uuid_field(&ev.payload, "rule_version_id")
            && seen.insert((rv_id, "ignored_by_rule"))
            && let Some(rv) = rules::get_version_with_rule(&mut cx.tx, rv_id).await?
        {
            let rule_ref = attach_rails_origin(
                cx,
                RecordRef::named("categorization_rule", rv.rule_id, Some(rv.rule_name)),
                RAILS_TABLE_CATEGORIZATION_RULES,
                rv.rule_id,
            )
            .await?;
            let version_ref = attach_rails_origin(
                cx,
                RecordRef::typed("rule_version", rv.version_id),
                RAILS_TABLE_RULE_VERSIONS,
                rv.version_id,
            )
            .await?;
            out.push(RuleRecord {
                record: rule_ref,
                relationship: "ignored_by_rule".to_owned(),
                version: Some(rv.version_number),
                version_record: Some(version_ref),
                definition_sha256: Some(rv.definition_sha256),
                snapshot: Some(rv.snapshot),
            });
        }
    }

    Ok(out)
}
