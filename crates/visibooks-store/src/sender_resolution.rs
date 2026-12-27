//! Storage and resolution for learned vendor sender addresses and per-company
//! forwarders (#101).
//!
//! All queries on `contact_sender_addresses`, `sender_forwarders`, and
//! `contacts` run inside a company-scoped [`Tx`] protected by forced RLS.

use chrono::{DateTime, Utc};
use serde::Serialize;
use sqlx::Row;
use uuid::Uuid;
use visibooks_domain::sender_resolution::{ForwarderSource, SenderResolution, normalize_sender_address};

use crate::import::UpsertOutcome;
use crate::{Tx, new_id};

/// One learned sender email address attached to a vendor contact.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LearnedSenderAddress {
    pub id: Uuid,
    pub contact_id: Uuid,
    pub address: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// One per-company forwarder address that never resolves to a single vendor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SenderForwarder {
    pub id: Uuid,
    pub address: String,
    pub source: ForwarderSource,
    pub note: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

fn learned_from_row(r: &sqlx::postgres::PgRow) -> LearnedSenderAddress {
    LearnedSenderAddress {
        id: r.get("id"),
        contact_id: r.get("contact_id"),
        address: r.get("address"),
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
    }
}

fn forwarder_from_row(r: &sqlx::postgres::PgRow) -> anyhow::Result<SenderForwarder> {
    let raw_source: &str = r.get("source");
    let source = ForwarderSource::parse(raw_source)
        .ok_or_else(|| anyhow::anyhow!("invalid sender_forwarders.source in db: {raw_source}"))?;
    Ok(SenderForwarder {
        id: r.get("id"),
        address: r.get("address"),
        source,
        note: r.get("note"),
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
    })
}

/// The single sender-to-vendor resolver for the current RLS-scoped company.
///
/// Rules:
/// - Normalizes `from_header` via [`normalize_sender_address`]; blank/invalid
///   values return [`SenderResolution::Unknown`].
/// - If the normalized address appears in `sender_forwarders`, returns
///   [`SenderResolution::Forwarder`].
/// - Counts distinct active (`archived_at IS NULL`) `vendor`/`both` contacts
///   whose `email` (case-insensitive) or learned `contact_sender_addresses`
///   matches the normalized address:
///   - 1 match -> [`SenderResolution::Resolved`]
///   - 2+ matches -> [`SenderResolution::Shared`]
///   - 0 matches -> [`SenderResolution::Unknown`]
pub async fn resolve(tx: &mut Tx, from_header: &str) -> anyhow::Result<SenderResolution> {
    let Some(address) = normalize_sender_address(from_header) else {
        return Ok(SenderResolution::Unknown);
    };

    if is_forwarder(tx, &address).await? {
        return Ok(SenderResolution::Forwarder);
    }

    let matched_ids: Vec<Uuid> = sqlx::query_scalar(
        "SELECT c.id
         FROM contacts c
         WHERE c.contact_type IN ('vendor', 'both')
           AND c.archived_at IS NULL
           AND (
               lower(btrim(c.email)) = $1
               OR EXISTS (
                   SELECT 1
                   FROM contact_sender_addresses csa
                   WHERE csa.contact_id = c.id
                     AND csa.address = $1
               )
           )
         ORDER BY c.id
         LIMIT 2",
    )
    .bind(&address)
    .fetch_all(&mut **tx)
    .await?;

    Ok(match matched_ids.as_slice() {
        [] => SenderResolution::Unknown,
        [only] => SenderResolution::Resolved(*only),
        _ => SenderResolution::Shared,
    })
}

/// True if `normalized_address` is in this company's `sender_forwarders` table.
pub async fn is_forwarder(tx: &mut Tx, normalized_address: &str) -> anyhow::Result<bool> {
    let exists: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM sender_forwarders WHERE address = $1)")
        .bind(normalized_address)
        .fetch_one(&mut **tx)
        .await?;
    Ok(exists)
}

/// True if `normalized_address` matches the email of any person holding a grant
/// on `company_id` (Rails `SenderAddresses#own_user?`).
pub async fn is_company_member_email(tx: &mut Tx, company_id: Uuid, normalized_address: &str) -> anyhow::Result<bool> {
    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS (
             SELECT 1
             FROM grants g
             JOIN people p ON p.id = g.person_id
             WHERE g.company_id = $1
               AND lower(btrim(p.email)) = $2
         )",
    )
    .bind(company_id)
    .bind(normalized_address)
    .fetch_one(&mut **tx)
    .await?;
    Ok(exists)
}

/// Serializes every writer that learns `normalized_address` in this company
/// for the rest of the transaction, so the multi-vendor forwarder count in
/// `contact.learn_sender_address` sees every committed learner (two concurrent
/// learns for different vendors would otherwise each count only their own row).
pub async fn lock_address_for_learning(tx: &mut Tx, company_id: Uuid, normalized_address: &str) -> anyhow::Result<()> {
    sqlx::query(
        "SELECT pg_advisory_xact_lock(hashtextextended('visibooks_sender_address:' || $1::text || ':' || $2, 0))",
    )
    .bind(company_id)
    .bind(normalized_address)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Inserts a learned sender address for `(company_id, contact_id, address)`.
/// Returns `Ok(None)` if the row already exists.
pub async fn insert_learned_address(
    tx: &mut Tx,
    company_id: Uuid,
    contact_id: Uuid,
    normalized_address: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<Option<LearnedSenderAddress>> {
    let id = new_id();
    let row = sqlx::query(
        "INSERT INTO contact_sender_addresses (id, company_id, contact_id, address, created_at, updated_at)
         VALUES ($1, $2, $3, $4, $5, $5)
         ON CONFLICT (company_id, address, contact_id) DO NOTHING
         RETURNING id, contact_id, address, created_at, updated_at",
    )
    .bind(id)
    .bind(company_id)
    .bind(contact_id)
    .bind(normalized_address)
    .bind(now)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(learned_from_row))
}

/// Idempotent insert for `visibooks-import-rails`.
pub async fn import_upsert_learned_address(
    tx: &mut Tx,
    company_id: Uuid,
    contact_id: Uuid,
    normalized_address: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<UpsertOutcome> {
    let inserted = insert_learned_address(tx, company_id, contact_id, normalized_address, now).await?;
    Ok(if inserted.is_some() {
        UpsertOutcome::Inserted
    } else {
        UpsertOutcome::Unchanged
    })
}

/// Counts distinct contacts in this company that have `normalized_address` as a
/// learned sender address.
pub async fn count_distinct_contacts_with_learned_address(
    tx: &mut Tx,
    normalized_address: &str,
) -> anyhow::Result<i64> {
    let n: i64 = sqlx::query_scalar(
        "SELECT COUNT(DISTINCT contact_id)::bigint
         FROM contact_sender_addresses
         WHERE address = $1",
    )
    .bind(normalized_address)
    .fetch_one(&mut **tx)
    .await?;
    Ok(n)
}

/// Lists learned sender addresses for one contact or for the entire company,
/// ordered deterministically by address then contact id.
pub async fn list_learned_addresses(
    tx: &mut Tx,
    contact_id: Option<Uuid>,
) -> anyhow::Result<Vec<LearnedSenderAddress>> {
    let rows = sqlx::query(
        "SELECT id, contact_id, address, created_at, updated_at
         FROM contact_sender_addresses
         WHERE ($1::uuid IS NULL OR contact_id = $1)
         ORDER BY address ASC, contact_id ASC, id ASC",
    )
    .bind(contact_id)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.iter().map(learned_from_row).collect())
}

/// Removes a learned sender address from a contact. Returns `true` if a row was
/// deleted.
pub async fn remove_learned_address(tx: &mut Tx, contact_id: Uuid, normalized_address: &str) -> anyhow::Result<bool> {
    let res = sqlx::query(
        "DELETE FROM contact_sender_addresses
         WHERE contact_id = $1 AND address = $2",
    )
    .bind(contact_id)
    .bind(normalized_address)
    .execute(&mut **tx)
    .await?;
    Ok(res.rows_affected() > 0)
}

/// Lists all forwarders for the current company ordered by address.
pub async fn list_forwarders(tx: &mut Tx) -> anyhow::Result<Vec<SenderForwarder>> {
    let rows = sqlx::query(
        "SELECT id, address, source, note, created_at, updated_at
         FROM sender_forwarders
         ORDER BY address ASC, id ASC",
    )
    .fetch_all(&mut **tx)
    .await?;
    rows.iter().map(forwarder_from_row).collect()
}

/// Fetches a single forwarder row by normalized address.
pub async fn get_forwarder(tx: &mut Tx, normalized_address: &str) -> anyhow::Result<Option<SenderForwarder>> {
    let row = sqlx::query(
        "SELECT id, address, source, note, created_at, updated_at
         FROM sender_forwarders
         WHERE address = $1",
    )
    .bind(normalized_address)
    .fetch_optional(&mut **tx)
    .await?;
    row.as_ref().map(forwarder_from_row).transpose()
}

/// Manually inserts a forwarder address. Returns `Ok(None)` if the address is
/// already present.
pub async fn insert_manual_forwarder(
    tx: &mut Tx,
    company_id: Uuid,
    normalized_address: &str,
    note: Option<&str>,
    now: DateTime<Utc>,
) -> anyhow::Result<Option<SenderForwarder>> {
    let id = new_id();
    let row = sqlx::query(
        "INSERT INTO sender_forwarders (id, company_id, address, source, note, created_at, updated_at)
         VALUES ($1, $2, $3, 'manual', $4, $5, $5)
         ON CONFLICT (company_id, address) DO NOTHING
         RETURNING id, address, source, note, created_at, updated_at",
    )
    .bind(id)
    .bind(company_id)
    .bind(normalized_address)
    .bind(note)
    .bind(now)
    .fetch_optional(&mut **tx)
    .await?;
    row.as_ref().map(forwarder_from_row).transpose()
}

/// Updates an existing forwarder's note (and upgrades source to `manual` if an
/// admin explicitly adds/annotates an auto-marked forwarder).
pub async fn update_forwarder_note(
    tx: &mut Tx,
    normalized_address: &str,
    note: Option<&str>,
    now: DateTime<Utc>,
) -> anyhow::Result<Option<SenderForwarder>> {
    let row = sqlx::query(
        "UPDATE sender_forwarders
         SET source = 'manual', note = $2, updated_at = $3
         WHERE address = $1
         RETURNING id, address, source, note, created_at, updated_at",
    )
    .bind(normalized_address)
    .bind(note)
    .bind(now)
    .fetch_optional(&mut **tx)
    .await?;
    row.as_ref().map(forwarder_from_row).transpose()
}

/// Automatically marks `normalized_address` as a multi-vendor forwarder if it
/// is not already in `sender_forwarders`. Returns `Some(row)` iff newly added.
pub async fn auto_mark_forwarder(
    tx: &mut Tx,
    company_id: Uuid,
    normalized_address: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<Option<SenderForwarder>> {
    let id = new_id();
    let row = sqlx::query(
        "INSERT INTO sender_forwarders (id, company_id, address, source, note, created_at, updated_at)
         VALUES ($1, $2, $3, 'auto_multi_vendor', NULL, $4, $4)
         ON CONFLICT (company_id, address) DO NOTHING
         RETURNING id, address, source, note, created_at, updated_at",
    )
    .bind(id)
    .bind(company_id)
    .bind(normalized_address)
    .bind(now)
    .fetch_optional(&mut **tx)
    .await?;
    row.as_ref().map(forwarder_from_row).transpose()
}

/// Removes a forwarder address. Returns `true` if a row was deleted.
pub async fn remove_forwarder(tx: &mut Tx, normalized_address: &str) -> anyhow::Result<bool> {
    let res = sqlx::query("DELETE FROM sender_forwarders WHERE address = $1")
        .bind(normalized_address)
        .execute(&mut **tx)
        .await?;
    Ok(res.rows_affected() > 0)
}
