//! Services catalog storage (what a company sells). Every query runs inside
//! a company-scoped [`Tx`] protected by forced row-level security.

use std::fmt;

use chrono::{DateTime, Utc};
use serde::Serialize;
use sqlx::{Acquire, PgConnection, Row};
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::search::like_substring_pattern;
use visibooks_domain::service::ServiceLineDefaults;

use crate::import::UpsertOutcome;
use crate::{Tx, new_id};

/// Stored catalog service row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Service {
    pub id: Uuid,
    pub name: String,
    pub description: Option<String>,
    pub default_unit_price_cents: Option<Cents>,
    pub revenue_account_id: Option<Uuid>,
    pub default_tax_rate_id: Option<Uuid>,
    pub source: Option<String>,
    pub external_id: Option<String>,
    pub archived_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl Service {
    /// Extracts the invoice-line defaults carried by this service for use with
    /// [`visibooks_domain::service::resolve_invoice_line_defaults`].
    pub fn line_defaults(&self) -> ServiceLineDefaults {
        ServiceLineDefaults {
            default_unit_price: self.default_unit_price_cents,
            revenue_account_id: self.revenue_account_id,
            default_tax_rate_id: self.default_tax_rate_id,
        }
    }
}

const SELECT_COLS: &str = "id, name, description, default_unit_price_cents, \
     revenue_account_id, default_tax_rate_id, source, external_id, \
     archived_at, created_at, updated_at";

fn from_row(r: &sqlx::postgres::PgRow) -> Service {
    let raw_price: Option<i64> = r.get("default_unit_price_cents");
    Service {
        id: r.get("id"),
        name: r.get("name"),
        description: r.get("description"),
        default_unit_price_cents: raw_price.map(Cents),
        revenue_account_id: r.get("revenue_account_id"),
        default_tax_rate_id: r.get("default_tax_rate_id"),
        source: r.get("source"),
        external_id: r.get("external_id"),
        archived_at: r.get("archived_at"),
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
    }
}

#[derive(Debug)]
pub enum WriteError {
    DuplicateName,
    DuplicateExternalId,
    NotRevenueAccount,
    UnknownTaxRate,
    Db(anyhow::Error),
}

impl fmt::Display for WriteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WriteError::DuplicateName => f.write_str("duplicate service name for company"),
            WriteError::DuplicateExternalId => f.write_str("duplicate external_id for company and source"),
            WriteError::NotRevenueAccount => f.write_str("revenue_account_id must reference a revenue account"),
            WriteError::UnknownTaxRate => f.write_str("default_tax_rate_id must reference a tax rate in this company"),
            WriteError::Db(e) => fmt::Display::fmt(e, f),
        }
    }
}

impl std::error::Error for WriteError {}

fn map_write_err(e: sqlx::Error) -> WriteError {
    if let sqlx::Error::Database(ref db_err) = e {
        if db_err.code().as_deref() == Some("23505") {
            match db_err.constraint() {
                Some("services_company_lower_name_unique") => return WriteError::DuplicateName,
                Some(
                    "services_company_source_external_id_unique" | "services_company_external_id_no_source_unique",
                ) => {
                    return WriteError::DuplicateExternalId;
                }
                _ => {}
            }
        }
        if db_err.code().as_deref() == Some("23503") && db_err.constraint() == Some("services_default_tax_rate_fk") {
            return WriteError::UnknownTaxRate;
        }
        if db_err.code().as_deref() == Some("23514")
            && db_err.constraint() == Some("services_revenue_account_must_be_revenue")
        {
            return WriteError::NotRevenueAccount;
        }
    }
    WriteError::Db(e.into())
}

#[derive(Debug, Default)]
pub struct ServiceFilter<'a> {
    pub include_archived: bool,
    pub query: Option<&'a str>,
}

pub struct NewService<'a> {
    pub name: &'a str,
    pub description: Option<&'a str>,
    pub default_unit_price_cents: Option<Cents>,
    pub revenue_account_id: Option<Uuid>,
    pub default_tax_rate_id: Option<Uuid>,
    pub source: Option<&'a str>,
    pub external_id: Option<&'a str>,
}

pub struct UpdateService<'a> {
    pub name: &'a str,
    pub description: Option<&'a str>,
    pub default_unit_price_cents: Option<Cents>,
    pub revenue_account_id: Option<Uuid>,
    pub default_tax_rate_id: Option<Uuid>,
    pub source: Option<&'a str>,
    pub external_id: Option<&'a str>,
}

pub struct ImportService<'a> {
    pub name: &'a str,
    pub description: Option<&'a str>,
    pub default_unit_price_cents: Option<Cents>,
    pub revenue_account_id: Option<Uuid>,
    pub default_tax_rate_id: Option<Uuid>,
    pub source: Option<&'a str>,
    pub external_id: Option<&'a str>,
    pub archived_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Lists catalog services in the current company ordered case-insensitively by
/// name. Active services only unless `filter.include_archived` is true.
pub async fn list(tx: &mut Tx, filter: ServiceFilter<'_>) -> anyhow::Result<Vec<Service>> {
    let pattern = filter
        .query
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(like_substring_pattern);

    let sql = format!(
        "SELECT {SELECT_COLS} FROM services \
         WHERE ($1::boolean OR archived_at IS NULL) \
           AND ($2::text IS NULL OR name ILIKE $2 ESCAPE '\\') \
         ORDER BY lower(name) ASC, name ASC, id ASC"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(filter.include_archived)
        .bind(pattern)
        .fetch_all(&mut **tx)
        .await?;
    Ok(rows.iter().map(from_row).collect())
}

pub async fn get_by_id(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<Service>> {
    get_by_id_on(tx, id).await
}

async fn get_by_id_on(conn: &mut PgConnection, id: Uuid) -> anyhow::Result<Option<Service>> {
    let sql = format!("SELECT {SELECT_COLS} FROM services WHERE id = $1");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(conn)
        .await?;
    Ok(row.as_ref().map(from_row))
}

pub async fn create(
    tx: &mut Tx,
    company_id: Uuid,
    new: NewService<'_>,
    now: DateTime<Utc>,
) -> Result<Service, WriteError> {
    let id = new_id();
    let sql = format!(
        "INSERT INTO services ( \
             id, company_id, name, description, default_unit_price_cents, \
             revenue_account_id, default_tax_rate_id, source, external_id, \
             archived_at, created_at, updated_at \
         ) VALUES ( \
             $1, $2, $3, $4, $5, $6, $7, $8, $9, NULL, $10, $10 \
         ) RETURNING {SELECT_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(company_id)
        .bind(new.name)
        .bind(new.description)
        .bind(new.default_unit_price_cents.map(|c| c.0))
        .bind(new.revenue_account_id)
        .bind(new.default_tax_rate_id)
        .bind(new.source)
        .bind(new.external_id)
        .bind(now)
        .fetch_one(&mut **tx)
        .await
        .map_err(map_write_err)?;
    Ok(from_row(&row))
}

pub async fn update(
    tx: &mut Tx,
    id: Uuid,
    upd: UpdateService<'_>,
    now: DateTime<Utc>,
) -> Result<Option<Service>, WriteError> {
    let sql = format!(
        "UPDATE services \
         SET name = $2, description = $3, default_unit_price_cents = $4, \
             revenue_account_id = $5, default_tax_rate_id = $6, \
             source = $7, external_id = $8, updated_at = $9 \
         WHERE id = $1 \
         RETURNING {SELECT_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(upd.name)
        .bind(upd.description)
        .bind(upd.default_unit_price_cents.map(|c| c.0))
        .bind(upd.revenue_account_id)
        .bind(upd.default_tax_rate_id)
        .bind(upd.source)
        .bind(upd.external_id)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await
        .map_err(map_write_err)?;
    Ok(row.as_ref().map(from_row))
}

pub async fn set_archived(
    tx: &mut Tx,
    id: Uuid,
    archived_at: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> anyhow::Result<Option<Service>> {
    let sql = format!(
        "UPDATE services \
         SET archived_at = $2, updated_at = $3 \
         WHERE id = $1 \
         RETURNING {SELECT_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(archived_at)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await?;
    Ok(row.as_ref().map(from_row))
}

/// Idempotently upserts an imported service inside a Postgres savepoint so a
/// unique-constraint or check failure rolls back only this row without
/// poisoning the enclosing import transaction.
pub async fn import_upsert_in_savepoint(
    tx: &mut Tx,
    company_id: Uuid,
    existing_id: Option<Uuid>,
    input: ImportService<'_>,
) -> Result<(Service, UpsertOutcome), WriteError> {
    let mut sp = tx.begin().await.map_err(|e| WriteError::Db(e.into()))?;

    if let Some(id) = existing_id
        && let Some(current) = get_by_id_on(&mut sp, id).await.map_err(WriteError::Db)?
    {
        let unchanged = current.name == input.name
            && current.description.as_deref() == input.description
            && current.default_unit_price_cents == input.default_unit_price_cents
            && current.revenue_account_id == input.revenue_account_id
            && current.default_tax_rate_id == input.default_tax_rate_id
            && current.source.as_deref() == input.source
            && current.external_id.as_deref() == input.external_id
            && current.archived_at == input.archived_at;
        if unchanged {
            sp.commit().await.map_err(|e| WriteError::Db(e.into()))?;
            return Ok((current, UpsertOutcome::Unchanged));
        }

        let sql = format!(
            "UPDATE services \
             SET name = $2, description = $3, default_unit_price_cents = $4, \
                 revenue_account_id = $5, default_tax_rate_id = $6, \
                 source = $7, external_id = $8, archived_at = $9, updated_at = $10 \
             WHERE id = $1 \
             RETURNING {SELECT_COLS}"
        );
        let res = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(id)
            .bind(input.name)
            .bind(input.description)
            .bind(input.default_unit_price_cents.map(|c| c.0))
            .bind(input.revenue_account_id)
            .bind(input.default_tax_rate_id)
            .bind(input.source)
            .bind(input.external_id)
            .bind(input.archived_at)
            .bind(input.updated_at)
            .fetch_one(&mut *sp)
            .await;
        match res {
            Ok(row) => {
                sp.commit().await.map_err(|e| WriteError::Db(e.into()))?;
                return Ok((from_row(&row), UpsertOutcome::Updated));
            }
            Err(e) => {
                sp.rollback().await.ok();
                return Err(map_write_err(e));
            }
        }
    }

    let id = existing_id.unwrap_or_else(new_id);
    let sql = format!(
        "INSERT INTO services ( \
             id, company_id, name, description, default_unit_price_cents, \
             revenue_account_id, default_tax_rate_id, source, external_id, \
             archived_at, created_at, updated_at \
         ) VALUES ( \
             $1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12 \
         ) RETURNING {SELECT_COLS}"
    );
    let res = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(company_id)
        .bind(input.name)
        .bind(input.description)
        .bind(input.default_unit_price_cents.map(|c| c.0))
        .bind(input.revenue_account_id)
        .bind(input.default_tax_rate_id)
        .bind(input.source)
        .bind(input.external_id)
        .bind(input.archived_at)
        .bind(input.created_at)
        .bind(input.updated_at)
        .fetch_one(&mut *sp)
        .await;
    match res {
        Ok(row) => {
            sp.commit().await.map_err(|e| WriteError::Db(e.into()))?;
            Ok((from_row(&row), UpsertOutcome::Inserted))
        }
        Err(e) => {
            sp.rollback().await.ok();
            Err(map_write_err(e))
        }
    }
}
