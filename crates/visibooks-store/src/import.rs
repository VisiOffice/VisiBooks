//! Storage helpers for the Rails importer: id mapping (`import_id_map`) and
//! idempotent upserts that distinguish inserted, updated and unchanged rows.

use std::collections::HashMap;

use anyhow::bail;
use chrono::{DateTime, Utc};
use sqlx::Row;
use uuid::Uuid;
use visibooks_domain::permissions::Role;

use crate::access::{Company, Person};
use crate::{Tx, new_id};

/// Outcome of an idempotent upsert during import.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpsertOutcome {
    Inserted,
    Updated,
    Unchanged,
}

/// Sets the transaction-local row-level security scope to `company_id`.
pub async fn set_company_scope(tx: &mut Tx, company_id: Uuid) -> anyhow::Result<()> {
    sqlx::query("SELECT set_config('visibooks.company_id', $1, true)")
        .bind(company_id.to_string())
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// Clears the transaction-local row-level security scope.
async fn clear_company_scope(tx: &mut Tx) -> anyhow::Result<()> {
    sqlx::query("SELECT set_config('visibooks.company_id', '', true)")
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// Finds an already-imported company by its Rails table and id while obeying
/// forced RLS on `import_id_map`.
///
/// If found, leaves `visibooks.company_id` scoped to that company.
/// If not found, clears `visibooks.company_id`.
pub async fn find_company_by_rails_id(tx: &mut Tx, rails_table: &str, rails_id: i64) -> anyhow::Result<Option<Uuid>> {
    let company_ids: Vec<Uuid> = sqlx::query_scalar("SELECT id FROM companies ORDER BY id")
        .fetch_all(&mut **tx)
        .await?;
    for cid in company_ids {
        set_company_scope(tx, cid).await?;
        let found: Option<Uuid> = sqlx::query_scalar(
            "SELECT new_id FROM import_id_map
             WHERE company_id = $1 AND rails_table = $2 AND rails_id = $3",
        )
        .bind(cid)
        .bind(rails_table)
        .bind(rails_id)
        .fetch_optional(&mut **tx)
        .await?;
        if found.is_some() {
            return Ok(Some(cid));
        }
    }
    clear_company_scope(tx).await?;
    Ok(None)
}

/// Looks up another imported company's VisiBooks UUID by `(rails_table, rails_id)`
/// and restores `visibooks.company_id` to `current_company_id` before returning.
pub async fn lookup_other_company_by_rails_id(
    tx: &mut Tx,
    current_company_id: Uuid,
    rails_table: &str,
    rails_id: i64,
) -> anyhow::Result<Option<Uuid>> {
    let res = find_company_by_rails_id(tx, rails_table, rails_id).await;
    set_company_scope(tx, current_company_id).await?;
    res
}

/// Looks up the VisiBooks UUID previously recorded for `(rails_table, rails_id)`
/// within the company-scoped transaction.
pub async fn lookup_id(
    tx: &mut Tx,
    company_id: Uuid,
    rails_table: &str,
    rails_id: i64,
) -> anyhow::Result<Option<Uuid>> {
    let id = sqlx::query_scalar(
        "SELECT new_id FROM import_id_map
         WHERE company_id = $1 AND rails_table = $2 AND rails_id = $3",
    )
    .bind(company_id)
    .bind(rails_table)
    .bind(rails_id)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(id)
}

/// Records the mapping `(rails_table, rails_id) -> new_id` for `company_id`.
///
/// Idempotent when called again with the same `new_id`; returns an error if an
/// existing mapping points to a different UUID.
pub async fn record_id(
    tx: &mut Tx,
    company_id: Uuid,
    rails_table: &str,
    rails_id: i64,
    new_id: Uuid,
    at: DateTime<Utc>,
) -> anyhow::Result<()> {
    let res = sqlx::query(
        "INSERT INTO import_id_map (company_id, rails_table, rails_id, new_id, imported_at)
         VALUES ($1, $2, $3, $4, $5)
         ON CONFLICT (company_id, rails_table, rails_id) DO NOTHING",
    )
    .bind(company_id)
    .bind(rails_table)
    .bind(rails_id)
    .bind(new_id)
    .bind(at)
    .execute(&mut **tx)
    .await?;
    if res.rows_affected() == 0
        && let Some(existing) = lookup_id(tx, company_id, rails_table, rails_id).await?
        && existing != new_id
    {
        bail!(
            "import_id_map conflict for ({rails_table}, {rails_id}) in company {company_id}: \
             existing {existing}, attempted {new_id}"
        );
    }
    Ok(())
}

/// Loads all `(rails_id -> new_id)` mappings for `rails_table` in `company_id`.
pub async fn all_for_table(tx: &mut Tx, company_id: Uuid, rails_table: &str) -> anyhow::Result<HashMap<i64, Uuid>> {
    let rows = sqlx::query(
        "SELECT rails_id, new_id FROM import_id_map
         WHERE company_id = $1 AND rails_table = $2",
    )
    .bind(company_id)
    .bind(rails_table)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| (r.get::<i64, _>("rails_id"), r.get::<Uuid, _>("new_id")))
        .collect())
}

/// Inserts a new company or updates an existing imported company if any field
/// changed.
pub async fn upsert_company(
    tx: &mut Tx,
    existing_id: Option<Uuid>,
    name: &str,
    base_currency: &str,
    fiscal_year_start_month: i16,
    created_at: DateTime<Utc>,
) -> anyhow::Result<(Company, UpsertOutcome)> {
    upsert_company_in_organisation(
        tx,
        existing_id,
        name,
        base_currency,
        fiscal_year_start_month,
        None,
        created_at,
    )
    .await
}

/// Inserts a new company (optionally linked to `organisation_id`) or updates an
/// existing imported company if any field changed. Refuses if an existing
/// company belongs to a different organisation.
pub async fn upsert_company_in_organisation(
    tx: &mut Tx,
    existing_id: Option<Uuid>,
    name: &str,
    base_currency: &str,
    fiscal_year_start_month: i16,
    organisation_id: Option<Uuid>,
    created_at: DateTime<Utc>,
) -> anyhow::Result<(Company, UpsertOutcome)> {
    if let Some(id) = existing_id {
        let existing = sqlx::query(
            "SELECT id, name, base_currency, fiscal_year_start_month, organisation_id
             FROM companies WHERE id = $1",
        )
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
        if let Some(r) = existing {
            let cur_name: String = r.get("name");
            let cur_currency: String = r.get("base_currency");
            let cur_fy: i16 = r.get("fiscal_year_start_month");
            let cur_org: Option<Uuid> = r.get("organisation_id");
            if cur_org != organisation_id {
                bail!(
                    "imported company {id} belongs to organisation {cur_org:?}, \
                     cannot re-import into organisation {organisation_id:?}"
                );
            }
            if cur_name == name && cur_currency == base_currency && cur_fy == fiscal_year_start_month {
                return Ok((
                    Company {
                        id,
                        name: cur_name,
                        base_currency: cur_currency,
                        fiscal_year_start_month: cur_fy,
                        organisation_id: cur_org,
                    },
                    UpsertOutcome::Unchanged,
                ));
            }
            let r = sqlx::query(
                "UPDATE companies
                 SET name = $2, base_currency = $3, fiscal_year_start_month = $4
                 WHERE id = $1
                 RETURNING id, name, base_currency, fiscal_year_start_month, organisation_id",
            )
            .bind(id)
            .bind(name)
            .bind(base_currency)
            .bind(fiscal_year_start_month)
            .fetch_one(&mut **tx)
            .await?;
            return Ok((
                Company {
                    id: r.get("id"),
                    name: r.get("name"),
                    base_currency: r.get("base_currency"),
                    fiscal_year_start_month: r.get("fiscal_year_start_month"),
                    organisation_id: r.get("organisation_id"),
                },
                UpsertOutcome::Updated,
            ));
        }
    }

    let id = existing_id.unwrap_or_else(new_id);
    let r = sqlx::query(
        "INSERT INTO companies (id, name, base_currency, fiscal_year_start_month, organisation_id, created_at)
         VALUES ($1, $2, $3, $4, $5, $6)
         RETURNING id, name, base_currency, fiscal_year_start_month, organisation_id",
    )
    .bind(id)
    .bind(name)
    .bind(base_currency)
    .bind(fiscal_year_start_month)
    .bind(organisation_id)
    .bind(created_at)
    .fetch_one(&mut **tx)
    .await?;
    Ok((
        Company {
            id: r.get("id"),
            name: r.get("name"),
            base_currency: r.get("base_currency"),
            fiscal_year_start_month: r.get("fiscal_year_start_month"),
            organisation_id: r.get("organisation_id"),
        },
        UpsertOutcome::Inserted,
    ))
}

/// Inserts a person for `(issuer, subject)` or updates their email/name if
/// changed.
pub async fn upsert_person(
    tx: &mut Tx,
    issuer: &str,
    subject: &str,
    email: &str,
    name: &str,
    created_at: DateTime<Utc>,
) -> anyhow::Result<(Person, UpsertOutcome)> {
    let existing = sqlx::query(
        "SELECT id, issuer, subject, email, name
         FROM people WHERE issuer = $1 AND subject = $2",
    )
    .bind(issuer)
    .bind(subject)
    .fetch_optional(&mut **tx)
    .await?;

    if let Some(r) = existing {
        let id: Uuid = r.get("id");
        let cur_email: String = r.get("email");
        let cur_name: String = r.get("name");
        let next_name = if name.is_empty() { cur_name.as_str() } else { name };
        if cur_email == email && cur_name == next_name {
            return Ok((
                Person {
                    id,
                    issuer: r.get("issuer"),
                    subject: r.get("subject"),
                    email: cur_email,
                    name: cur_name,
                },
                UpsertOutcome::Unchanged,
            ));
        }
        let r = sqlx::query(
            "UPDATE people SET email = $2, name = $3
             WHERE id = $1
             RETURNING id, issuer, subject, email, name",
        )
        .bind(id)
        .bind(email)
        .bind(next_name)
        .fetch_one(&mut **tx)
        .await?;
        return Ok((
            Person {
                id: r.get("id"),
                issuer: r.get("issuer"),
                subject: r.get("subject"),
                email: r.get("email"),
                name: r.get("name"),
            },
            UpsertOutcome::Updated,
        ));
    }

    let id = new_id();
    let r = sqlx::query(
        "INSERT INTO people (id, issuer, subject, email, name, created_at)
         VALUES ($1, $2, $3, $4, $5, $6)
         RETURNING id, issuer, subject, email, name",
    )
    .bind(id)
    .bind(issuer)
    .bind(subject)
    .bind(email)
    .bind(name)
    .bind(created_at)
    .fetch_one(&mut **tx)
    .await?;
    Ok((
        Person {
            id: r.get("id"),
            issuer: r.get("issuer"),
            subject: r.get("subject"),
            email: r.get("email"),
            name: r.get("name"),
        },
        UpsertOutcome::Inserted,
    ))
}

/// Inserts a grant for `(company_id, person_id)` or updates its role if changed.
pub async fn upsert_grant(
    tx: &mut Tx,
    company_id: Uuid,
    person_id: Uuid,
    role: Role,
    created_at: DateTime<Utc>,
) -> anyhow::Result<UpsertOutcome> {
    let existing: Option<String> =
        sqlx::query_scalar("SELECT role FROM grants WHERE company_id = $1 AND person_id = $2")
            .bind(company_id)
            .bind(person_id)
            .fetch_optional(&mut **tx)
            .await?;

    if let Some(cur_role) = existing {
        if cur_role == role.as_str() {
            return Ok(UpsertOutcome::Unchanged);
        }
        sqlx::query("UPDATE grants SET role = $3 WHERE company_id = $1 AND person_id = $2")
            .bind(company_id)
            .bind(person_id)
            .bind(role.as_str())
            .execute(&mut **tx)
            .await?;
        return Ok(UpsertOutcome::Updated);
    }

    sqlx::query(
        "INSERT INTO grants (company_id, person_id, role, created_at)
         VALUES ($1, $2, $3, $4)",
    )
    .bind(company_id)
    .bind(person_id)
    .bind(role.as_str())
    .bind(created_at)
    .execute(&mut **tx)
    .await?;
    Ok(UpsertOutcome::Inserted)
}
