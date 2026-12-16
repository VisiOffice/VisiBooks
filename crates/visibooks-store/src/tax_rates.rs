//! Tax rates storage. Every query runs inside a company-scoped [`Tx`]
//! protected by forced row-level security.

use std::fmt;

use chrono::{DateTime, Utc};
use serde::Serialize;
use sqlx::{Acquire, PgConnection, Row};
use uuid::Uuid;
use visibooks_domain::tax_rate::{self, TaxRateAccounts, TaxRateKind, TaxSide};

use crate::import::UpsertOutcome;
use crate::{Tx, new_id};

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TaxRate {
    pub id: Uuid,
    pub name: String,
    pub rate_millipercent: i32,
    pub kind: TaxRateKind,
    pub recoverable: bool,
    pub collected_account_id: Option<Uuid>,
    pub reclaimable_account_id: Option<Uuid>,
    pub is_default: bool,
    pub archived_at: Option<DateTime<Utc>>,
    pub source: Option<String>,
    pub external_id: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl TaxRate {
    pub fn is_archived(&self) -> bool {
        self.archived_at.is_some()
    }

    pub fn is_reclaimable(&self) -> bool {
        tax_rate::is_reclaimable(self.kind, self.recoverable)
    }

    /// Projection for domain posting-account helpers
    /// ([`tax_rate::sales_tax_account`], [`tax_rate::purchase_tax_account`]).
    pub fn accounts(&self) -> TaxRateAccounts {
        TaxRateAccounts {
            kind: self.kind,
            recoverable: self.recoverable,
            collected_account_id: self.collected_account_id,
            reclaimable_account_id: self.reclaimable_account_id,
        }
    }
}

const SELECT_COLS: &str = "id, name, rate_millipercent, kind, recoverable, \
     collected_account_id, reclaimable_account_id, is_default, \
     archived_at, source, external_id, created_at, updated_at";

fn from_row(r: &sqlx::postgres::PgRow) -> anyhow::Result<TaxRate> {
    let raw_kind: &str = r.get("kind");
    let kind =
        TaxRateKind::parse(raw_kind).ok_or_else(|| anyhow::anyhow!("invalid tax_rate kind in db: {raw_kind}"))?;

    Ok(TaxRate {
        id: r.get("id"),
        name: r.get("name"),
        rate_millipercent: r.get("rate_millipercent"),
        kind,
        recoverable: r.get("recoverable"),
        collected_account_id: r.get("collected_account_id"),
        reclaimable_account_id: r.get("reclaimable_account_id"),
        is_default: r.get("is_default"),
        archived_at: r.get("archived_at"),
        source: r.get("source"),
        external_id: r.get("external_id"),
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
    })
}

#[derive(Debug)]
pub enum WriteError {
    DuplicateNameRate,
    DefaultAlreadySet(TaxSide),
    DuplicateExternalId,
    Db(anyhow::Error),
}

impl fmt::Display for WriteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WriteError::DuplicateNameRate => {
                f.write_str("a tax rate with this name and rate_millipercent already exists")
            }
            WriteError::DefaultAlreadySet(side) => {
                write!(f, "another active tax rate is already the default for {side}")
            }
            WriteError::DuplicateExternalId => f.write_str("duplicate external_id for company and source"),
            WriteError::Db(e) => fmt::Display::fmt(e, f),
        }
    }
}

impl std::error::Error for WriteError {}

fn map_write_err(e: sqlx::Error) -> WriteError {
    if let sqlx::Error::Database(ref db_err) = e
        && db_err.code().as_deref() == Some("23505")
    {
        match db_err.constraint() {
            Some("tax_rates_company_name_rate_unique") => return WriteError::DuplicateNameRate,
            Some("tax_rates_default_sales_unique") => return WriteError::DefaultAlreadySet(TaxSide::Sales),
            Some("tax_rates_default_purchase_unique") => return WriteError::DefaultAlreadySet(TaxSide::Purchase),
            Some("tax_rates_company_source_external_id_unique" | "tax_rates_company_external_id_no_source_unique") => {
                return WriteError::DuplicateExternalId;
            }
            _ => {}
        }
    }
    WriteError::Db(e.into())
}

#[derive(Debug, Default)]
pub struct TaxRateFilter {
    pub side: Option<TaxSide>,
    pub include_archived: bool,
}

pub struct NewTaxRate<'a> {
    pub name: &'a str,
    pub rate_millipercent: i32,
    pub kind: TaxRateKind,
    pub recoverable: bool,
    pub collected_account_id: Option<Uuid>,
    pub reclaimable_account_id: Option<Uuid>,
    pub is_default: bool,
    pub source: Option<&'a str>,
    pub external_id: Option<&'a str>,
}

pub struct UpdateTaxRate<'a> {
    pub name: &'a str,
    pub rate_millipercent: i32,
    pub kind: TaxRateKind,
    pub recoverable: bool,
    pub collected_account_id: Option<Uuid>,
    pub reclaimable_account_id: Option<Uuid>,
    pub is_default: bool,
    pub source: Option<&'a str>,
    pub external_id: Option<&'a str>,
}

pub struct ImportTaxRate<'a> {
    pub name: &'a str,
    pub rate_millipercent: i32,
    pub kind: TaxRateKind,
    pub recoverable: bool,
    pub collected_account_id: Option<Uuid>,
    pub reclaimable_account_id: Option<Uuid>,
    pub is_default: bool,
    pub archived_at: Option<DateTime<Utc>>,
    pub source: Option<&'a str>,
    pub external_id: Option<&'a str>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Lists tax rates in the current company ordered case-insensitively by name.
pub async fn list(tx: &mut Tx, filter: TaxRateFilter) -> anyhow::Result<Vec<TaxRate>> {
    let sql = format!(
        "SELECT {SELECT_COLS} FROM tax_rates \
         WHERE ($1::boolean OR archived_at IS NULL) \
           AND ( \
               $2::text IS NULL \
               OR ($2 = 'sales' AND kind IN ('sales', 'both')) \
               OR ($2 = 'purchase' AND kind IN ('purchase', 'both')) \
           ) \
         ORDER BY lower(name) ASC, name ASC, rate_millipercent ASC, id ASC"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(filter.include_archived)
        .bind(filter.side.map(TaxSide::as_str))
        .fetch_all(&mut **tx)
        .await?;
    rows.iter().map(from_row).collect()
}

pub async fn get_by_id(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<TaxRate>> {
    get_by_id_on(tx, id).await
}

async fn get_by_id_on(conn: &mut PgConnection, id: Uuid) -> anyhow::Result<Option<TaxRate>> {
    let sql = format!("SELECT {SELECT_COLS} FROM tax_rates WHERE id = $1");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(conn)
        .await?;
    row.as_ref().map(from_row).transpose()
}

/// Fetches the active default tax rate for `side`, if one is configured.
pub async fn get_default_for_side(tx: &mut Tx, side: TaxSide) -> anyhow::Result<Option<TaxRate>> {
    let sql = format!(
        "SELECT {SELECT_COLS} FROM tax_rates \
         WHERE is_default AND archived_at IS NULL \
           AND ( \
               ($1 = 'sales' AND kind IN ('sales', 'both')) \
               OR ($1 = 'purchase' AND kind IN ('purchase', 'both')) \
           )"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(side.as_str())
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(from_row).transpose()
}

pub async fn create(
    tx: &mut Tx,
    company_id: Uuid,
    new: NewTaxRate<'_>,
    now: DateTime<Utc>,
) -> Result<TaxRate, WriteError> {
    let id = new_id();
    let sql = format!(
        "INSERT INTO tax_rates ( \
             id, company_id, name, rate_millipercent, kind, recoverable, \
             collected_account_id, reclaimable_account_id, is_default, \
             archived_at, source, external_id, created_at, updated_at \
         ) VALUES ( \
             $1, $2, $3, $4, $5, $6, $7, $8, $9, NULL, $10, $11, $12, $12 \
         ) RETURNING {SELECT_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(company_id)
        .bind(new.name)
        .bind(new.rate_millipercent)
        .bind(new.kind.as_str())
        .bind(new.recoverable)
        .bind(new.collected_account_id)
        .bind(new.reclaimable_account_id)
        .bind(new.is_default)
        .bind(new.source)
        .bind(new.external_id)
        .bind(now)
        .fetch_one(&mut **tx)
        .await
        .map_err(map_write_err)?;
    from_row(&row).map_err(WriteError::Db)
}

pub async fn update(
    tx: &mut Tx,
    id: Uuid,
    upd: UpdateTaxRate<'_>,
    now: DateTime<Utc>,
) -> Result<Option<TaxRate>, WriteError> {
    let sql = format!(
        "UPDATE tax_rates \
         SET name = $2, rate_millipercent = $3, kind = $4, recoverable = $5, \
             collected_account_id = $6, reclaimable_account_id = $7, is_default = $8, \
             source = $9, external_id = $10, updated_at = $11 \
         WHERE id = $1 \
         RETURNING {SELECT_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(upd.name)
        .bind(upd.rate_millipercent)
        .bind(upd.kind.as_str())
        .bind(upd.recoverable)
        .bind(upd.collected_account_id)
        .bind(upd.reclaimable_account_id)
        .bind(upd.is_default)
        .bind(upd.source)
        .bind(upd.external_id)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await
        .map_err(map_write_err)?;
    row.as_ref().map(from_row).transpose().map_err(WriteError::Db)
}

/// Archives a tax rate and clears `is_default` so an archived rate never holds
/// a default slot.
pub async fn archive(tx: &mut Tx, id: Uuid, now: DateTime<Utc>) -> anyhow::Result<Option<TaxRate>> {
    let sql = format!(
        "UPDATE tax_rates \
         SET archived_at = $2, is_default = false, updated_at = $2 \
         WHERE id = $1 \
         RETURNING {SELECT_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(from_row).transpose()
}

pub async fn unarchive(tx: &mut Tx, id: Uuid, now: DateTime<Utc>) -> anyhow::Result<Option<TaxRate>> {
    let sql = format!(
        "UPDATE tax_rates \
         SET archived_at = NULL, updated_at = $2 \
         WHERE id = $1 \
         RETURNING {SELECT_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(from_row).transpose()
}

/// Idempotently upserts an imported tax rate inside a Postgres savepoint so a
/// unique-constraint failure rolls back only this row without poisoning the
/// enclosing import transaction.
pub async fn import_upsert_in_savepoint(
    tx: &mut Tx,
    company_id: Uuid,
    existing_id: Option<Uuid>,
    input: ImportTaxRate<'_>,
) -> Result<(TaxRate, UpsertOutcome), WriteError> {
    let mut sp = tx.begin().await.map_err(|e| WriteError::Db(e.into()))?;

    if let Some(id) = existing_id
        && let Some(current) = get_by_id_on(&mut sp, id).await.map_err(WriteError::Db)?
    {
        let unchanged = current.name == input.name
            && current.rate_millipercent == input.rate_millipercent
            && current.kind == input.kind
            && current.recoverable == input.recoverable
            && current.collected_account_id == input.collected_account_id
            && current.reclaimable_account_id == input.reclaimable_account_id
            && current.is_default == input.is_default
            && current.archived_at == input.archived_at
            && current.source.as_deref() == input.source
            && current.external_id.as_deref() == input.external_id;
        if unchanged {
            sp.commit().await.map_err(|e| WriteError::Db(e.into()))?;
            return Ok((current, UpsertOutcome::Unchanged));
        }

        let sql = format!(
            "UPDATE tax_rates \
             SET name = $2, rate_millipercent = $3, kind = $4, recoverable = $5, \
                 collected_account_id = $6, reclaimable_account_id = $7, is_default = $8, \
                 archived_at = $9, source = $10, external_id = $11, updated_at = $12 \
             WHERE id = $1 \
             RETURNING {SELECT_COLS}"
        );
        let res = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(id)
            .bind(input.name)
            .bind(input.rate_millipercent)
            .bind(input.kind.as_str())
            .bind(input.recoverable)
            .bind(input.collected_account_id)
            .bind(input.reclaimable_account_id)
            .bind(input.is_default)
            .bind(input.archived_at)
            .bind(input.source)
            .bind(input.external_id)
            .bind(input.updated_at)
            .fetch_one(&mut *sp)
            .await;
        match res {
            Ok(row) => {
                sp.commit().await.map_err(|e| WriteError::Db(e.into()))?;
                let rate = from_row(&row).map_err(WriteError::Db)?;
                return Ok((rate, UpsertOutcome::Updated));
            }
            Err(e) => {
                sp.rollback().await.ok();
                return Err(map_write_err(e));
            }
        }
    }

    let id = existing_id.unwrap_or_else(new_id);
    let sql = format!(
        "INSERT INTO tax_rates ( \
             id, company_id, name, rate_millipercent, kind, recoverable, \
             collected_account_id, reclaimable_account_id, is_default, \
             archived_at, source, external_id, created_at, updated_at \
         ) VALUES ( \
             $1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14 \
         ) RETURNING {SELECT_COLS}"
    );
    let res = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(company_id)
        .bind(input.name)
        .bind(input.rate_millipercent)
        .bind(input.kind.as_str())
        .bind(input.recoverable)
        .bind(input.collected_account_id)
        .bind(input.reclaimable_account_id)
        .bind(input.is_default)
        .bind(input.archived_at)
        .bind(input.source)
        .bind(input.external_id)
        .bind(input.created_at)
        .bind(input.updated_at)
        .fetch_one(&mut *sp)
        .await;
    match res {
        Ok(row) => {
            sp.commit().await.map_err(|e| WriteError::Db(e.into()))?;
            let rate = from_row(&row).map_err(WriteError::Db)?;
            Ok((rate, UpsertOutcome::Inserted))
        }
        Err(e) => {
            sp.rollback().await.ok();
            Err(map_write_err(e))
        }
    }
}
