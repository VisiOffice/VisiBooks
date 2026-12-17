//! Storage queries for feed health checks, stale feeds, and append-only
//! provider status acknowledgements.
//!
//! Every query runs inside a company-scoped [`Tx`] protected by forced
//! row-level security.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, NaiveDate, Utc};
use serde::Serialize;
use sqlx::Row;
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::bank_transaction::TransactionStatus;
use visibooks_domain::connection::ConnectionStatus;
use visibooks_domain::feed_health::{
    BalanceCheckUnavailableInput, BalanceDriftFeedInput, CADENCE_MAX_DATES, ConnectionHealthInput, FeedCadenceInput,
    PendingRowHintInput, PreLedgerPendingRow, ProviderAgreementRow, StaleFeedCandidate,
};

use crate::events::ActorKind;
use crate::{Tx, connections, journal, new_id};

/// One append-only provider status/amount acknowledgement record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ProviderAcknowledgement {
    pub id: Uuid,
    pub imported_transaction_id: Uuid,
    pub provider_status: String,
    pub provider_amount_cents: Option<Cents>,
    pub note: String,
    pub actor_kind: ActorKind,
    pub actor_id: Option<Uuid>,
    pub actor_name: Option<String>,
    pub acknowledged_at: DateTime<Utc>,
    pub created_at: DateTime<Utc>,
}

/// Input to insert a new append-only `provider_acknowledgements` record.
pub struct NewProviderAcknowledgement<'a> {
    pub imported_transaction_id: Uuid,
    pub provider_status: &'a str,
    pub provider_amount_cents: Option<Cents>,
    pub note: &'a str,
    pub actor_kind: ActorKind,
    pub actor_id: Option<Uuid>,
    pub acknowledged_at: DateTime<Utc>,
}

const ACK_SELECT: &str = "SELECT pa.id,
         pa.imported_transaction_id,
         pa.provider_status,
         pa.provider_amount_cents,
         pa.note,
         pa.actor_kind,
         pa.actor_id,
         COALESCE(NULLIF(btrim(p.name), ''), NULLIF(btrim(p.email), ''), ak.name) AS actor_name,
         pa.acknowledged_at,
         pa.created_at
     FROM provider_acknowledgements pa
     LEFT JOIN people p ON pa.actor_kind = 'person' AND p.id = pa.actor_id
     LEFT JOIN agent_keys ak ON pa.actor_kind = 'agent' AND ak.id = pa.actor_id";

fn parse_actor_kind(raw: &str) -> anyhow::Result<ActorKind> {
    match raw {
        "person" => Ok(ActorKind::Person),
        "agent" => Ok(ActorKind::Agent),
        "system" => Ok(ActorKind::System),
        other => Err(anyhow::anyhow!(
            "invalid actor_kind in provider_acknowledgements: {other}"
        )),
    }
}

fn ack_from_row(r: &sqlx::postgres::PgRow) -> anyhow::Result<ProviderAcknowledgement> {
    let raw_kind: &str = r.get("actor_kind");
    Ok(ProviderAcknowledgement {
        id: r.get("id"),
        imported_transaction_id: r.get("imported_transaction_id"),
        provider_status: r.get("provider_status"),
        provider_amount_cents: r.get::<Option<i64>, _>("provider_amount_cents").map(Cents),
        note: r.get("note"),
        actor_kind: parse_actor_kind(raw_kind)?,
        actor_id: r.get("actor_id"),
        actor_name: r.get("actor_name"),
        acknowledged_at: r.get("acknowledged_at"),
        created_at: r.get("created_at"),
    })
}

/// Inserts an append-only provider acknowledgement record.
pub async fn insert_acknowledgement(
    tx: &mut Tx,
    company_id: Uuid,
    new: &NewProviderAcknowledgement<'_>,
    now: DateTime<Utc>,
) -> anyhow::Result<ProviderAcknowledgement> {
    let id = new_id();
    sqlx::query(
        "INSERT INTO provider_acknowledgements (
             id, company_id, imported_transaction_id, provider_status,
             provider_amount_cents, note, actor_kind, actor_id,
             acknowledged_at, created_at
         )
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)",
    )
    .bind(id)
    .bind(company_id)
    .bind(new.imported_transaction_id)
    .bind(new.provider_status)
    .bind(new.provider_amount_cents.map(|c| c.0))
    .bind(new.note)
    .bind(new.actor_kind.as_str())
    .bind(new.actor_id)
    .bind(new.acknowledged_at)
    .bind(now)
    .execute(&mut **tx)
    .await?;

    let sql = format!("{ACK_SELECT} WHERE pa.id = $1");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_one(&mut **tx)
        .await?;
    ack_from_row(&row)
}

/// Lists all provider acknowledgements for one imported transaction, newest first.
pub async fn list_acknowledgements_for_transaction(
    tx: &mut Tx,
    imported_transaction_id: Uuid,
) -> anyhow::Result<Vec<ProviderAcknowledgement>> {
    let sql =
        format!("{ACK_SELECT} WHERE pa.imported_transaction_id = $1 ORDER BY pa.acknowledged_at DESC, pa.id DESC");
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(imported_transaction_id)
        .fetch_all(&mut **tx)
        .await?;
    rows.iter().map(ack_from_row).collect()
}

/// True when the latest acknowledgement for `imported_transaction_id` already
/// matches `(provider_status, provider_amount_cents)` (used for idempotent Rails
/// imports).
pub async fn has_matching_latest_acknowledgement(
    tx: &mut Tx,
    imported_transaction_id: Uuid,
    provider_status: &str,
    provider_amount_cents: Option<Cents>,
) -> anyhow::Result<bool> {
    let row = sqlx::query(
        "SELECT provider_status, provider_amount_cents
         FROM provider_acknowledgements
         WHERE imported_transaction_id = $1
         ORDER BY acknowledged_at DESC, id DESC
         LIMIT 1",
    )
    .bind(imported_transaction_id)
    .fetch_optional(&mut **tx)
    .await?;

    Ok(row.is_some_and(|r| {
        let status: &str = r.get("provider_status");
        let amount: Option<i64> = r.get("provider_amount_cents");
        status == provider_status && amount.map(Cents) == provider_amount_cents
    }))
}

// ── Feed health query loaders ────────────────────────────────────────────────

/// Loads mapped feed accounts that have a stored provider balance along with
/// their GL net balance (`debit - credit` under VisiBooks' single posted+reversed
/// inclusion rule) and pending inbox sum.
pub async fn load_balance_drift_inputs(tx: &mut Tx) -> anyhow::Result<Vec<BalanceDriftFeedInput>> {
    let rows = sqlx::query(
        "SELECT fa.id AS feed_account_id,
                fa.name AS feed_name,
                fa.account_id,
                a.number AS account_number,
                a.name AS account_name,
                fa.balance_cents,
                fa.balance_as_of
         FROM feed_accounts fa
         JOIN accounts a ON a.id = fa.account_id
         WHERE fa.balance_cents IS NOT NULL
           AND fa.balance_as_of IS NOT NULL
           AND fa.account_id IS NOT NULL
         ORDER BY fa.name ASC, fa.id ASC",
    )
    .fetch_all(&mut **tx)
    .await?;

    if rows.is_empty() {
        return Ok(Vec::new());
    }

    let balances = journal::account_balances(tx, None).await?;
    let pending_rows = sqlx::query(
        "SELECT feed_account_id, COALESCE(SUM(amount_cents), 0)::bigint AS pending_cents
         FROM imported_transactions
         WHERE status = 'pending'
         GROUP BY feed_account_id",
    )
    .fetch_all(&mut **tx)
    .await?;
    let pending_by_feed: HashMap<Uuid, Cents> = pending_rows
        .into_iter()
        .map(|r| (r.get("feed_account_id"), Cents(r.get("pending_cents"))))
        .collect();

    Ok(rows
        .into_iter()
        .map(|r| {
            let feed_account_id: Uuid = r.get("feed_account_id");
            let account_id: Uuid = r.get("account_id");
            let book_balance = balances.get(&account_id).map_or(Cents::ZERO, |t| t.net_debit());
            let pending_sum = pending_by_feed.get(&feed_account_id).copied().unwrap_or(Cents::ZERO);
            BalanceDriftFeedInput {
                feed_account_id,
                feed_name: r.get("feed_name"),
                account_id,
                account_number: r.get("account_number"),
                account_name: r.get("account_name"),
                provider_balance: Cents(r.get("balance_cents")),
                balance_as_of: r.get("balance_as_of"),
                book_balance,
                pending_sum,
            }
        })
        .collect())
}

/// Loads feed accounts with optional mapped GL account metadata and
/// `balance_error` for `balance_check_unavailable`.
pub async fn load_balance_check_unavailable_inputs(tx: &mut Tx) -> anyhow::Result<Vec<BalanceCheckUnavailableInput>> {
    let rows = sqlx::query(
        "SELECT fa.id AS feed_account_id,
                fa.name AS feed_name,
                fa.account_id,
                a.number AS account_number,
                a.name AS account_name,
                fa.balance_error
         FROM feed_accounts fa
         LEFT JOIN accounts a ON a.id = fa.account_id
         WHERE fa.balance_error IS NOT NULL
         ORDER BY fa.name ASC, fa.id ASC",
    )
    .fetch_all(&mut **tx)
    .await?;

    Ok(rows
        .into_iter()
        .map(|r| BalanceCheckUnavailableInput {
            feed_account_id: r.get("feed_account_id"),
            feed_name: r.get("feed_name"),
            account_id: r.get("account_id"),
            account_number: r.get("account_number"),
            account_name: r.get("account_name"),
            balance_error: r.get("balance_error"),
        })
        .collect())
}

/// Loads all connections for the company for `disconnected_feed`.
pub async fn load_connection_health_inputs(tx: &mut Tx) -> anyhow::Result<Vec<ConnectionHealthInput>> {
    let conns = connections::list_connections(tx, None, None).await?;
    Ok(conns
        .into_iter()
        .map(|c| ConnectionHealthInput {
            connection_id: c.id,
            name: c.name,
            provider: c.provider,
            status: c.status,
            last_synced_at: c.last_synced_at,
            last_error: c.last_error,
        })
        .collect())
}

/// Returns the set of GL account IDs that currently have at least one mapped feed.
pub async fn load_fed_account_ids(tx: &mut Tx) -> anyhow::Result<HashSet<Uuid>> {
    let rows = sqlx::query("SELECT DISTINCT account_id FROM feed_accounts WHERE account_id IS NOT NULL")
        .fetch_all(&mut **tx)
        .await?;
    Ok(rows.into_iter().map(|r| r.get("account_id")).collect())
}

/// Loads up to the 40 most recent distinct posting dates per feed account for
/// `feeds_are_current`.
pub async fn load_feed_cadence_inputs(tx: &mut Tx) -> anyhow::Result<Vec<FeedCadenceInput>> {
    let feeds = sqlx::query("SELECT id, name FROM feed_accounts ORDER BY name ASC, id ASC")
        .fetch_all(&mut **tx)
        .await?;
    if feeds.is_empty() {
        return Ok(Vec::new());
    }

    let date_rows = sqlx::query(
        "WITH distinct_dates AS (
             SELECT feed_account_id,
                    posted_on,
                    ROW_NUMBER() OVER (PARTITION BY feed_account_id ORDER BY posted_on DESC) AS rn
             FROM (
                 SELECT DISTINCT feed_account_id, posted_on
                 FROM imported_transactions
             ) d
         )
         SELECT feed_account_id, posted_on
         FROM distinct_dates
         WHERE rn <= $1
         ORDER BY feed_account_id, posted_on DESC",
    )
    .bind(CADENCE_MAX_DATES as i64)
    .fetch_all(&mut **tx)
    .await?;

    let mut dates_by_feed: HashMap<Uuid, Vec<NaiveDate>> = HashMap::new();
    for r in date_rows {
        dates_by_feed
            .entry(r.get("feed_account_id"))
            .or_default()
            .push(r.get("posted_on"));
    }

    Ok(feeds
        .into_iter()
        .map(|r| {
            let feed_account_id: Uuid = r.get("id");
            FeedCadenceInput {
                feed_account_id,
                name: r.get("name"),
                distinct_dates_desc: dates_by_feed.remove(&feed_account_id).unwrap_or_default(),
            }
        })
        .collect())
}

/// Loads pending imported transactions dated strictly before `ledger_start_date`.
pub async fn load_pre_ledger_pending_rows(
    tx: &mut Tx,
    ledger_start_date: NaiveDate,
) -> anyhow::Result<Vec<PreLedgerPendingRow>> {
    let rows = sqlx::query(
        "SELECT feed_account_id, posted_on
         FROM imported_transactions
         WHERE status = 'pending'
           AND posted_on < $1",
    )
    .bind(ledger_start_date)
    .fetch_all(&mut **tx)
    .await?;

    Ok(rows
        .into_iter()
        .map(|r| PreLedgerPendingRow {
            feed_account_id: r.get("feed_account_id"),
            posted_on: r.get("posted_on"),
        })
        .collect())
}

/// Loads non-pending, non-ignored imported transactions that carry a provider
/// `"status"` in `raw_payload`, joined with their latest acknowledgement (if any).
pub async fn load_provider_agreement_rows(tx: &mut Tx) -> anyhow::Result<Vec<ProviderAgreementRow>> {
    let rows = sqlx::query(
        "SELECT t.id,
                t.feed_account_id,
                t.posted_on,
                t.description,
                t.amount_cents,
                t.status,
                t.raw_payload,
                ack.provider_status AS latest_ack_status,
                ack.provider_amount_cents AS latest_ack_amount_cents
         FROM imported_transactions t
         LEFT JOIN LATERAL (
             SELECT pa.provider_status, pa.provider_amount_cents
             FROM provider_acknowledgements pa
             WHERE pa.imported_transaction_id = t.id
             ORDER BY pa.acknowledged_at DESC, pa.id DESC
             LIMIT 1
         ) ack ON true
         WHERE t.status NOT IN ('pending', 'ignored')
           AND t.raw_payload ? 'status'
         ORDER BY t.posted_on DESC, t.id ASC",
    )
    .fetch_all(&mut **tx)
    .await?;

    rows.into_iter()
        .map(|r| {
            let raw_status: &str = r.get("status");
            let status = TransactionStatus::parse(raw_status)
                .ok_or_else(|| anyhow::anyhow!("invalid imported_transactions.status: {raw_status}"))?;
            Ok(ProviderAgreementRow {
                id: r.get("id"),
                feed_account_id: r.get("feed_account_id"),
                posted_on: r.get("posted_on"),
                description: r.get("description"),
                amount_cents: Cents(r.get("amount_cents")),
                status,
                raw_payload: r.get("raw_payload"),
                latest_ack_status: r.get("latest_ack_status"),
                latest_ack_amount_cents: r.get::<Option<i64>, _>("latest_ack_amount_cents").map(Cents),
            })
        })
        .collect()
}

/// Loads inputs required for `evaluate_stale_feeds`: mapped feed accounts (with
/// GL account active flag and connection status), the latest `posted_on` per
/// feed across all rows, and pending unlinked rows for cross-feed keyword hints.
pub async fn load_stale_feeds_inputs(
    tx: &mut Tx,
) -> anyhow::Result<(
    Vec<StaleFeedCandidate>,
    HashMap<Uuid, NaiveDate>,
    Vec<PendingRowHintInput>,
)> {
    let max_rows = sqlx::query(
        "SELECT feed_account_id, MAX(posted_on) AS last_posted_on
         FROM imported_transactions
         GROUP BY feed_account_id",
    )
    .fetch_all(&mut **tx)
    .await?;
    let last_by_feed: HashMap<Uuid, NaiveDate> = max_rows
        .into_iter()
        .filter_map(|r| {
            let last: Option<NaiveDate> = r.get("last_posted_on");
            last.map(|d| (r.get("feed_account_id"), d))
        })
        .collect();

    let feed_rows = sqlx::query(
        "SELECT fa.id AS feed_account_id,
                fa.connection_id,
                fa.account_id,
                a.name AS account_name,
                fa.name AS feed_name,
                a.active AS account_active,
                c.status AS connection_status
         FROM feed_accounts fa
         JOIN accounts a ON a.id = fa.account_id
         JOIN connections c ON c.id = fa.connection_id
         WHERE fa.account_id IS NOT NULL
         ORDER BY a.name ASC, fa.id ASC",
    )
    .fetch_all(&mut **tx)
    .await?;

    let mut candidates = Vec::with_capacity(feed_rows.len());
    for r in feed_rows {
        let raw_status: &str = r.get("connection_status");
        let connection_status = ConnectionStatus::parse(raw_status)
            .ok_or_else(|| anyhow::anyhow!("invalid connections.status: {raw_status}"))?;
        candidates.push(StaleFeedCandidate {
            feed_account_id: r.get("feed_account_id"),
            connection_id: r.get("connection_id"),
            account_id: r.get("account_id"),
            account_name: r.get("account_name"),
            feed_name: r.get("feed_name"),
            account_active: r.get("account_active"),
            connection_status,
        });
    }

    let pending_rows = sqlx::query(
        "SELECT id, feed_account_id, description
         FROM imported_transactions
         WHERE status = 'pending'
           AND journal_entry_id IS NULL
         ORDER BY posted_on DESC, id ASC",
    )
    .fetch_all(&mut **tx)
    .await?
    .into_iter()
    .map(|r| PendingRowHintInput {
        id: r.get("id"),
        feed_account_id: r.get("feed_account_id"),
        description: r.get("description"),
    })
    .collect();

    Ok((candidates, last_by_feed, pending_rows))
}
