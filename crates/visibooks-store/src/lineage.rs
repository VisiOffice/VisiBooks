//! Read-only storage queries for the accounting lineage resolver.
//!
//! Every query runs inside a company-scoped transaction from [`crate::Store::begin`],
//! where forced row-level security isolates every company table.

use chrono::{DateTime, NaiveDate, Utc};
use serde_json::{Value, json};
use sqlx::Row;
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::ledger::{EntryStatus, Side};
use visibooks_domain::opening_balance::{OpeningBalanceSource, VersionLifecycleStatus};
use visibooks_domain::proposal::ProposalStatus;
use visibooks_domain::recurring::{RecurringStatus, ScheduledStatus};

use crate::Tx;
use crate::events::{Event, event_from_row};
use crate::journal::JournalLineRow;
use crate::mutation_decisions::MutationDecisionRecord;
use crate::opening_balances::OpeningBalanceVersionRow;
use crate::proposals::AgentProposalRow;

/// Rails table names recorded in `import_id_map` by `visibooks-import-rails`.
pub const RAILS_TABLE_JOURNAL_ENTRIES: &str = "books_journal_entries";
pub const RAILS_TABLE_JOURNAL_LINES: &str = "books_journal_lines";
pub const RAILS_TABLE_ACCOUNTS: &str = "books_accounts";
pub const RAILS_TABLE_CSV_UPLOADS: &str = "books_csv_uploads";
pub const RAILS_TABLE_OPENING_BALANCE_VERSIONS: &str = "books_opening_balance_versions";
pub const RAILS_TABLE_RECURRING_ENTRIES: &str = "books_recurring_journal_entries";
pub const RAILS_TABLE_RULE_VERSIONS: &str = "books_rule_versions";
pub const RAILS_TABLE_SCHEDULED_ENTRIES: &str = "books_scheduled_entries";
pub const RAILS_TABLE_AGENT_PROPOSALS: &str = "books_agent_proposals";
pub const RAILS_TABLE_IMPORTED_TRANSACTIONS: &str = "books_imported_transactions";
pub const RAILS_TABLE_TRANSACTION_POSTINGS: &str = "books_transaction_postings";
pub const RAILS_TABLE_CATEGORIZATION_RULES: &str = "books_categorization_rules";

/// Reverse lookup result from `import_id_map` for a VisiBooks UUID.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportOrigin {
    pub rails_table: String,
    pub rails_id: i64,
    pub new_id: Uuid,
    pub imported_at: DateTime<Utc>,
}

/// Persisted scheduled-entry + recurring-rule + optional rule-version join for
/// one posted journal entry.
#[derive(Debug, Clone)]
pub struct ScheduledLineageRow {
    pub scheduled_entry_id: Uuid,
    pub scheduled_date: NaiveDate,
    pub scheduled_status: ScheduledStatus,
    pub scheduled_created_at: DateTime<Utc>,
    pub recurring_entry_id: Uuid,
    pub recurring_name: String,
    pub recurring_status: RecurringStatus,
    pub rule_version_id: Option<Uuid>,
    pub version_number: Option<i32>,
    pub definition_sha256: Option<String>,
    pub snapshot: Option<Value>,
}

/// A `mutation_decisions` row hydrated with the initiator's display name.
#[derive(Debug, Clone)]
pub struct MutationDecisionWithInitiator {
    pub record: MutationDecisionRecord,
    pub initiator_name: Option<String>,
}

/// Compact summary of a related journal entry (reversing entry or child
/// adjustment) for lifecycle link history.
#[derive(Debug, Clone)]
pub struct LinkedEntrySummary {
    pub id: Uuid,
    pub entry_date: NaiveDate,
    pub status: EntryStatus,
    pub posted_at: Option<DateTime<Utc>>,
    pub adjustment_reason: Option<String>,
    pub created_at: DateTime<Utc>,
}

fn display_name(name: Option<String>, email: Option<String>) -> Option<String> {
    name.filter(|s| !s.trim().is_empty())
        .or_else(|| email.filter(|s| !s.trim().is_empty()))
}

/// Fetches a single journal line with its account summary within the current
/// company scope.
pub async fn get_journal_line(tx: &mut Tx, line_id: Uuid) -> anyhow::Result<Option<JournalLineRow>> {
    let row = sqlx::query(
        "SELECT jl.id, jl.journal_entry_id, jl.account_id,
                a.number AS account_number, a.name AS account_name,
                jl.side, jl.amount_cents, jl.memo, jl.contact_id, jl.position,
                jl.created_at, jl.updated_at
         FROM journal_lines jl
         JOIN accounts a ON a.id = jl.account_id
         WHERE jl.id = $1",
    )
    .bind(line_id)
    .fetch_optional(&mut **tx)
    .await?;

    row.as_ref()
        .map(|r| {
            let raw_side: &str = r.get("side");
            let side =
                Side::parse(raw_side).ok_or_else(|| anyhow::anyhow!("invalid journal_lines.side in db: {raw_side}"))?;
            Ok(JournalLineRow {
                id: r.get("id"),
                journal_entry_id: r.get("journal_entry_id"),
                account_id: r.get("account_id"),
                account_number: r.get("account_number"),
                account_name: r.get("account_name"),
                side,
                amount: Cents(r.get("amount_cents")),
                memo: r.get("memo"),
                contact_id: r.get("contact_id"),
                position: r.get("position"),
                created_at: r.get("created_at"),
                updated_at: r.get("updated_at"),
            })
        })
        .transpose()
}

/// Looks up the legacy Rails `(rails_table, rails_id)` for a VisiBooks UUID in
/// `import_id_map`, if this record was imported from Rails.
pub async fn lookup_import_origin(
    tx: &mut Tx,
    rails_table: &str,
    new_id: Uuid,
) -> anyhow::Result<Option<ImportOrigin>> {
    let row = sqlx::query(
        "SELECT rails_table, rails_id, new_id, imported_at
         FROM import_id_map
         WHERE rails_table = $1 AND new_id = $2
         ORDER BY imported_at ASC, rails_id ASC
         LIMIT 1",
    )
    .bind(rails_table)
    .bind(new_id)
    .fetch_optional(&mut **tx)
    .await?;

    Ok(row.map(|r| ImportOrigin {
        rails_table: r.get("rails_table"),
        rails_id: r.get("rails_id"),
        new_id: r.get("new_id"),
        imported_at: r.get("imported_at"),
    }))
}

/// Returns all events referencing `entry_id` (by `entity_id`, UUID payload
/// links, or legacy Rails integer ID when imported), ordered chronologically.
pub async fn events_for_journal_entry(
    tx: &mut Tx,
    entry_id: Uuid,
    rails_entry_id: Option<i64>,
) -> anyhow::Result<Vec<Event>> {
    let id_str = entry_id.to_string();
    let id_arr = json!([id_str]);
    let rails_str = rails_entry_id.map(|id| id.to_string());
    let rails_num_arr = rails_entry_id.map(|id| json!([id]));
    let rails_str_arr = rails_str.as_ref().map(|s| json!([s]));

    let rows = sqlx::query(
        "SELECT e.id, e.kind, e.entity_id, e.actor_kind, e.actor_id,
                COALESCE(NULLIF(btrim(p.name), ''), NULLIF(btrim(p.email), ''), ak.name) AS actor_name,
                p.email AS actor_email,
                e.command, e.mutation_decision_id, e.payload, e.created_at
         FROM events e
         LEFT JOIN people p ON e.actor_kind = 'person' AND p.id = e.actor_id
         LEFT JOIN agent_keys ak ON e.actor_kind = 'agent' AND ak.id = e.actor_id
         WHERE e.entity_id = $1
            OR e.payload->>'journal_entry_id' = $2
            OR e.payload->>'reversal_id' = $2
            OR e.payload->>'reversed_entry_id' = $2
            OR e.payload->>'reversal_entry_id' = $2
            OR e.payload->>'reversed_opening_entry_id' = $2
            OR e.payload->'journal_entry_ids' @> $3
            OR (
                $4::text IS NOT NULL AND (
                    e.payload->>'journal_entry_id' = $4
                    OR e.payload->>'reversal_id' = $4
                    OR e.payload->>'reversed_entry_id' = $4
                    OR e.payload->>'reversal_entry_id' = $4
                    OR e.payload->>'reversed_opening_entry_id' = $4
                    OR e.payload->'journal_entry_ids' @> $5
                    OR e.payload->'journal_entry_ids' @> $6
                )
            )
         ORDER BY e.created_at ASC, e.id ASC",
    )
    .bind(entry_id)
    .bind(&id_str)
    .bind(&id_arr)
    .bind(&rails_str)
    .bind(&rails_num_arr)
    .bind(&rails_str_arr)
    .fetch_all(&mut **tx)
    .await?;

    Ok(rows.iter().map(event_from_row).collect())
}

/// Returns all events referencing `bank_transaction_id` (by `entity_id`, UUID
/// payload links, or legacy Rails integer ID when imported), ordered
/// chronologically.
pub async fn events_for_bank_transaction(
    tx: &mut Tx,
    txn_id: Uuid,
    rails_txn_id: Option<i64>,
) -> anyhow::Result<Vec<Event>> {
    let id_str = txn_id.to_string();
    let rails_str = rails_txn_id.map(|id| id.to_string());

    let rows = sqlx::query(
        "SELECT e.id, e.kind, e.entity_id, e.actor_kind, e.actor_id,
                COALESCE(NULLIF(btrim(p.name), ''), NULLIF(btrim(p.email), ''), ak.name) AS actor_name,
                p.email AS actor_email,
                e.command, e.mutation_decision_id, e.payload, e.created_at
         FROM events e
         LEFT JOIN people p ON e.actor_kind = 'person' AND p.id = e.actor_id
         LEFT JOIN agent_keys ak ON e.actor_kind = 'agent' AND ak.id = e.actor_id
         WHERE e.entity_id = $1
            OR e.payload->>'bank_transaction_id' = $2
            OR e.payload->>'imported_transaction_id' = $2
            OR e.payload->>'transaction_id' = $2
            OR (
                $3::text IS NOT NULL AND (
                    e.payload->>'bank_transaction_id' = $3
                    OR e.payload->>'imported_transaction_id' = $3
                    OR e.payload->>'transaction_id' = $3
                )
            )
         ORDER BY e.created_at ASC, e.id ASC",
    )
    .bind(txn_id)
    .bind(&id_str)
    .bind(&rails_str)
    .fetch_all(&mut **tx)
    .await?;

    Ok(rows.iter().map(event_from_row).collect())
}

/// Returns all `opening_balance_versions` pointing to `entry_id`, ordered by
/// `version_number ASC`.
pub async fn opening_balance_versions_for_entry(
    tx: &mut Tx,
    entry_id: Uuid,
) -> anyhow::Result<Vec<OpeningBalanceVersionRow>> {
    let rows = sqlx::query(
        "SELECT v.id,
                v.version_number,
                v.ledger_start_date,
                v.journal_entry_reference_id,
                v.source,
                v.lifecycle_status,
                v.created_by,
                cp.name AS created_by_name,
                cp.email AS created_by_email,
                v.ended_by,
                ep.name AS ended_by_name,
                ep.email AS ended_by_email,
                v.ended_at,
                v.end_reason,
                v.supersedes_id,
                v.snapshot,
                v.evidence,
                v.created_at
         FROM opening_balance_versions v
         LEFT JOIN people cp ON cp.id = v.created_by
         LEFT JOIN people ep ON ep.id = v.ended_by
         WHERE v.journal_entry_reference_id = $1
         ORDER BY v.version_number ASC, v.id ASC",
    )
    .bind(entry_id)
    .fetch_all(&mut **tx)
    .await?;

    rows.iter()
        .map(|r| {
            let raw_source: &str = r.get("source");
            let source = OpeningBalanceSource::parse(raw_source)
                .ok_or_else(|| anyhow::anyhow!("invalid opening_balance_versions.source in db: {raw_source:?}"))?;
            let raw_status: &str = r.get("lifecycle_status");
            let lifecycle_status = VersionLifecycleStatus::parse(raw_status).ok_or_else(|| {
                anyhow::anyhow!("invalid opening_balance_versions.lifecycle_status in db: {raw_status:?}")
            })?;
            Ok(OpeningBalanceVersionRow {
                id: r.get("id"),
                version_number: r.get("version_number"),
                ledger_start_date: r.get("ledger_start_date"),
                journal_entry_reference_id: r.get("journal_entry_reference_id"),
                source,
                lifecycle_status,
                created_by: r.get("created_by"),
                created_by_name: display_name(r.get("created_by_name"), r.get("created_by_email")),
                ended_by: r.get("ended_by"),
                ended_by_name: display_name(r.get("ended_by_name"), r.get("ended_by_email")),
                ended_at: r.get("ended_at"),
                end_reason: r.get("end_reason"),
                supersedes_id: r.get("supersedes_id"),
                snapshot: r.get("snapshot"),
                evidence: r.get("evidence"),
                created_at: r.get("created_at"),
            })
        })
        .collect()
}

/// Returns scheduled entries linked to `entry_id` together with their
/// recurring template and optional immutable rule version.
pub async fn scheduled_entries_for_journal_entry(
    tx: &mut Tx,
    entry_id: Uuid,
) -> anyhow::Result<Vec<ScheduledLineageRow>> {
    let rows = sqlx::query(
        "SELECT se.id AS scheduled_entry_id,
                se.scheduled_date,
                se.status AS scheduled_status,
                se.created_at AS scheduled_created_at,
                re.id AS recurring_entry_id,
                re.name AS recurring_name,
                re.status AS recurring_status,
                rv.id AS rule_version_id,
                rv.version_number,
                rv.definition_sha256,
                rv.snapshot
         FROM scheduled_entries se
         JOIN recurring_journal_entries re ON re.id = se.recurring_entry_id
         LEFT JOIN recurring_rule_versions rv ON rv.id = se.rule_version_id
         WHERE se.journal_entry_id = $1
         ORDER BY se.created_at ASC, se.id ASC",
    )
    .bind(entry_id)
    .fetch_all(&mut **tx)
    .await?;

    rows.iter()
        .map(|r| {
            let raw_se_status: &str = r.get("scheduled_status");
            let scheduled_status = ScheduledStatus::parse(raw_se_status)
                .ok_or_else(|| anyhow::anyhow!("invalid scheduled_entries.status in db: {raw_se_status:?}"))?;
            let raw_re_status: &str = r.get("recurring_status");
            let recurring_status = RecurringStatus::parse(raw_re_status)
                .ok_or_else(|| anyhow::anyhow!("invalid recurring_journal_entries.status in db: {raw_re_status:?}"))?;
            Ok(ScheduledLineageRow {
                scheduled_entry_id: r.get("scheduled_entry_id"),
                scheduled_date: r.get("scheduled_date"),
                scheduled_status,
                scheduled_created_at: r.get("scheduled_created_at"),
                recurring_entry_id: r.get("recurring_entry_id"),
                recurring_name: r.get("recurring_name"),
                recurring_status,
                rule_version_id: r.get("rule_version_id"),
                version_number: r.get("version_number"),
                definition_sha256: r.get("definition_sha256"),
                snapshot: r.get("snapshot"),
            })
        })
        .collect()
}

/// Returns approved `agent_proposals` whose persisted `result` references
/// `entry_id` (or its legacy Rails integer ID).
pub async fn proposals_for_journal_entry(
    tx: &mut Tx,
    entry_id: Uuid,
    rails_entry_id: Option<i64>,
) -> anyhow::Result<Vec<AgentProposalRow>> {
    let id_str = entry_id.to_string();
    let rails_str = rails_entry_id.map(|id| id.to_string());

    let rows = sqlx::query(
        "SELECT p.id, p.company_id, p.kind, p.title, p.rationale, p.payload, p.preview,
                p.status, p.result, p.proposed_by, ak.name AS proposed_by_name,
                p.reviewed_by,
                COALESCE(NULLIF(btrim(rp.name), ''), NULLIF(btrim(rp.email), '')) AS reviewed_by_name,
                p.reviewed_at, p.executed_at, p.created_at, p.updated_at
         FROM agent_proposals p
         LEFT JOIN agent_keys ak ON ak.id = p.proposed_by
         LEFT JOIN people rp ON rp.id = p.reviewed_by
         WHERE p.status = 'approved'
           AND (
               p.result->>'journal_entry_id' = $1
               OR ($2::text IS NOT NULL AND p.result->>'journal_entry_id' = $2)
           )
         ORDER BY p.created_at ASC, p.id ASC",
    )
    .bind(&id_str)
    .bind(&rails_str)
    .fetch_all(&mut **tx)
    .await?;

    rows.iter()
        .map(|r| {
            let raw_status: &str = r.get("status");
            let status = ProposalStatus::parse(raw_status)
                .ok_or_else(|| anyhow::anyhow!("invalid agent_proposals.status in db: {raw_status:?}"))?;
            Ok(AgentProposalRow {
                id: r.get("id"),
                company_id: r.get("company_id"),
                kind: r.get("kind"),
                title: r.get("title"),
                rationale: r.get("rationale"),
                payload: r.get("payload"),
                preview: r.get("preview"),
                status,
                result: r.get("result"),
                proposed_by: r.get("proposed_by"),
                proposed_by_name: r.get("proposed_by_name"),
                reviewed_by: r.get("reviewed_by"),
                reviewed_by_name: r.get("reviewed_by_name"),
                reviewed_at: r.get("reviewed_at"),
                executed_at: r.get("executed_at"),
                created_at: r.get("created_at"),
                updated_at: r.get("updated_at"),
            })
        })
        .collect()
}

/// Fetches immutable `mutation_decisions` matching any of `decision_ids` or
/// `subject_ids`, ordered chronologically.
pub async fn mutation_decisions_for(
    tx: &mut Tx,
    decision_ids: &[Uuid],
    subject_ids: &[Uuid],
) -> anyhow::Result<Vec<MutationDecisionWithInitiator>> {
    if decision_ids.is_empty() && subject_ids.is_empty() {
        return Ok(Vec::new());
    }

    let rows = sqlx::query(
        "SELECT md.id, md.company_id, md.policy_name, md.policy_version, md.action, md.outcome,
                md.reason, md.source, md.evidence, md.initiator_kind, md.initiator_id, md.subject_id,
                md.created_at,
                COALESCE(NULLIF(btrim(p.name), ''), NULLIF(btrim(p.email), ''), ak.name) AS initiator_name
         FROM mutation_decisions md
         LEFT JOIN people p ON md.initiator_kind = 'person' AND p.id = md.initiator_id
         LEFT JOIN agent_keys ak ON md.initiator_kind = 'agent' AND ak.id = md.initiator_id
         WHERE md.id = ANY($1) OR md.subject_id = ANY($2)
         ORDER BY md.created_at ASC, md.id ASC",
    )
    .bind(decision_ids)
    .bind(subject_ids)
    .fetch_all(&mut **tx)
    .await?;

    Ok(rows
        .iter()
        .map(|r| MutationDecisionWithInitiator {
            record: MutationDecisionRecord {
                id: r.get("id"),
                company_id: r.get("company_id"),
                policy_name: r.get("policy_name"),
                policy_version: r.get("policy_version"),
                action: r.get("action"),
                outcome: r.get("outcome"),
                reason: r.get("reason"),
                source: r.get("source"),
                evidence: r.get("evidence"),
                initiator_kind: r.get("initiator_kind"),
                initiator_id: r.get("initiator_id"),
                subject_id: r.get("subject_id"),
                created_at: r.get("created_at"),
            },
            initiator_name: r.get("initiator_name"),
        })
        .collect())
}

/// Returns a compact summary of a related journal entry (e.g. reversal or
/// adjusted source entry).
pub async fn get_entry_summary(tx: &mut Tx, entry_id: Uuid) -> anyhow::Result<Option<LinkedEntrySummary>> {
    let row = sqlx::query(
        "SELECT id, entry_date, status, posted_at, adjustment_reason, created_at
         FROM journal_entries
         WHERE id = $1",
    )
    .bind(entry_id)
    .fetch_optional(&mut **tx)
    .await?;

    row.as_ref().map(linked_summary_from_row).transpose()
}

/// Returns all linked adjustment entries that adjust `entry_id`, ordered
/// chronologically.
pub async fn adjustments_for_entry(tx: &mut Tx, entry_id: Uuid) -> anyhow::Result<Vec<LinkedEntrySummary>> {
    let rows = sqlx::query(
        "SELECT id, entry_date, status, posted_at, adjustment_reason, created_at
         FROM journal_entries
         WHERE adjusts_entry_id = $1
         ORDER BY created_at ASC, id ASC",
    )
    .bind(entry_id)
    .fetch_all(&mut **tx)
    .await?;

    rows.iter().map(linked_summary_from_row).collect()
}

fn linked_summary_from_row(r: &sqlx::postgres::PgRow) -> anyhow::Result<LinkedEntrySummary> {
    let raw_status: &str = r.get("status");
    let status = EntryStatus::parse(raw_status)
        .ok_or_else(|| anyhow::anyhow!("invalid journal_entries.status in db: {raw_status:?}"))?;
    Ok(LinkedEntrySummary {
        id: r.get("id"),
        entry_date: r.get("entry_date"),
        status,
        posted_at: r.get("posted_at"),
        adjustment_reason: r.get("adjustment_reason"),
        created_at: r.get("created_at"),
    })
}

/// Returns the display name (name or email fallback) for a person id.
pub async fn get_person_display_name(tx: &mut Tx, person_id: Uuid) -> anyhow::Result<Option<String>> {
    let row = sqlx::query("SELECT name, email FROM people WHERE id = $1")
        .bind(person_id)
        .fetch_optional(&mut **tx)
        .await?;
    Ok(row.and_then(|r| display_name(r.get("name"), r.get("email"))))
}

// ── Document & cash-basis application lineage (issue #39) ─────────────────────

/// A persisted subledger document (`invoice`, `bill`, `credit_note`, `payment`,
/// or `vendor_payment`) that originated a journal entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocumentOriginRow {
    pub record_type: &'static str,
    pub relationship: &'static str,
    pub id: Uuid,
    pub label: Option<String>,
    pub total_cents: Option<Cents>,
}

/// One persisted payment, credit-note, or bill application linked to an invoice
/// or bill journal entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CashBasisApplicationRow {
    pub application_type: &'static str,
    pub application_id: Uuid,
    pub parent_type: &'static str,
    pub parent_id: Uuid,
    pub applied_amount: Cents,
    pub source_total: Cents,
    pub cash_date: NaiveDate,
    pub lifecycle_status: String,
}

/// Looks up any persisted invoice, bill, credit note, customer payment, or
/// vendor payment whose `journal_entry_id` matches `entry_id`, along with any
/// persisted cash-basis applications targeting that invoice or bill.
pub async fn document_origins_and_applications_for_entry(
    tx: &mut Tx,
    entry_id: Uuid,
) -> anyhow::Result<(Vec<DocumentOriginRow>, Vec<CashBasisApplicationRow>)> {
    let mut origins = Vec::new();
    let mut applications = Vec::new();

    // Invoices
    let inv_rows = sqlx::query(
        "SELECT id, invoice_number, total_cents
         FROM invoices
         WHERE journal_entry_id = $1
         ORDER BY id ASC",
    )
    .bind(entry_id)
    .fetch_all(&mut **tx)
    .await?;

    for r in &inv_rows {
        let invoice_id: Uuid = r.get("id");
        let total = Cents(r.get("total_cents"));
        origins.push(DocumentOriginRow {
            record_type: "invoice",
            relationship: "invoice_posting",
            id: invoice_id,
            label: r.get("invoice_number"),
            total_cents: Some(total),
        });

        let pa_rows = sqlx::query(
            "SELECT pa.id, pa.payment_id, pa.amount_cents, pa.status, p.received_at
             FROM payment_applications pa
             JOIN payments p ON p.id = pa.payment_id
             WHERE pa.invoice_id = $1
             ORDER BY p.received_at ASC, pa.id ASC",
        )
        .bind(invoice_id)
        .fetch_all(&mut **tx)
        .await?;
        for pa in &pa_rows {
            let received_at: DateTime<Utc> = pa.get("received_at");
            applications.push(CashBasisApplicationRow {
                application_type: "payment_application",
                application_id: pa.get("id"),
                parent_type: "payment",
                parent_id: pa.get("payment_id"),
                applied_amount: Cents(pa.get("amount_cents")),
                source_total: total,
                cash_date: received_at.date_naive(),
                lifecycle_status: pa.get("status"),
            });
        }

        let cna_rows = sqlx::query(
            "SELECT id, credit_note_id, amount_cents, applied_on, status
             FROM credit_note_applications
             WHERE invoice_id = $1
             ORDER BY applied_on ASC, id ASC",
        )
        .bind(invoice_id)
        .fetch_all(&mut **tx)
        .await?;
        for cna in &cna_rows {
            applications.push(CashBasisApplicationRow {
                application_type: "credit_note_application",
                application_id: cna.get("id"),
                parent_type: "credit_note",
                parent_id: cna.get("credit_note_id"),
                applied_amount: Cents(cna.get("amount_cents")),
                source_total: total,
                cash_date: cna.get("applied_on"),
                lifecycle_status: cna.get("status"),
            });
        }
    }

    // Bills
    let bill_rows = sqlx::query(
        "SELECT id, bill_number, total_cents
         FROM bills
         WHERE journal_entry_id = $1
         ORDER BY id ASC",
    )
    .bind(entry_id)
    .fetch_all(&mut **tx)
    .await?;

    for r in &bill_rows {
        let bill_id: Uuid = r.get("id");
        let total = Cents(r.get("total_cents"));
        origins.push(DocumentOriginRow {
            record_type: "bill",
            relationship: "bill_posting",
            id: bill_id,
            label: r.get("bill_number"),
            total_cents: Some(total),
        });

        let ba_rows = sqlx::query(
            "SELECT ba.id, ba.vendor_payment_id, ba.amount_cents, ba.status, vp.paid_at
             FROM bill_applications ba
             JOIN vendor_payments vp ON vp.id = ba.vendor_payment_id
             WHERE ba.bill_id = $1
             ORDER BY vp.paid_at ASC, ba.id ASC",
        )
        .bind(bill_id)
        .fetch_all(&mut **tx)
        .await?;
        for ba in &ba_rows {
            let paid_at: DateTime<Utc> = ba.get("paid_at");
            applications.push(CashBasisApplicationRow {
                application_type: "bill_application",
                application_id: ba.get("id"),
                parent_type: "vendor_payment",
                parent_id: ba.get("vendor_payment_id"),
                applied_amount: Cents(ba.get("amount_cents")),
                source_total: total,
                cash_date: paid_at.date_naive(),
                lifecycle_status: ba.get("status"),
            });
        }

        let dna_rows = sqlx::query(
            "SELECT dna.id, dna.debit_note_id, dna.amount_cents, dna.applied_on, dna.status
             FROM debit_note_applications dna
             WHERE dna.bill_id = $1
             ORDER BY dna.applied_on ASC, dna.id ASC",
        )
        .bind(bill_id)
        .fetch_all(&mut **tx)
        .await?;
        for dna in &dna_rows {
            applications.push(CashBasisApplicationRow {
                application_type: "debit_note_application",
                application_id: dna.get("id"),
                parent_type: "debit_note",
                parent_id: dna.get("debit_note_id"),
                applied_amount: Cents(dna.get("amount_cents")),
                source_total: total,
                cash_date: dna.get("applied_on"),
                lifecycle_status: dna.get("status"),
            });
        }
    }

    // Credit notes
    let cn_rows = sqlx::query(
        "SELECT id, credit_note_number, total_cents
         FROM credit_notes
         WHERE journal_entry_id = $1
         ORDER BY id ASC",
    )
    .bind(entry_id)
    .fetch_all(&mut **tx)
    .await?;
    for r in &cn_rows {
        origins.push(DocumentOriginRow {
            record_type: "credit_note",
            relationship: "credit_note_posting",
            id: r.get("id"),
            label: r.get("credit_note_number"),
            total_cents: Some(Cents(r.get("total_cents"))),
        });
    }

    // Debit notes
    let dn_rows = sqlx::query(
        "SELECT id, debit_note_number, total_cents
         FROM debit_notes
         WHERE journal_entry_id = $1
         ORDER BY id ASC",
    )
    .bind(entry_id)
    .fetch_all(&mut **tx)
    .await?;
    for r in &dn_rows {
        origins.push(DocumentOriginRow {
            record_type: "debit_note",
            relationship: "debit_note_posting",
            id: r.get("id"),
            label: r.get("debit_note_number"),
            total_cents: Some(Cents(r.get("total_cents"))),
        });
    }

    // Customer payments (clearing JE)
    let pay_rows = sqlx::query(
        "SELECT id, payment_reference, amount_cents
         FROM payments
         WHERE journal_entry_id = $1
         ORDER BY id ASC",
    )
    .bind(entry_id)
    .fetch_all(&mut **tx)
    .await?;
    for r in &pay_rows {
        origins.push(DocumentOriginRow {
            record_type: "payment",
            relationship: "payment_posting",
            id: r.get("id"),
            label: r.get("payment_reference"),
            total_cents: Some(Cents(r.get("amount_cents"))),
        });
    }

    // Vendor payments (clearing JE)
    let vp_rows = sqlx::query(
        "SELECT id, payment_reference, amount_cents
         FROM vendor_payments
         WHERE journal_entry_id = $1
         ORDER BY id ASC",
    )
    .bind(entry_id)
    .fetch_all(&mut **tx)
    .await?;
    for r in &vp_rows {
        origins.push(DocumentOriginRow {
            record_type: "vendor_payment",
            relationship: "vendor_payment_posting",
            id: r.get("id"),
            label: r.get("payment_reference"),
            total_cents: Some(Cents(r.get("amount_cents"))),
        });
    }

    Ok((origins, applications))
}
