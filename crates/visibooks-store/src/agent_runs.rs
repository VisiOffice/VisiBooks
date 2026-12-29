//! Company-scoped agent runs storage and revert blocker queries.
//!
//! Every query runs inside a company-scoped [`Tx`] protected by forced
//! row-level security.

use std::collections::{HashMap, HashSet};

use anyhow::Context;
use chrono::{DateTime, NaiveDate, Utc};
use serde_json::Value;
use sqlx::Row;
use uuid::Uuid;
use visibooks_domain::agent_run::{MAX_LIST_LIMIT, RunKind, RunStatus};

use crate::events::{ActorKind, Event, event_from_row};
use crate::mutation_decisions::{self, MutationDecisionRecord};
use crate::{Tx, new_id};

const RUN_COLS: &str = "id, company_id, kind, session_id, actor_kind, actor_id, source, \
    reverts_run_id, reverted_by_run_id, reverted_at, implicit_date, started_at, created_at, updated_at";

#[derive(Debug, Clone)]
pub struct AgentRunRow {
    pub id: Uuid,
    pub company_id: Uuid,
    pub kind: RunKind,
    pub session_id: Option<Uuid>,
    pub actor_kind: String,
    pub actor_id: Option<Uuid>,
    pub source: Option<String>,
    pub reverts_run_id: Option<Uuid>,
    pub reverted_by_run_id: Option<Uuid>,
    pub reverted_at: Option<DateTime<Utc>>,
    pub implicit_date: Option<NaiveDate>,
    pub started_at: DateTime<Utc>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl AgentRunRow {
    pub fn status(&self) -> RunStatus {
        if self.reverted_by_run_id.is_some() {
            RunStatus::Reverted
        } else {
            RunStatus::Active
        }
    }
}

#[derive(Debug, Default, Clone)]
pub struct AgentRunFilter {
    pub kind: Option<RunKind>,
    pub status: Option<RunStatus>,
    pub since: Option<DateTime<Utc>>,
    pub limit: i64,
}

#[derive(Debug, Clone)]
pub struct LaterEvent {
    pub id: i64,
    pub kind: String,
    pub entity_id: Uuid,
    pub command: Option<String>,
    pub run_id: Option<Uuid>,
}

#[derive(Debug, Clone)]
pub struct LaterApplication {
    pub journal_entry_id: Uuid,
    pub entity_type: &'static str,
    pub entity_id: Uuid,
    pub detail: String,
}

fn from_row(r: &sqlx::postgres::PgRow) -> anyhow::Result<AgentRunRow> {
    let raw_kind: String = r.get("kind");
    let kind = RunKind::parse(&raw_kind).with_context(|| format!("invalid agent_runs.kind '{raw_kind}'"))?;
    Ok(AgentRunRow {
        id: r.get("id"),
        company_id: r.get("company_id"),
        kind,
        session_id: r.get("session_id"),
        actor_kind: r.get("actor_kind"),
        actor_id: r.get("actor_id"),
        source: r.get("source"),
        reverts_run_id: r.get("reverts_run_id"),
        reverted_by_run_id: r.get("reverted_by_run_id"),
        reverted_at: r.get("reverted_at"),
        implicit_date: r.get("implicit_date"),
        started_at: r.get("started_at"),
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
    })
}

/// Fetches one run in the current company-scoped transaction.
pub async fn get(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<AgentRunRow>> {
    let sql = format!("SELECT {RUN_COLS} FROM agent_runs WHERE id = $1");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(from_row).transpose()
}

/// Locks one run row with `FOR UPDATE` so concurrent reverts serialize cleanly.
pub async fn get_for_update(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<AgentRunRow>> {
    let sql = format!("SELECT {RUN_COLS} FROM agent_runs WHERE id = $1 FOR UPDATE");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(from_row).transpose()
}

/// Verifies `session_id` exists in `agent_sessions` for this company (RLS) and
/// ensures the matching `agent_runs` row (`id = session_id`) exists.
/// Returns `Ok(None)` when `session_id` does not exist in this company.
pub async fn ensure_session_run(
    tx: &mut Tx,
    company_id: Uuid,
    session_id: Uuid,
    actor_kind: ActorKind,
    actor_id: Option<Uuid>,
    at: DateTime<Utc>,
) -> anyhow::Result<Option<AgentRunRow>> {
    let sess = sqlx::query("SELECT agent, started_at FROM agent_sessions WHERE id = $1")
        .bind(session_id)
        .fetch_optional(&mut **tx)
        .await?;
    let Some(sess_row) = sess else {
        return Ok(None);
    };
    let agent_name: String = sess_row.get("agent");
    let started_at: DateTime<Utc> = sess_row.get("started_at");

    sqlx::query(
        "INSERT INTO agent_runs (
             id, company_id, kind, session_id, actor_kind, actor_id, source,
             reverts_run_id, reverted_by_run_id, reverted_at,
             started_at, created_at, updated_at
         )
         VALUES ($1, $2, 'agent_session', $1, $3, $4, $5, NULL, NULL, NULL, $6, $7, $7)
         ON CONFLICT (id) DO NOTHING",
    )
    .bind(session_id)
    .bind(company_id)
    .bind(actor_kind.as_str())
    .bind(actor_id)
    .bind(&agent_name)
    .bind(started_at)
    .bind(at)
    .execute(&mut **tx)
    .await?;

    get(tx, session_id).await
}

/// Returns the most recently started open, non-reverted `agent_session` run
/// owned by `key_id` in this company, if one exists.
pub async fn find_open_session_run_for_key(tx: &mut Tx, key_id: Uuid) -> anyhow::Result<Option<Uuid>> {
    let id: Option<Uuid> = sqlx::query_scalar(
        "SELECT r.id
         FROM agent_runs r
         JOIN agent_sessions s
           ON s.company_id = r.company_id AND s.id = r.session_id
         WHERE r.kind = 'agent_session'
           AND r.actor_kind = 'agent'
           AND r.actor_id = $1
           AND r.reverted_by_run_id IS NULL
           AND s.status = 'open'
         ORDER BY s.started_at DESC, s.id DESC
         LIMIT 1",
    )
    .bind(key_id)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(id)
}

/// Fetches the active (non-reverted) `agent_implicit` run for `key_id` on UTC
/// date `day`, if one has already been created.
pub async fn find_active_implicit_run(
    tx: &mut Tx,
    key_id: Uuid,
    day: NaiveDate,
) -> anyhow::Result<Option<AgentRunRow>> {
    let sql = format!(
        "SELECT {RUN_COLS}
         FROM agent_runs
         WHERE kind = 'agent_implicit'
           AND actor_kind = 'agent'
           AND actor_id = $1
           AND implicit_date = $2
           AND reverted_by_run_id IS NULL"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(key_id)
        .bind(day)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(from_row).transpose()
}

/// Ensures an active (non-reverted) `agent_implicit` run exists for
/// `(company_id, key_id, at.date_naive())` (one per agent key per UTC day) and
/// returns it. Concurrent writes from the same key on the same day serialize on
/// `agent_runs_one_active_implicit_per_key_day`.
pub async fn ensure_implicit_run(
    tx: &mut Tx,
    company_id: Uuid,
    key_id: Uuid,
    at: DateTime<Utc>,
) -> anyhow::Result<AgentRunRow> {
    let day = at.date_naive();
    let candidate_id = new_id();
    sqlx::query(
        "INSERT INTO agent_runs (
             id, company_id, kind, session_id, actor_kind, actor_id, source,
             reverts_run_id, reverted_by_run_id, reverted_at,
             implicit_date, started_at, created_at, updated_at
         )
         VALUES ($1, $2, 'agent_implicit', NULL, 'agent', $3, 'implicit', NULL, NULL, NULL, $4, $5, $5, $5)
         ON CONFLICT (company_id, actor_id, implicit_date)
         WHERE kind = 'agent_implicit' AND reverted_by_run_id IS NULL
         DO NOTHING",
    )
    .bind(candidate_id)
    .bind(company_id)
    .bind(key_id)
    .bind(day)
    .bind(at)
    .execute(&mut **tx)
    .await?;

    find_active_implicit_run(tx, key_id, day)
        .await?
        .context("ensured active implicit agent_run missing in transaction")
}

/// Ensures a `system` run row with `run_id` exists in this company.
/// Returns `Ok(None)` if a run with `run_id` already exists with a different kind.
pub async fn ensure_system_run(
    tx: &mut Tx,
    company_id: Uuid,
    run_id: Uuid,
    source: Option<&str>,
    at: DateTime<Utc>,
) -> anyhow::Result<Option<AgentRunRow>> {
    if let Some(existing) = get(tx, run_id).await? {
        if existing.kind == RunKind::System {
            return Ok(Some(existing));
        }
        return Ok(None);
    }

    sqlx::query(
        "INSERT INTO agent_runs (
             id, company_id, kind, session_id, actor_kind, actor_id, source,
             reverts_run_id, reverted_by_run_id, reverted_at,
             started_at, created_at, updated_at
         )
         VALUES ($1, $2, 'system', NULL, 'system', NULL, $3, NULL, NULL, NULL, $4, $4, $4)
         ON CONFLICT (id) DO NOTHING",
    )
    .bind(run_id)
    .bind(company_id)
    .bind(source)
    .bind(at)
    .execute(&mut **tx)
    .await?;

    let row = get(tx, run_id)
        .await?
        .context("newly inserted system agent_run missing in transaction")?;
    if row.kind == RunKind::System {
        Ok(Some(row))
    } else {
        Ok(None)
    }
}

/// Inserts a new `revert` run row targeting `reverts_run_id`.
pub async fn create_revert_run(
    tx: &mut Tx,
    company_id: Uuid,
    reverts_run_id: Uuid,
    person_id: Uuid,
    at: DateTime<Utc>,
) -> anyhow::Result<AgentRunRow> {
    let id = new_id();
    sqlx::query(
        "INSERT INTO agent_runs (
             id, company_id, kind, session_id, actor_kind, actor_id, source,
             reverts_run_id, reverted_by_run_id, reverted_at,
             started_at, created_at, updated_at
         )
         VALUES ($1, $2, 'revert', NULL, 'person', $3, 'agent_run.revert', $4, NULL, NULL, $5, $5, $5)",
    )
    .bind(id)
    .bind(company_id)
    .bind(person_id)
    .bind(reverts_run_id)
    .bind(at)
    .execute(&mut **tx)
    .await?;

    get(tx, id)
        .await?
        .context("newly inserted revert agent_run missing in transaction")
}

/// Marks `target_run_id` as reverted by `revert_run_id`.
pub async fn mark_reverted(
    tx: &mut Tx,
    target_run_id: Uuid,
    revert_run_id: Uuid,
    at: DateTime<Utc>,
) -> anyhow::Result<Option<AgentRunRow>> {
    let res = sqlx::query(
        "UPDATE agent_runs
         SET reverted_by_run_id = $2,
             reverted_at = $3,
             updated_at = $3
         WHERE id = $1
           AND reverted_by_run_id IS NULL",
    )
    .bind(target_run_id)
    .bind(revert_run_id)
    .bind(at)
    .execute(&mut **tx)
    .await?;
    if res.rows_affected() == 0 {
        return Ok(None);
    }
    get(tx, target_run_id).await
}

/// Lists runs newest first (`started_at DESC, id DESC`), capped to `1..=MAX_LIST_LIMIT`.
pub async fn list(tx: &mut Tx, filter: AgentRunFilter) -> anyhow::Result<Vec<AgentRunRow>> {
    let capped = filter.limit.clamp(1, MAX_LIST_LIMIT);
    let status_filter = filter.status.map(RunStatus::as_str);
    let sql = format!(
        "SELECT {RUN_COLS}
         FROM agent_runs
         WHERE ($1::text IS NULL OR kind = $1)
           AND (
               $2::text IS NULL
               OR ($2 = 'active' AND reverted_by_run_id IS NULL)
               OR ($2 = 'reverted' AND reverted_by_run_id IS NOT NULL)
           )
           AND ($3::timestamptz IS NULL OR started_at >= $3)
         ORDER BY started_at DESC, id DESC
         LIMIT $4"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(filter.kind.map(RunKind::as_str))
        .bind(status_filter)
        .bind(filter.since)
        .bind(capped)
        .fetch_all(&mut **tx)
        .await?;
    rows.iter().map(from_row).collect()
}

/// Returns all events belonging to one run, oldest first (`ORDER BY id ASC`).
pub async fn events_for_run(tx: &mut Tx, run_id: Uuid) -> anyhow::Result<Vec<Event>> {
    let rows = sqlx::query(
        "SELECT e.id, e.kind, e.entity_id, e.actor_kind, e.actor_id,
                p.name AS actor_name, p.email AS actor_email,
                e.command, e.mutation_decision_id, e.run_id, e.payload, e.created_at
         FROM events e
         LEFT JOIN people p ON e.actor_kind = 'person' AND p.id = e.actor_id
         WHERE e.run_id = $1
         ORDER BY e.id ASC",
    )
    .bind(run_id)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.iter().map(event_from_row).collect())
}

/// Batch loads events for a slice of run IDs, grouped by `run_id`, oldest first.
pub async fn events_for_runs(tx: &mut Tx, run_ids: &[Uuid]) -> anyhow::Result<HashMap<Uuid, Vec<Event>>> {
    if run_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let rows = sqlx::query(
        "SELECT e.id, e.kind, e.entity_id, e.actor_kind, e.actor_id,
                p.name AS actor_name, p.email AS actor_email,
                e.command, e.mutation_decision_id, e.run_id, e.payload, e.created_at
         FROM events e
         LEFT JOIN people p ON e.actor_kind = 'person' AND p.id = e.actor_id
         WHERE e.run_id = ANY($1)
         ORDER BY e.id ASC",
    )
    .bind(run_ids)
    .fetch_all(&mut **tx)
    .await?;

    let mut by_run: HashMap<Uuid, Vec<Event>> = HashMap::with_capacity(run_ids.len());
    for row in &rows {
        let ev = event_from_row(row);
        if let Some(rid) = ev.run_id {
            by_run.entry(rid).or_default().push(ev);
        }
    }
    Ok(by_run)
}

/// Returns all mutation decisions belonging to one run, oldest first.
pub async fn mutation_decisions_for_run(tx: &mut Tx, run_id: Uuid) -> anyhow::Result<Vec<MutationDecisionRecord>> {
    mutation_decisions::list_for_run(tx, run_id).await
}

/// Batch counts mutation decisions per `run_id`.
pub async fn mutation_decision_counts_for_runs(tx: &mut Tx, run_ids: &[Uuid]) -> anyhow::Result<HashMap<Uuid, usize>> {
    if run_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let rows = sqlx::query(
        "SELECT run_id, COUNT(*)::bigint AS cnt
         FROM mutation_decisions
         WHERE run_id = ANY($1)
         GROUP BY run_id",
    )
    .bind(run_ids)
    .fetch_all(&mut **tx)
    .await?;

    let mut out = HashMap::with_capacity(rows.len());
    for r in rows {
        let rid: Uuid = r.get("run_id");
        let cnt: i64 = r.get("cnt");
        out.insert(rid, usize::try_from(cnt).unwrap_or(0));
    }
    Ok(out)
}

// ── Blocker-inspection queries ───────────────────────────────────────────────

/// Returns events recorded after `after_event_id` outside `exclude_run_id`
/// targeting any entity in `entity_ids`.
pub async fn later_events_on_entities(
    tx: &mut Tx,
    after_event_id: i64,
    exclude_run_id: Uuid,
    entity_ids: &[Uuid],
) -> anyhow::Result<Vec<LaterEvent>> {
    if entity_ids.is_empty() {
        return Ok(Vec::new());
    }
    let rows = sqlx::query(
        "SELECT id, kind, entity_id, command, run_id
         FROM events
         WHERE id > $1
           AND run_id IS DISTINCT FROM $2
           AND entity_id = ANY($3)
         ORDER BY id ASC",
    )
    .bind(after_event_id)
    .bind(exclude_run_id)
    .bind(entity_ids)
    .fetch_all(&mut **tx)
    .await?;

    Ok(rows
        .into_iter()
        .map(|r| LaterEvent {
            id: r.get("id"),
            kind: r.get("kind"),
            entity_id: r.get("entity_id"),
            command: r.get("command"),
            run_id: r.get("run_id"),
        })
        .collect())
}

/// Finds `line_segment.batch_assigned` events recorded after `after_event_id`
/// outside `exclude_run_id` that modified any journal entry in `entry_ids`.
pub async fn later_line_segment_events_for_entries(
    tx: &mut Tx,
    after_event_id: i64,
    exclude_run_id: Uuid,
    entry_ids: &[Uuid],
) -> anyhow::Result<Vec<(Uuid, i64)>> {
    if entry_ids.is_empty() {
        return Ok(Vec::new());
    }
    let wanted: HashSet<Uuid> = entry_ids.iter().copied().collect();
    let rows = sqlx::query(
        "SELECT id, payload
         FROM events
         WHERE id > $1
           AND run_id IS DISTINCT FROM $2
           AND kind = 'line_segment.batch_assigned'
         ORDER BY id ASC",
    )
    .bind(after_event_id)
    .bind(exclude_run_id)
    .fetch_all(&mut **tx)
    .await?;

    let mut out = Vec::new();
    for r in rows {
        let ev_id: i64 = r.get("id");
        let payload: Value = r.get("payload");
        if let Some(arr) = payload.get("journal_entry_ids").and_then(Value::as_array) {
            for v in arr {
                if let Some(id) = v.as_str().and_then(|s| s.parse::<Uuid>().ok())
                    && wanted.contains(&id)
                {
                    out.push((id, ev_id));
                }
            }
        }
    }
    Ok(out)
}

/// Returns `(adjusts_entry_id, adjustment_entry_id)` for any adjusting entry
/// targeting an entry in `entry_ids`.
pub async fn find_adjustments_for_entries(tx: &mut Tx, entry_ids: &[Uuid]) -> anyhow::Result<Vec<(Uuid, Uuid)>> {
    if entry_ids.is_empty() {
        return Ok(Vec::new());
    }
    let rows = sqlx::query(
        "SELECT adjusts_entry_id, id
         FROM journal_entries
         WHERE adjusts_entry_id = ANY($1)
         ORDER BY created_at ASC, id ASC",
    )
    .bind(entry_ids)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| (r.get("adjusts_entry_id"), r.get("id")))
        .collect())
}

/// Returns `(journal_entry_id, imported_transaction_id)` for any active bank
/// posting link claiming one of `entry_ids` from a bank transaction NOT in
/// `run_bank_txn_ids`.
pub async fn find_external_active_postings_for_entries(
    tx: &mut Tx,
    entry_ids: &[Uuid],
    run_bank_txn_ids: &[Uuid],
) -> anyhow::Result<Vec<(Uuid, Uuid)>> {
    if entry_ids.is_empty() {
        return Ok(Vec::new());
    }
    let rows = sqlx::query(
        "SELECT journal_entry_id, imported_transaction_id
         FROM transaction_postings
         WHERE lifecycle_status = 'active'
           AND journal_entry_id = ANY($1)
           AND NOT (imported_transaction_id = ANY($2))
         ORDER BY created_at ASC, id ASC",
    )
    .bind(entry_ids)
    .bind(run_bank_txn_ids)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| (r.get("journal_entry_id"), r.get("imported_transaction_id")))
        .collect())
}

/// Returns the active `transaction_postings.id` for `txn_id`, if any.
pub async fn find_active_posting_id_for_transaction(tx: &mut Tx, txn_id: Uuid) -> anyhow::Result<Option<Uuid>> {
    let id: Option<Uuid> = sqlx::query_scalar(
        "SELECT id
         FROM transaction_postings
         WHERE imported_transaction_id = $1
           AND lifecycle_status = 'active'",
    )
    .bind(txn_id)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(id)
}

/// Finds active subledger applications, settlements, or refunds attached to
/// invoices, bills, payments, vendor payments, credit notes, or debit notes
/// whose `journal_entry_id` is in `entry_ids`.
pub async fn find_later_applications_for_entries(
    tx: &mut Tx,
    entry_ids: &[Uuid],
    run_bank_txn_ids: &[Uuid],
) -> anyhow::Result<Vec<LaterApplication>> {
    if entry_ids.is_empty() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();

    // 1. Invoices linked to entry_ids with active payment_applications or credit_note_applications.
    let inv_pay_rows = sqlx::query(
        "SELECT i.journal_entry_id, i.id AS invoice_id, pa.id AS app_id
         FROM invoices i
         JOIN payment_applications pa ON pa.invoice_id = i.id AND pa.status = 'active'
         WHERE i.journal_entry_id = ANY($1)",
    )
    .bind(entry_ids)
    .fetch_all(&mut **tx)
    .await?;
    for r in inv_pay_rows {
        let je_id: Uuid = r.get("journal_entry_id");
        let inv_id: Uuid = r.get("invoice_id");
        let app_id: Uuid = r.get("app_id");
        out.push(LaterApplication {
            journal_entry_id: je_id,
            entity_type: "invoice",
            entity_id: inv_id,
            detail: format!("invoice {inv_id} has active payment application {app_id}"),
        });
    }

    let inv_cn_rows = sqlx::query(
        "SELECT i.journal_entry_id, i.id AS invoice_id, cna.id AS app_id
         FROM invoices i
         JOIN credit_note_applications cna ON cna.invoice_id = i.id AND cna.status = 'active'
         WHERE i.journal_entry_id = ANY($1)",
    )
    .bind(entry_ids)
    .fetch_all(&mut **tx)
    .await?;
    for r in inv_cn_rows {
        let je_id: Uuid = r.get("journal_entry_id");
        let inv_id: Uuid = r.get("invoice_id");
        let app_id: Uuid = r.get("app_id");
        out.push(LaterApplication {
            journal_entry_id: je_id,
            entity_type: "invoice",
            entity_id: inv_id,
            detail: format!("invoice {inv_id} has active credit note application {app_id}"),
        });
    }

    // 2. Bills linked to entry_ids with active bill_applications or debit_note_applications.
    let bill_pay_rows = sqlx::query(
        "SELECT b.journal_entry_id, b.id AS bill_id, ba.id AS app_id
         FROM bills b
         JOIN bill_applications ba ON ba.bill_id = b.id AND ba.status = 'active'
         WHERE b.journal_entry_id = ANY($1)",
    )
    .bind(entry_ids)
    .fetch_all(&mut **tx)
    .await?;
    for r in bill_pay_rows {
        let je_id: Uuid = r.get("journal_entry_id");
        let bill_id: Uuid = r.get("bill_id");
        let app_id: Uuid = r.get("app_id");
        out.push(LaterApplication {
            journal_entry_id: je_id,
            entity_type: "bill",
            entity_id: bill_id,
            detail: format!("bill {bill_id} has active payment application {app_id}"),
        });
    }

    let bill_dn_rows = sqlx::query(
        "SELECT b.journal_entry_id, b.id AS bill_id, dna.id AS app_id
         FROM bills b
         JOIN debit_note_applications dna ON dna.bill_id = b.id AND dna.status = 'active'
         WHERE b.journal_entry_id = ANY($1)",
    )
    .bind(entry_ids)
    .fetch_all(&mut **tx)
    .await?;
    for r in bill_dn_rows {
        let je_id: Uuid = r.get("journal_entry_id");
        let bill_id: Uuid = r.get("bill_id");
        let app_id: Uuid = r.get("app_id");
        out.push(LaterApplication {
            journal_entry_id: je_id,
            entity_type: "bill",
            entity_id: bill_id,
            detail: format!("bill {bill_id} has active debit note application {app_id}"),
        });
    }

    // 3. Customer payments linked to entry_ids with active applications, refunds, or external clearing settlements.
    let pay_app_rows = sqlx::query(
        "SELECT p.journal_entry_id, p.id AS payment_id, pa.id AS app_id
         FROM payments p
         JOIN payment_applications pa ON pa.payment_id = p.id AND pa.status = 'active'
         WHERE p.journal_entry_id = ANY($1)",
    )
    .bind(entry_ids)
    .fetch_all(&mut **tx)
    .await?;
    for r in pay_app_rows {
        let je_id: Uuid = r.get("journal_entry_id");
        let pay_id: Uuid = r.get("payment_id");
        let app_id: Uuid = r.get("app_id");
        out.push(LaterApplication {
            journal_entry_id: je_id,
            entity_type: "payment",
            entity_id: pay_id,
            detail: format!("payment {pay_id} has active application {app_id}"),
        });
    }

    let pay_ref_rows = sqlx::query(
        "SELECT p.journal_entry_id, p.id AS payment_id, pr.id AS refund_id
         FROM payments p
         JOIN payment_refunds pr ON pr.payment_id = p.id AND pr.status <> 'void'
         WHERE p.journal_entry_id = ANY($1)",
    )
    .bind(entry_ids)
    .fetch_all(&mut **tx)
    .await?;
    for r in pay_ref_rows {
        let je_id: Uuid = r.get("journal_entry_id");
        let pay_id: Uuid = r.get("payment_id");
        let refund_id: Uuid = r.get("refund_id");
        out.push(LaterApplication {
            journal_entry_id: je_id,
            entity_type: "payment",
            entity_id: pay_id,
            detail: format!("payment {pay_id} has active refund {refund_id}"),
        });
    }

    let pay_cs_rows = sqlx::query(
        "SELECT p.journal_entry_id, p.id AS payment_id, cs.id AS settlement_id
         FROM payments p
         JOIN clearing_settlements cs ON cs.payment_id = p.id
         WHERE p.journal_entry_id = ANY($1)
           AND NOT (cs.imported_transaction_id = ANY($2))",
    )
    .bind(entry_ids)
    .bind(run_bank_txn_ids)
    .fetch_all(&mut **tx)
    .await?;
    for r in pay_cs_rows {
        let je_id: Uuid = r.get("journal_entry_id");
        let pay_id: Uuid = r.get("payment_id");
        let settlement_id: Uuid = r.get("settlement_id");
        out.push(LaterApplication {
            journal_entry_id: je_id,
            entity_type: "payment",
            entity_id: pay_id,
            detail: format!("payment {pay_id} has clearing settlement {settlement_id}"),
        });
    }

    // 4. Vendor payments linked to entry_ids with active bill_applications or external clearing settlements.
    let vp_app_rows = sqlx::query(
        "SELECT vp.journal_entry_id, vp.id AS vp_id, ba.id AS app_id
         FROM vendor_payments vp
         JOIN bill_applications ba ON ba.vendor_payment_id = vp.id AND ba.status = 'active'
         WHERE vp.journal_entry_id = ANY($1)",
    )
    .bind(entry_ids)
    .fetch_all(&mut **tx)
    .await?;
    for r in vp_app_rows {
        let je_id: Uuid = r.get("journal_entry_id");
        let vp_id: Uuid = r.get("vp_id");
        let app_id: Uuid = r.get("app_id");
        out.push(LaterApplication {
            journal_entry_id: je_id,
            entity_type: "vendor_payment",
            entity_id: vp_id,
            detail: format!("vendor payment {vp_id} has active bill application {app_id}"),
        });
    }

    let vp_cs_rows = sqlx::query(
        "SELECT vp.journal_entry_id, vp.id AS vp_id, cs.id AS settlement_id
         FROM vendor_payments vp
         JOIN clearing_settlements cs ON cs.vendor_payment_id = vp.id
         WHERE vp.journal_entry_id = ANY($1)
           AND NOT (cs.imported_transaction_id = ANY($2))",
    )
    .bind(entry_ids)
    .bind(run_bank_txn_ids)
    .fetch_all(&mut **tx)
    .await?;
    for r in vp_cs_rows {
        let je_id: Uuid = r.get("journal_entry_id");
        let vp_id: Uuid = r.get("vp_id");
        let settlement_id: Uuid = r.get("settlement_id");
        out.push(LaterApplication {
            journal_entry_id: je_id,
            entity_type: "vendor_payment",
            entity_id: vp_id,
            detail: format!("vendor payment {vp_id} has clearing settlement {settlement_id}"),
        });
    }

    // 5. Credit notes & debit notes linked to entry_ids with active applications.
    let cn_rows = sqlx::query(
        "SELECT cn.journal_entry_id, cn.id AS cn_id, cna.id AS app_id
         FROM credit_notes cn
         JOIN credit_note_applications cna ON cna.credit_note_id = cn.id AND cna.status = 'active'
         WHERE cn.journal_entry_id = ANY($1)",
    )
    .bind(entry_ids)
    .fetch_all(&mut **tx)
    .await?;
    for r in cn_rows {
        let je_id: Uuid = r.get("journal_entry_id");
        let cn_id: Uuid = r.get("cn_id");
        let app_id: Uuid = r.get("app_id");
        out.push(LaterApplication {
            journal_entry_id: je_id,
            entity_type: "credit_note",
            entity_id: cn_id,
            detail: format!("credit note {cn_id} has active application {app_id}"),
        });
    }

    let dn_rows = sqlx::query(
        "SELECT dn.journal_entry_id, dn.id AS dn_id, dna.id AS app_id
         FROM debit_notes dn
         JOIN debit_note_applications dna ON dna.debit_note_id = dn.id AND dna.status = 'active'
         WHERE dn.journal_entry_id = ANY($1)",
    )
    .bind(entry_ids)
    .fetch_all(&mut **tx)
    .await?;
    for r in dn_rows {
        let je_id: Uuid = r.get("journal_entry_id");
        let dn_id: Uuid = r.get("dn_id");
        let app_id: Uuid = r.get("app_id");
        out.push(LaterApplication {
            journal_entry_id: je_id,
            entity_type: "debit_note",
            entity_id: dn_id,
            detail: format!("debit note {dn_id} has active application {app_id}"),
        });
    }

    Ok(out)
}
