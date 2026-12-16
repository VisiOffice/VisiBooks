//! Bank connections, encrypted credential blobs, and feed accounts storage.
//!
//! Every company-owned query runs inside a company-scoped [`Tx`] protected by
//! forced row-level security. Cross-company global uniqueness of
//! `(provider, external_account_id)` is enforced by the `feed_account_links`
//! registry table and transaction-scoped advisory lock in the database trigger.

use std::collections::{BTreeMap, HashMap};
use std::fmt;

use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::Value;
use sqlx::{Acquire, Row};
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::connection::{ConnectionStatus, FeedAccountKind, Provider};

use crate::import::UpsertOutcome;
use crate::{Tx, new_id};

/// Metadata for a bank/card connection. Never contains credentials.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Connection {
    pub id: Uuid,
    pub name: String,
    pub provider: Provider,
    pub status: ConnectionStatus,
    pub external_ref: Option<String>,
    pub last_synced_at: Option<DateTime<Utc>>,
    pub last_error: Option<String>,
    pub features: BTreeMap<String, bool>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// One external bank/card account belonging to a [`Connection`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FeedAccount {
    pub id: Uuid,
    pub connection_id: Uuid,
    pub external_account_id: String,
    pub account_id: Option<Uuid>,
    pub name: String,
    pub kind: FeedAccountKind,
    pub mask: Option<String>,
    pub currency: String,
    pub balance_cents: Option<Cents>,
    pub balance_as_of: Option<DateTime<Utc>>,
    pub balance_error: Option<String>,
    pub reconnected_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

const CONNECTION_COLS: &str = "id, name, provider, status, external_ref, last_synced_at, \
     last_error, features, created_at, updated_at";

const FEED_ACCOUNT_COLS: &str = "id, connection_id, external_account_id, account_id, name, \
     kind, mask, currency, balance_cents, balance_as_of, balance_error, reconnected_at, \
     created_at, updated_at";

fn features_from_json(value: Value) -> anyhow::Result<BTreeMap<String, bool>> {
    let obj = value
        .as_object()
        .ok_or_else(|| anyhow::anyhow!("connections.features is not a JSON object"))?;
    let mut out = BTreeMap::new();
    for (k, v) in obj {
        if let Some(b) = v.as_bool() {
            out.insert(k.clone(), b);
        }
    }
    Ok(out)
}

fn connection_from_row(r: &sqlx::postgres::PgRow) -> anyhow::Result<Connection> {
    let raw_provider: &str = r.get("provider");
    let provider =
        Provider::parse(raw_provider).ok_or_else(|| anyhow::anyhow!("invalid provider in db: {raw_provider}"))?;
    let raw_status: &str = r.get("status");
    let status = ConnectionStatus::parse(raw_status)
        .ok_or_else(|| anyhow::anyhow!("invalid connection status in db: {raw_status}"))?;
    let features = features_from_json(r.get("features"))?;

    Ok(Connection {
        id: r.get("id"),
        name: r.get("name"),
        provider,
        status,
        external_ref: r.get("external_ref"),
        last_synced_at: r.get("last_synced_at"),
        last_error: r.get("last_error"),
        features,
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
    })
}

fn feed_account_from_row(r: &sqlx::postgres::PgRow) -> anyhow::Result<FeedAccount> {
    let raw_kind: &str = r.get("kind");
    let kind = FeedAccountKind::parse(raw_kind)
        .ok_or_else(|| anyhow::anyhow!("invalid feed_account kind in db: {raw_kind}"))?;

    Ok(FeedAccount {
        id: r.get("id"),
        connection_id: r.get("connection_id"),
        external_account_id: r.get("external_account_id"),
        account_id: r.get("account_id"),
        name: r.get("name"),
        kind,
        mask: r.get("mask"),
        currency: r.get("currency"),
        balance_cents: r.get::<Option<i64>, _>("balance_cents").map(Cents),
        balance_as_of: r.get("balance_as_of"),
        balance_error: r.get("balance_error"),
        reconnected_at: r.get("reconnected_at"),
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
    })
}

#[derive(Debug)]
pub enum WriteError {
    DuplicateExternalRef,
    DuplicateCsvConnection,
    DuplicateExternalAccountInConnection,
    ExternalAccountAlreadyLinked,
    AccountNotInCompany,
    AccountTypeMismatch,
    Db(anyhow::Error),
}

impl fmt::Display for WriteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WriteError::DuplicateExternalRef => f.write_str("a connection with this external_ref already exists"),
            WriteError::DuplicateCsvConnection => f.write_str("company already has a CSV connection"),
            WriteError::DuplicateExternalAccountInConnection => {
                f.write_str("this external account is already linked to this connection")
            }
            WriteError::ExternalAccountAlreadyLinked => {
                f.write_str("this provider account is already linked to another feed")
            }
            WriteError::AccountNotInCompany => f.write_str("GL account does not belong to this company"),
            WriteError::AccountTypeMismatch => f.write_str("GL account type does not match feed account kind"),
            WriteError::Db(e) => fmt::Display::fmt(e, f),
        }
    }
}

impl std::error::Error for WriteError {}

fn map_sqlx_err(e: sqlx::Error) -> WriteError {
    if let sqlx::Error::Database(ref db_err) = e {
        match db_err.code().as_deref() {
            Some("23505") => match db_err.constraint() {
                Some("connections_company_external_ref_unique") => return WriteError::DuplicateExternalRef,
                Some("connections_one_csv_per_company") => return WriteError::DuplicateCsvConnection,
                Some("feed_accounts_connection_external_unique") => {
                    return WriteError::DuplicateExternalAccountInConnection;
                }
                Some("feed_account_links_pkey") => return WriteError::ExternalAccountAlreadyLinked,
                _ => {}
            },
            Some("23503") if db_err.constraint() == Some("feed_accounts_account_fk") => {
                return WriteError::AccountNotInCompany;
            }
            Some("23514") if db_err.constraint() == Some("feed_accounts_kind_account_type") => {
                return WriteError::AccountTypeMismatch;
            }
            _ => {}
        }
    }
    WriteError::Db(e.into())
}

pub struct NewConnection<'a> {
    pub name: &'a str,
    pub provider: Provider,
    pub status: ConnectionStatus,
    pub external_ref: Option<&'a str>,
    pub features: &'a BTreeMap<String, bool>,
}

pub struct NewFeedAccount<'a> {
    pub connection_id: Uuid,
    pub external_account_id: &'a str,
    pub account_id: Option<Uuid>,
    pub name: &'a str,
    pub kind: FeedAccountKind,
    pub mask: Option<&'a str>,
    pub currency: &'a str,
}

/// Lists connections for the current company ordered by name.
pub async fn list_connections(
    tx: &mut Tx,
    provider: Option<Provider>,
    status: Option<ConnectionStatus>,
) -> anyhow::Result<Vec<Connection>> {
    let sql = format!(
        "SELECT {CONNECTION_COLS} FROM connections \
         WHERE ($1::text IS NULL OR provider = $1) \
           AND ($2::text IS NULL OR status = $2) \
         ORDER BY name ASC, id ASC"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(provider.map(Provider::as_str))
        .bind(status.map(ConnectionStatus::as_str))
        .fetch_all(&mut **tx)
        .await?;
    rows.iter().map(connection_from_row).collect()
}

/// Fetches a single connection by id within the current company.
pub async fn get_connection(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<Connection>> {
    let sql = format!("SELECT {CONNECTION_COLS} FROM connections WHERE id = $1");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(connection_from_row).transpose()
}

/// Finds the company's single CSV connection, if one exists.
pub async fn find_csv_connection(tx: &mut Tx) -> anyhow::Result<Option<Connection>> {
    let sql = format!("SELECT {CONNECTION_COLS} FROM connections WHERE provider = 'csv' LIMIT 1");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql)).fetch_optional(&mut **tx).await?;
    row.as_ref().map(connection_from_row).transpose()
}

/// Creates a new connection in the current company.
pub async fn create_connection(
    tx: &mut Tx,
    company_id: Uuid,
    new: &NewConnection<'_>,
    now: DateTime<Utc>,
) -> Result<Connection, WriteError> {
    let id = new_id();
    let features = serde_json::to_value(new.features).map_err(|e| WriteError::Db(e.into()))?;
    let sql = format!(
        "INSERT INTO connections (id, company_id, name, provider, status, external_ref, features, created_at, updated_at) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $8) \
         RETURNING {CONNECTION_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(company_id)
        .bind(new.name)
        .bind(new.provider.as_str())
        .bind(new.status.as_str())
        .bind(new.external_ref)
        .bind(features)
        .bind(now)
        .fetch_one(&mut **tx)
        .await
        .map_err(map_sqlx_err)?;
    connection_from_row(&row).map_err(WriteError::Db)
}

/// Replaces `connections.features` with the pre-merged map.
pub async fn update_features(
    tx: &mut Tx,
    id: Uuid,
    features: &BTreeMap<String, bool>,
    now: DateTime<Utc>,
) -> anyhow::Result<Option<Connection>> {
    let json_features = serde_json::to_value(features)?;
    let sql = format!(
        "UPDATE connections SET features = $2, updated_at = $3 \
         WHERE id = $1 \
         RETURNING {CONNECTION_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(json_features)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(connection_from_row).transpose()
}

/// Marks a connection `active` and clears `last_error` (used after credential rotation).
pub async fn mark_active(tx: &mut Tx, id: Uuid, now: DateTime<Utc>) -> anyhow::Result<Option<Connection>> {
    let sql = format!(
        "UPDATE connections SET status = 'active', last_error = NULL, updated_at = $2 \
         WHERE id = $1 \
         RETURNING {CONNECTION_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(connection_from_row).transpose()
}

/// Deletes a connection (cascades to `connection_credentials`, `feed_accounts`,
/// and `feed_account_links`).
pub async fn delete_connection(tx: &mut Tx, id: Uuid) -> anyhow::Result<bool> {
    let r = sqlx::query("DELETE FROM connections WHERE id = $1")
        .bind(id)
        .execute(&mut **tx)
        .await?;
    Ok(r.rows_affected() == 1)
}

/// Whether this connection has any imported bank/card transactions.
pub async fn has_imported_transactions(tx: &mut Tx, connection_id: Uuid) -> anyhow::Result<bool> {
    let row = sqlx::query(
        "SELECT EXISTS (
             SELECT 1
             FROM imported_transactions
             WHERE connection_id = $1
         ) AS found",
    )
    .bind(connection_id)
    .fetch_one(&mut **tx)
    .await?;
    Ok(row.get("found"))
}

// ── Encrypted credential blobs ────────────────────────────────────────────────

/// Loads the encrypted credential blob for `connection_id`, if stored.
pub async fn get_credentials_ciphertext(tx: &mut Tx, connection_id: Uuid) -> anyhow::Result<Option<Vec<u8>>> {
    let row = sqlx::query("SELECT ciphertext FROM connection_credentials WHERE connection_id = $1")
        .bind(connection_id)
        .fetch_optional(&mut **tx)
        .await?;
    Ok(row.map(|r| r.get("ciphertext")))
}

/// Inserts or replaces the encrypted credential blob for `connection_id`.
pub async fn upsert_credentials_ciphertext(
    tx: &mut Tx,
    company_id: Uuid,
    connection_id: Uuid,
    ciphertext: &[u8],
    now: DateTime<Utc>,
) -> anyhow::Result<()> {
    sqlx::query(
        "INSERT INTO connection_credentials (connection_id, company_id, ciphertext, created_at, updated_at)
         VALUES ($1, $2, $3, $4, $4)
         ON CONFLICT (connection_id) DO UPDATE
             SET ciphertext = EXCLUDED.ciphertext,
                 updated_at = EXCLUDED.updated_at",
    )
    .bind(connection_id)
    .bind(company_id)
    .bind(ciphertext)
    .bind(now)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

// ── Feed accounts ─────────────────────────────────────────────────────────────

/// Lists feed accounts belonging to `connection_id`, ordered by name then id.
pub async fn list_feed_accounts_for_connection(tx: &mut Tx, connection_id: Uuid) -> anyhow::Result<Vec<FeedAccount>> {
    let sql = format!(
        "SELECT {FEED_ACCOUNT_COLS} FROM feed_accounts \
         WHERE connection_id = $1 \
         ORDER BY name ASC, id ASC"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(connection_id)
        .fetch_all(&mut **tx)
        .await?;
    rows.iter().map(feed_account_from_row).collect()
}

/// Batches feed account lookup for a set of connection IDs.
pub async fn list_feed_accounts_for_connections(
    tx: &mut Tx,
    connection_ids: &[Uuid],
) -> anyhow::Result<HashMap<Uuid, Vec<FeedAccount>>> {
    if connection_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let sql = format!(
        "SELECT {FEED_ACCOUNT_COLS} FROM feed_accounts \
         WHERE connection_id = ANY($1) \
         ORDER BY name ASC, id ASC"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(connection_ids)
        .fetch_all(&mut **tx)
        .await?;
    let mut grouped: HashMap<Uuid, Vec<FeedAccount>> = HashMap::new();
    for row in &rows {
        let fa = feed_account_from_row(row)?;
        grouped.entry(fa.connection_id).or_default().push(fa);
    }
    Ok(grouped)
}

/// Fetches a single feed account by id within the current company.
pub async fn get_feed_account(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<FeedAccount>> {
    let sql = format!("SELECT {FEED_ACCOUNT_COLS} FROM feed_accounts WHERE id = $1");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(feed_account_from_row).transpose()
}

/// Finds a feed account by `(connection_id, external_account_id)` within the current company.
pub async fn find_feed_account_by_external_id(
    tx: &mut Tx,
    connection_id: Uuid,
    external_account_id: &str,
) -> anyhow::Result<Option<FeedAccount>> {
    let sql = format!(
        "SELECT {FEED_ACCOUNT_COLS} FROM feed_accounts \
         WHERE connection_id = $1 AND external_account_id = $2"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(connection_id)
        .bind(external_account_id)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(feed_account_from_row).transpose()
}

/// Inserts a new feed account. Enforces same-company connection/account FKs,
/// bank->asset / credit_card->liability type match, and global cross-company
/// uniqueness via advisory lock + `feed_account_links`.
pub async fn create_feed_account(
    tx: &mut Tx,
    company_id: Uuid,
    new: &NewFeedAccount<'_>,
    now: DateTime<Utc>,
) -> Result<FeedAccount, WriteError> {
    let id = new_id();
    let sql = format!(
        "INSERT INTO feed_accounts (
             id, company_id, connection_id, external_account_id, account_id,
             name, kind, mask, currency, created_at, updated_at
         )
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $10)
         RETURNING {FEED_ACCOUNT_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(company_id)
        .bind(new.connection_id)
        .bind(new.external_account_id)
        .bind(new.account_id)
        .bind(new.name)
        .bind(new.kind.as_str())
        .bind(new.mask)
        .bind(new.currency)
        .bind(now)
        .fetch_one(&mut **tx)
        .await
        .map_err(map_sqlx_err)?;
    feed_account_from_row(&row).map_err(WriteError::Db)
}

/// Maps a feed account to `account_id` (or unmaps when `None`).
pub async fn map_feed_account(
    tx: &mut Tx,
    id: Uuid,
    account_id: Option<Uuid>,
    now: DateTime<Utc>,
) -> Result<Option<FeedAccount>, WriteError> {
    let sql = format!(
        "UPDATE feed_accounts SET account_id = $2, updated_at = $3 \
         WHERE id = $1 \
         RETURNING {FEED_ACCOUNT_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(account_id)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await
        .map_err(map_sqlx_err)?;
    row.as_ref()
        .map(feed_account_from_row)
        .transpose()
        .map_err(WriteError::Db)
}

/// Whether `account_id` has any lines on posted or reversed journal entries.
pub async fn account_has_posted_lines(tx: &mut Tx, account_id: Uuid) -> anyhow::Result<bool> {
    let row = sqlx::query(
        "SELECT EXISTS (
             SELECT 1
             FROM journal_lines jl
             JOIN journal_entries je ON je.id = jl.journal_entry_id
             WHERE jl.account_id = $1
               AND je.status IN ('posted', 'reversed')
         ) AS found",
    )
    .bind(account_id)
    .fetch_one(&mut **tx)
    .await?;
    Ok(row.get("found"))
}

// ── Rails import upserts ──────────────────────────────────────────────────────

pub struct ImportConnection<'a> {
    pub name: &'a str,
    pub provider: Provider,
    pub status: ConnectionStatus,
    pub external_ref: Option<&'a str>,
    pub last_synced_at: Option<DateTime<Utc>>,
    pub last_error: Option<&'a str>,
    pub features: &'a BTreeMap<String, bool>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Inserts or updates an imported Rails `books_connections` row inside a
/// savepoint so constraint violations roll back only this row. Never writes
/// credentials.
pub async fn upsert_connection_for_import(
    tx: &mut Tx,
    company_id: Uuid,
    existing_id: Option<Uuid>,
    imp: &ImportConnection<'_>,
) -> Result<(Connection, UpsertOutcome), WriteError> {
    let mut sp = tx.begin().await.map_err(|e| WriteError::Db(e.into()))?;
    let features_json = serde_json::to_value(imp.features).map_err(|e| WriteError::Db(e.into()))?;

    if let Some(id) = existing_id {
        let sel = format!("SELECT {CONNECTION_COLS} FROM connections WHERE id = $1");
        let existing = sqlx::query(sqlx::AssertSqlSafe(sel))
            .bind(id)
            .fetch_optional(&mut *sp)
            .await
            .map_err(map_sqlx_err)?;
        if let Some(row) = existing {
            let current = connection_from_row(&row).map_err(WriteError::Db)?;
            if current.name == imp.name
                && current.status == imp.status
                && current.external_ref.as_deref() == imp.external_ref
                && current.last_synced_at == imp.last_synced_at
                && current.last_error.as_deref() == imp.last_error
                && current.features == *imp.features
            {
                sp.commit().await.map_err(|e| WriteError::Db(e.into()))?;
                return Ok((current, UpsertOutcome::Unchanged));
            }
            let upd = format!(
                "UPDATE connections SET
                     name = $2,
                     status = $3,
                     external_ref = $4,
                     last_synced_at = $5,
                     last_error = $6,
                     features = $7,
                     updated_at = $8
                 WHERE id = $1
                 RETURNING {CONNECTION_COLS}"
            );
            let updated_row = sqlx::query(sqlx::AssertSqlSafe(upd))
                .bind(id)
                .bind(imp.name)
                .bind(imp.status.as_str())
                .bind(imp.external_ref)
                .bind(imp.last_synced_at)
                .bind(imp.last_error)
                .bind(&features_json)
                .bind(imp.updated_at)
                .fetch_one(&mut *sp)
                .await
                .map_err(map_sqlx_err)?;
            let updated = connection_from_row(&updated_row).map_err(WriteError::Db)?;
            sp.commit().await.map_err(|e| WriteError::Db(e.into()))?;
            return Ok((updated, UpsertOutcome::Updated));
        }
    }

    let id = existing_id.unwrap_or_else(new_id);
    let ins = format!(
        "INSERT INTO connections (
             id, company_id, name, provider, status, external_ref,
             last_synced_at, last_error, features, created_at, updated_at
         )
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)
         RETURNING {CONNECTION_COLS}"
    );
    let inserted_row = sqlx::query(sqlx::AssertSqlSafe(ins))
        .bind(id)
        .bind(company_id)
        .bind(imp.name)
        .bind(imp.provider.as_str())
        .bind(imp.status.as_str())
        .bind(imp.external_ref)
        .bind(imp.last_synced_at)
        .bind(imp.last_error)
        .bind(&features_json)
        .bind(imp.created_at)
        .bind(imp.updated_at)
        .fetch_one(&mut *sp)
        .await
        .map_err(map_sqlx_err)?;
    let inserted = connection_from_row(&inserted_row).map_err(WriteError::Db)?;
    sp.commit().await.map_err(|e| WriteError::Db(e.into()))?;
    Ok((inserted, UpsertOutcome::Inserted))
}

pub struct ImportFeedAccount<'a> {
    pub connection_id: Uuid,
    pub external_account_id: &'a str,
    pub account_id: Option<Uuid>,
    pub name: &'a str,
    pub kind: FeedAccountKind,
    pub mask: Option<&'a str>,
    pub currency: &'a str,
    pub balance_cents: Option<Cents>,
    pub balance_as_of: Option<DateTime<Utc>>,
    pub balance_error: Option<&'a str>,
    pub reconnected_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Inserts or updates an imported Rails `books_feed_accounts` row inside a
/// savepoint so constraint violations roll back only this row.
pub async fn upsert_feed_account_for_import(
    tx: &mut Tx,
    company_id: Uuid,
    existing_id: Option<Uuid>,
    imp: &ImportFeedAccount<'_>,
) -> Result<(FeedAccount, UpsertOutcome), WriteError> {
    let mut sp = tx.begin().await.map_err(|e| WriteError::Db(e.into()))?;

    if let Some(id) = existing_id {
        let sel = format!("SELECT {FEED_ACCOUNT_COLS} FROM feed_accounts WHERE id = $1");
        let existing = sqlx::query(sqlx::AssertSqlSafe(sel))
            .bind(id)
            .fetch_optional(&mut *sp)
            .await
            .map_err(map_sqlx_err)?;
        if let Some(row) = existing {
            let current = feed_account_from_row(&row).map_err(WriteError::Db)?;
            if current.connection_id == imp.connection_id
                && current.external_account_id == imp.external_account_id
                && current.account_id == imp.account_id
                && current.name == imp.name
                && current.kind == imp.kind
                && current.mask.as_deref() == imp.mask
                && current.currency == imp.currency
                && current.balance_cents == imp.balance_cents
                && current.balance_as_of == imp.balance_as_of
                && current.balance_error.as_deref() == imp.balance_error
                && current.reconnected_at == imp.reconnected_at
            {
                sp.commit().await.map_err(|e| WriteError::Db(e.into()))?;
                return Ok((current, UpsertOutcome::Unchanged));
            }
            let upd = format!(
                "UPDATE feed_accounts SET
                     connection_id = $2,
                     external_account_id = $3,
                     account_id = $4,
                     name = $5,
                     kind = $6,
                     mask = $7,
                     currency = $8,
                     balance_cents = $9,
                     balance_as_of = $10,
                     balance_error = $11,
                     reconnected_at = $12,
                     updated_at = $13
                 WHERE id = $1
                 RETURNING {FEED_ACCOUNT_COLS}"
            );
            let updated_row = sqlx::query(sqlx::AssertSqlSafe(upd))
                .bind(id)
                .bind(imp.connection_id)
                .bind(imp.external_account_id)
                .bind(imp.account_id)
                .bind(imp.name)
                .bind(imp.kind.as_str())
                .bind(imp.mask)
                .bind(imp.currency)
                .bind(imp.balance_cents.map(|c| c.0))
                .bind(imp.balance_as_of)
                .bind(imp.balance_error)
                .bind(imp.reconnected_at)
                .bind(imp.updated_at)
                .fetch_one(&mut *sp)
                .await
                .map_err(map_sqlx_err)?;
            let updated = feed_account_from_row(&updated_row).map_err(WriteError::Db)?;
            sp.commit().await.map_err(|e| WriteError::Db(e.into()))?;
            return Ok((updated, UpsertOutcome::Updated));
        }
    }

    let id = existing_id.unwrap_or_else(new_id);
    let ins = format!(
        "INSERT INTO feed_accounts (
             id, company_id, connection_id, external_account_id, account_id,
             name, kind, mask, currency, balance_cents, balance_as_of,
             balance_error, reconnected_at, created_at, updated_at
         )
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15)
         RETURNING {FEED_ACCOUNT_COLS}"
    );
    let inserted_row = sqlx::query(sqlx::AssertSqlSafe(ins))
        .bind(id)
        .bind(company_id)
        .bind(imp.connection_id)
        .bind(imp.external_account_id)
        .bind(imp.account_id)
        .bind(imp.name)
        .bind(imp.kind.as_str())
        .bind(imp.mask)
        .bind(imp.currency)
        .bind(imp.balance_cents.map(|c| c.0))
        .bind(imp.balance_as_of)
        .bind(imp.balance_error)
        .bind(imp.reconnected_at)
        .bind(imp.created_at)
        .bind(imp.updated_at)
        .fetch_one(&mut *sp)
        .await
        .map_err(map_sqlx_err)?;
    let inserted = feed_account_from_row(&inserted_row).map_err(WriteError::Db)?;
    sp.commit().await.map_err(|e| WriteError::Db(e.into()))?;
    Ok((inserted, UpsertOutcome::Inserted))
}

/// True if the current company has at least one bank/card connection (any status or provider).
pub async fn has_any(tx: &mut Tx) -> anyhow::Result<bool> {
    let row = sqlx::query("SELECT EXISTS (SELECT 1 FROM connections) AS found")
        .fetch_one(&mut **tx)
        .await?;
    Ok(row.get("found"))
}
