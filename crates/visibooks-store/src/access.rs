//! People, companies, grants and agent keys: how a request finds its company
//! and what it may do there. These tables have no row-level security, so every
//! query here filters by person, key hash or company id explicitly.

use chrono::{DateTime, Utc};
use serde::Serialize;
use sqlx::Row;
use uuid::Uuid;
use visibooks_domain::permissions::{Permission, Role};

use crate::{Tx, new_id};

#[derive(Debug, Clone, Serialize)]
pub struct Person {
    pub id: Uuid,
    pub issuer: String,
    pub subject: String,
    pub email: String,
    pub name: String,
}

/// Finds the person for a suite identity, creating them on first sign-in.
/// The email is refreshed each time; identity is (issuer, subject) only.
pub async fn upsert_person(
    tx: &mut Tx,
    issuer: &str,
    subject: &str,
    email: &str,
    name: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<Person> {
    let r = sqlx::query(
        "INSERT INTO people (id, issuer, subject, email, name, created_at) VALUES ($1, $2, $3, $4, $5, $6)
         ON CONFLICT (issuer, subject) DO UPDATE SET email = EXCLUDED.email,
             name = CASE WHEN EXCLUDED.name = '' THEN people.name ELSE EXCLUDED.name END
         RETURNING id, issuer, subject, email, name",
    )
    .bind(new_id())
    .bind(issuer)
    .bind(subject)
    .bind(email)
    .bind(name)
    .bind(now)
    .fetch_one(&mut **tx)
    .await?;
    Ok(Person {
        id: r.get("id"),
        issuer: r.get("issuer"),
        subject: r.get("subject"),
        email: r.get("email"),
        name: r.get("name"),
    })
}

#[derive(Debug, Clone, Serialize)]
pub struct Company {
    pub id: Uuid,
    pub name: String,
    pub base_currency: String,
    pub fiscal_year_start_month: i16,
}

fn company(r: &sqlx::postgres::PgRow) -> Company {
    Company {
        id: r.get("id"),
        name: r.get("name"),
        base_currency: r.get("base_currency"),
        fiscal_year_start_month: r.get("fiscal_year_start_month"),
    }
}

/// Creates a company with `owner` as its owner.
pub async fn create_company(tx: &mut Tx, name: &str, owner: Uuid, now: DateTime<Utc>) -> anyhow::Result<Company> {
    let id = new_id();
    let r = sqlx::query(
        "INSERT INTO companies (id, name, created_at) VALUES ($1, $2, $3)
         RETURNING id, name, base_currency, fiscal_year_start_month",
    )
    .bind(id)
    .bind(name)
    .bind(now)
    .fetch_one(&mut **tx)
    .await?;
    sqlx::query("INSERT INTO grants (company_id, person_id, role, created_at) VALUES ($1, $2, 'owner', $3)")
        .bind(id)
        .bind(owner)
        .bind(now)
        .execute(&mut **tx)
        .await?;
    Ok(company(&r))
}

pub async fn get_company(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<Company>> {
    let r = sqlx::query("SELECT id, name, base_currency, fiscal_year_start_month FROM companies WHERE id = $1")
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    Ok(r.as_ref().map(company))
}

pub async fn rename_company(tx: &mut Tx, id: Uuid, name: &str) -> anyhow::Result<bool> {
    let r = sqlx::query("UPDATE companies SET name = $2 WHERE id = $1 AND name <> $2")
        .bind(id)
        .bind(name)
        .execute(&mut **tx)
        .await?;
    Ok(r.rows_affected() == 1)
}

/// The companies a person can open, with their role.
pub async fn companies_for(tx: &mut Tx, person_id: Uuid) -> anyhow::Result<Vec<(Company, Role)>> {
    let rows = sqlx::query(
        "SELECT c.id, c.name, c.base_currency, c.fiscal_year_start_month, g.role
         FROM grants g JOIN companies c ON c.id = g.company_id WHERE g.person_id = $1 ORDER BY c.name",
    )
    .bind(person_id)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows
        .iter()
        .filter_map(|r| Role::parse(r.get::<&str, _>("role")).map(|role| (company(r), role)))
        .collect())
}

pub async fn role_of(tx: &mut Tx, company_id: Uuid, person_id: Uuid) -> anyhow::Result<Option<Role>> {
    let r = sqlx::query("SELECT role FROM grants WHERE company_id = $1 AND person_id = $2")
        .bind(company_id)
        .bind(person_id)
        .fetch_optional(&mut **tx)
        .await?;
    Ok(r.and_then(|r| Role::parse(r.get::<&str, _>("role"))))
}

pub async fn set_grant(
    tx: &mut Tx,
    company_id: Uuid,
    person_id: Uuid,
    role: Role,
    now: DateTime<Utc>,
) -> anyhow::Result<()> {
    sqlx::query(
        "INSERT INTO grants (company_id, person_id, role, created_at) VALUES ($1, $2, $3, $4)
         ON CONFLICT (company_id, person_id) DO UPDATE SET role = EXCLUDED.role",
    )
    .bind(company_id)
    .bind(person_id)
    .bind(role.as_str())
    .bind(now)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

#[derive(Debug, Clone, Serialize)]
pub struct AgentKey {
    pub id: Uuid,
    pub company_id: Uuid,
    pub name: String,
    pub scopes: Vec<Permission>,
}

pub async fn create_agent_key(
    tx: &mut Tx,
    company_id: Uuid,
    name: &str,
    key_hash: &[u8],
    scopes: &[Permission],
    created_by: Uuid,
    now: DateTime<Utc>,
) -> anyhow::Result<AgentKey> {
    let id = new_id();
    let s: Vec<&str> = scopes.iter().map(|p| p.as_str()).collect();
    sqlx::query(
        "INSERT INTO agent_keys (id, company_id, name, key_hash, scopes, created_by, created_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7)",
    )
    .bind(id)
    .bind(company_id)
    .bind(name)
    .bind(key_hash)
    .bind(&s)
    .bind(created_by)
    .bind(now)
    .execute(&mut **tx)
    .await?;
    Ok(AgentKey {
        id,
        company_id,
        name: name.to_owned(),
        scopes: scopes.to_vec(),
    })
}

/// The live key with this hash, if any.
pub async fn agent_key_by_hash(tx: &mut Tx, key_hash: &[u8]) -> anyhow::Result<Option<AgentKey>> {
    let r =
        sqlx::query("SELECT id, company_id, name, scopes FROM agent_keys WHERE key_hash = $1 AND revoked_at IS NULL")
            .bind(key_hash)
            .fetch_optional(&mut **tx)
            .await?;
    Ok(r.map(|r| AgentKey {
        id: r.get("id"),
        company_id: r.get("company_id"),
        name: r.get("name"),
        scopes: r
            .get::<Vec<String>, _>("scopes")
            .iter()
            .filter_map(|s| Permission::parse(s))
            .collect(),
    }))
}
