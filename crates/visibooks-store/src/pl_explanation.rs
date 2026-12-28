//! Storage queries for P&L explanation driver metadata and grounded narrative
//! caching / provider telemetry (`report_narratives`, issue #110).
//!
//! Every query runs inside a company-scoped [`Tx`] protected by forced
//! row-level security.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::Row;
use uuid::Uuid;
use visibooks_domain::pl_explanation::{CounterpartyMeta, EntryDriverMetadata, RuleProvenanceMeta, SourceClassMeta};

use crate::events::ActorKind;
use crate::{Tx, new_id};

/// Loads persisted driver metadata for a batch of `journal_entry_id`s in the
/// current company scope:
/// 1. Entry counterparty (`journal_entries.contact_id` -> `contacts`)
/// 2. Persisted business source object classes pointing to each entry
/// 3. Active `transaction_postings` rule provenance (with resolved
///    `rule_versions.version_number` and `categorization_rules.name`) and
///    bank-transaction presence
pub async fn load_entry_driver_metadata(
    tx: &mut Tx,
    entry_ids: &[Uuid],
) -> anyhow::Result<HashMap<Uuid, EntryDriverMetadata>> {
    if entry_ids.is_empty() {
        return Ok(HashMap::new());
    }

    let mut map: HashMap<Uuid, EntryDriverMetadata> = HashMap::with_capacity(entry_ids.len());

    // 1. Entry counterparties.
    let contact_rows = sqlx::query(
        "SELECT je.id AS entry_id,
                c.id AS contact_id,
                c.name AS contact_name,
                c.contact_type
         FROM journal_entries je
         LEFT JOIN contacts c ON c.id = je.contact_id
         WHERE je.id = ANY($1)",
    )
    .bind(entry_ids)
    .fetch_all(&mut **tx)
    .await?;

    for r in &contact_rows {
        let entry_id: Uuid = r.get("entry_id");
        let meta = map.entry(entry_id).or_default();
        if let Some(contact_id) = r.get::<Option<Uuid>, _>("contact_id") {
            meta.counterparty = Some(CounterpartyMeta {
                id: contact_id,
                name: r.get("contact_name"),
                contact_type: r.get("contact_type"),
            });
        }
    }

    // 2. Persisted business source object classes linking to journal_entries.
    let source_rows = sqlx::query(
        "SELECT entry_id, priority, source_type, label
         FROM (
             SELECT journal_entry_id AS entry_id, 1 AS priority, 'fixed_asset_event' AS source_type, 'Fixed asset event' AS label
               FROM fixed_asset_events WHERE journal_entry_id = ANY($1)
             UNION ALL
             SELECT journal_entry_id, 2, 'fixed_asset_depreciation', 'Fixed asset depreciation'
               FROM fixed_asset_depreciations WHERE journal_entry_id = ANY($1)
             UNION ALL
             SELECT journal_entry_id, 3, 'bill', 'Bill'
               FROM bills WHERE journal_entry_id = ANY($1)
             UNION ALL
             SELECT journal_entry_id, 4, 'credit_note', 'Credit note'
               FROM credit_notes WHERE journal_entry_id = ANY($1)
             UNION ALL
             SELECT journal_entry_id, 5, 'debit_note', 'Debit note'
               FROM debit_notes WHERE journal_entry_id = ANY($1)
             UNION ALL
             SELECT in_service_journal_entry_id, 6, 'fixed_asset', 'Fixed asset'
               FROM fixed_assets WHERE in_service_journal_entry_id = ANY($1)
             UNION ALL
             SELECT disposal_journal_entry_id, 7, 'fixed_asset', 'Fixed asset'
               FROM fixed_assets WHERE disposal_journal_entry_id = ANY($1)
             UNION ALL
             SELECT journal_entry_id, 8, 'inventory_movement', 'Inventory movement'
               FROM inventory_movements WHERE journal_entry_id = ANY($1)
             UNION ALL
             SELECT journal_entry_id, 9, 'invoice', 'Invoice'
               FROM invoices WHERE journal_entry_id = ANY($1)
             UNION ALL
             SELECT journal_entry_id, 10, 'loan_payment', 'Loan payment'
               FROM loan_payments WHERE journal_entry_id = ANY($1)
             UNION ALL
             SELECT journal_entry_reference_id, 11, 'opening_balance_version', 'Opening balance version'
               FROM opening_balance_versions WHERE journal_entry_reference_id = ANY($1)
             UNION ALL
             SELECT journal_entry_id, 12, 'payment', 'Payment'
               FROM payments WHERE journal_entry_id = ANY($1)
             UNION ALL
             SELECT journal_entry_id, 13, 'payment_refund', 'Payment refund'
               FROM payment_refunds WHERE journal_entry_id = ANY($1)
             UNION ALL
             SELECT journal_entry_id, 14, 'scheduled_entry', 'Scheduled entry'
               FROM scheduled_entries WHERE journal_entry_id = ANY($1)
             UNION ALL
             SELECT journal_entry_id, 15, 'vendor_payment', 'Vendor payment'
               FROM vendor_payments WHERE journal_entry_id = ANY($1)
         ) s
         ORDER BY entry_id ASC, priority ASC, source_type ASC",
    )
    .bind(entry_ids)
    .fetch_all(&mut **tx)
    .await?;

    let mut seen_sources: HashSet<(Uuid, String)> = HashSet::new();
    for r in &source_rows {
        let entry_id: Uuid = r.get("entry_id");
        let source_type: String = r.get("source_type");
        let label: String = r.get("label");
        if seen_sources.insert((entry_id, source_type.clone())) {
            map.entry(entry_id)
                .or_default()
                .sources
                .push(SourceClassMeta { source_type, label });
        }
    }

    // 3. Active transaction_postings: rule provenance + bank transaction presence.
    let posting_rows = sqlx::query(
        "SELECT tp.journal_entry_id,
                tp.rule_type,
                tp.rule_id,
                COALESCE(rv.version_number, tp.rule_version) AS resolved_version,
                cr.name AS rule_name
         FROM transaction_postings tp
         LEFT JOIN rule_versions rv ON rv.id = tp.rule_version_id
         LEFT JOIN categorization_rules cr
           ON cr.id = tp.rule_id AND tp.rule_type = 'categorization_rule'
         WHERE tp.lifecycle_status = 'active'
           AND tp.journal_entry_id = ANY($1)
         ORDER BY tp.rule_type ASC NULLS LAST,
                  tp.rule_id ASC NULLS LAST,
                  COALESCE(rv.version_number, tp.rule_version) ASC NULLS LAST,
                  tp.id ASC",
    )
    .bind(entry_ids)
    .fetch_all(&mut **tx)
    .await?;

    for r in &posting_rows {
        let entry_id: Uuid = r.get("journal_entry_id");
        let meta = map.entry(entry_id).or_default();
        meta.has_bank_transaction = true;
        if let (Some(rule_type), Some(rule_id)) = (
            r.get::<Option<String>, _>("rule_type"),
            r.get::<Option<Uuid>, _>("rule_id"),
        ) {
            meta.rules.push(RuleProvenanceMeta {
                rule_type,
                rule_id,
                rule_version: r.get("resolved_version"),
                rule_name: r.get("rule_name"),
            });
        }
    }

    Ok(map)
}

// ── report_narratives cache and provider telemetry ───────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReportNarrativeRow {
    pub id: Uuid,
    pub company_id: Uuid,
    pub actor_kind: String,
    pub actor_id: Option<Uuid>,
    pub report: String,
    pub input_hash: String,
    pub input_policy_id: String,
    pub selection_policy_id: String,
    pub selection_schema_version: i32,
    pub status: String,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub input_tokens: Option<i32>,
    pub output_tokens: Option<i32>,
    pub latency_ms: Option<i32>,
    pub validation_outcome: String,
    pub fallback_reason: Option<String>,
    pub narrative: Value,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

pub struct NewReportNarrative<'a> {
    pub company_id: Uuid,
    pub actor_kind: ActorKind,
    pub actor_id: Option<Uuid>,
    pub report: &'a str,
    pub input_hash: &'a str,
    pub input_policy_id: &'a str,
    pub selection_policy_id: &'a str,
    pub selection_schema_version: i32,
    pub status: &'a str,
    pub provider: Option<&'a str>,
    pub model: Option<&'a str>,
    pub input_tokens: Option<i32>,
    pub output_tokens: Option<i32>,
    pub latency_ms: Option<i32>,
    pub validation_outcome: &'a str,
    pub fallback_reason: Option<&'a str>,
    pub narrative: &'a Value,
    pub at: DateTime<Utc>,
}

fn row_to_narrative(r: &sqlx::postgres::PgRow) -> ReportNarrativeRow {
    ReportNarrativeRow {
        id: r.get("id"),
        company_id: r.get("company_id"),
        actor_kind: r.get("actor_kind"),
        actor_id: r.get("actor_id"),
        report: r.get("report"),
        input_hash: r.get("input_hash"),
        input_policy_id: r.get("input_policy_id"),
        selection_policy_id: r.get("selection_policy_id"),
        selection_schema_version: r.get("selection_schema_version"),
        status: r.get("status"),
        provider: r.get("provider"),
        model: r.get("model"),
        input_tokens: r.get("input_tokens"),
        output_tokens: r.get("output_tokens"),
        latency_ms: r.get("latency_ms"),
        validation_outcome: r.get("validation_outcome"),
        fallback_reason: r.get("fallback_reason"),
        narrative: r.get("narrative"),
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
    }
}

/// Finds the latest cached successful (`status = 'generated'`) narrative for
/// `(report, input_hash)` within the current company scope.
pub async fn find_cached_narrative(
    tx: &mut Tx,
    report: &str,
    input_hash: &str,
) -> anyhow::Result<Option<ReportNarrativeRow>> {
    let row = sqlx::query(
        "SELECT id, company_id, actor_kind, actor_id, report, input_hash,
                input_policy_id, selection_policy_id, selection_schema_version,
                status, provider, model, input_tokens, output_tokens, latency_ms,
                validation_outcome, fallback_reason, narrative, created_at, updated_at
         FROM report_narratives
         WHERE report = $1 AND input_hash = $2 AND status = 'generated'
         ORDER BY created_at DESC, id DESC
         LIMIT 1",
    )
    .bind(report)
    .bind(input_hash)
    .fetch_optional(&mut **tx)
    .await?;

    Ok(row.as_ref().map(row_to_narrative))
}

/// Inserts a provider attempt (`generated`, `rejected`, or `failed`) into
/// `report_narratives`.
pub async fn insert_narrative(tx: &mut Tx, new_row: NewReportNarrative<'_>) -> anyhow::Result<ReportNarrativeRow> {
    let id = new_id();
    let row = sqlx::query(
        "INSERT INTO report_narratives (
             id, company_id, actor_kind, actor_id, report, input_hash,
             input_policy_id, selection_policy_id, selection_schema_version,
             status, provider, model, input_tokens, output_tokens, latency_ms,
             validation_outcome, fallback_reason, narrative, created_at, updated_at
         )
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, $19, $19)
         RETURNING id, company_id, actor_kind, actor_id, report, input_hash,
                   input_policy_id, selection_policy_id, selection_schema_version,
                   status, provider, model, input_tokens, output_tokens, latency_ms,
                   validation_outcome, fallback_reason, narrative, created_at, updated_at",
    )
    .bind(id)
    .bind(new_row.company_id)
    .bind(new_row.actor_kind.as_str())
    .bind(new_row.actor_id)
    .bind(new_row.report)
    .bind(new_row.input_hash)
    .bind(new_row.input_policy_id)
    .bind(new_row.selection_policy_id)
    .bind(new_row.selection_schema_version)
    .bind(new_row.status)
    .bind(new_row.provider)
    .bind(new_row.model)
    .bind(new_row.input_tokens)
    .bind(new_row.output_tokens)
    .bind(new_row.latency_ms)
    .bind(new_row.validation_outcome)
    .bind(new_row.fallback_reason)
    .bind(new_row.narrative)
    .bind(new_row.at)
    .fetch_one(&mut **tx)
    .await?;

    Ok(row_to_narrative(&row))
}

/// Lists all recorded narrative rows for the current company, newest first.
pub async fn list_narratives(tx: &mut Tx) -> anyhow::Result<Vec<ReportNarrativeRow>> {
    let rows = sqlx::query(
        "SELECT id, company_id, actor_kind, actor_id, report, input_hash,
                input_policy_id, selection_policy_id, selection_schema_version,
                status, provider, model, input_tokens, output_tokens, latency_ms,
                validation_outcome, fallback_reason, narrative, created_at, updated_at
         FROM report_narratives
         ORDER BY created_at DESC, id DESC",
    )
    .fetch_all(&mut **tx)
    .await?;

    Ok(rows.iter().map(row_to_narrative).collect())
}
