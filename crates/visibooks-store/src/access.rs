//! People, companies, grants and agent keys: how a request finds its company
//! and what it may do there. These tables have no row-level security, so every
//! query here filters by person, key hash or company id explicitly.

use chrono::{DateTime, Utc};
use serde::Serialize;
use sqlx::Row;
use uuid::Uuid;
use visibooks_domain::permissions::{Permission, Role, RolePermissions, permissions_for_role};

use crate::{Tx, new_id};

#[derive(Debug, Clone, Serialize)]
pub struct Person {
    pub id: Uuid,
    pub issuer: String,
    pub subject: String,
    pub email: String,
    pub name: String,
}

fn person(r: &sqlx::postgres::PgRow) -> Person {
    Person {
        id: r.get("id"),
        issuer: r.get("issuer"),
        subject: r.get("subject"),
        email: r.get("email"),
        name: r.get("name"),
    }
}

pub async fn get_person(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<Person>> {
    let r = sqlx::query("SELECT id, issuer, subject, email, name FROM people WHERE id = $1")
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    Ok(r.as_ref().map(person))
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
    Ok(person(&r))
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

/// Creates a company with `owner` as its owner using default currency (`USD`)
/// and fiscal year start month (`1`).
pub async fn create_company(tx: &mut Tx, name: &str, owner: Uuid, now: DateTime<Utc>) -> anyhow::Result<Company> {
    create_company_with_options(tx, name, "USD", 1, owner, now).await
}

/// Creates a company with explicit currency and fiscal year start month, with
/// `owner` as its owner.
pub async fn create_company_with_options(
    tx: &mut Tx,
    name: &str,
    base_currency: &str,
    fiscal_year_start_month: i16,
    owner: Uuid,
    now: DateTime<Utc>,
) -> anyhow::Result<Company> {
    let id = new_id();
    let r = sqlx::query(
        "INSERT INTO companies (id, name, base_currency, fiscal_year_start_month, created_at)
         VALUES ($1, $2, $3, $4, $5)
         RETURNING id, name, base_currency, fiscal_year_start_month",
    )
    .bind(id)
    .bind(name)
    .bind(base_currency)
    .bind(fiscal_year_start_month)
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

/// Locks the company row for the current transaction to serialize grant
/// mutations (such as checking the last-owner invariant).
pub async fn lock_company(tx: &mut Tx, id: Uuid) -> anyhow::Result<bool> {
    let r = sqlx::query("SELECT id FROM companies WHERE id = $1 FOR UPDATE")
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    Ok(r.is_some())
}

pub async fn rename_company(tx: &mut Tx, id: Uuid, name: &str) -> anyhow::Result<bool> {
    let r = sqlx::query("UPDATE companies SET name = $2 WHERE id = $1 AND name <> $2")
        .bind(id)
        .bind(name)
        .execute(&mut **tx)
        .await?;
    Ok(r.rows_affected() == 1)
}

/// The companies a person can open, with their role, deterministically ordered.
pub async fn companies_for(tx: &mut Tx, person_id: Uuid) -> anyhow::Result<Vec<(Company, Role)>> {
    let rows = sqlx::query(
        "SELECT c.id, c.name, c.base_currency, c.fiscal_year_start_month, g.role
         FROM grants g JOIN companies c ON c.id = g.company_id
         WHERE g.person_id = $1
         ORDER BY c.name, c.id",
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

#[derive(Debug, Clone, Serialize)]
pub struct GrantRecord {
    pub person_id: Uuid,
    pub email: String,
    pub name: String,
    pub role: Role,
    pub permissions: RolePermissions,
    pub created_at: DateTime<Utc>,
}

fn grant_record(r: &sqlx::postgres::PgRow) -> Option<GrantRecord> {
    let role = Role::parse(r.get::<&str, _>("role"))?;
    Some(GrantRecord {
        person_id: r.get("person_id"),
        email: r.get("email"),
        name: r.get("name"),
        role,
        permissions: permissions_for_role(role),
        created_at: r.get("created_at"),
    })
}

pub async fn list_grants(tx: &mut Tx, company_id: Uuid) -> anyhow::Result<Vec<GrantRecord>> {
    let rows = sqlx::query(
        "SELECT g.person_id, p.email, p.name, g.role, g.created_at
         FROM grants g JOIN people p ON p.id = g.person_id
         WHERE g.company_id = $1
         ORDER BY g.created_at ASC, g.person_id ASC",
    )
    .bind(company_id)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.iter().filter_map(grant_record).collect())
}

pub async fn get_grant(tx: &mut Tx, company_id: Uuid, person_id: Uuid) -> anyhow::Result<Option<GrantRecord>> {
    let r = sqlx::query(
        "SELECT g.person_id, p.email, p.name, g.role, g.created_at
         FROM grants g JOIN people p ON p.id = g.person_id
         WHERE g.company_id = $1 AND g.person_id = $2",
    )
    .bind(company_id)
    .bind(person_id)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(r.as_ref().and_then(grant_record))
}

pub async fn owner_count(tx: &mut Tx, company_id: Uuid) -> anyhow::Result<i64> {
    let r = sqlx::query("SELECT count(*) AS n FROM grants WHERE company_id = $1 AND role = 'owner'")
        .bind(company_id)
        .fetch_one(&mut **tx)
        .await?;
    Ok(r.get("n"))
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

pub async fn remove_grant(tx: &mut Tx, company_id: Uuid, person_id: Uuid) -> anyhow::Result<bool> {
    let r = sqlx::query("DELETE FROM grants WHERE company_id = $1 AND person_id = $2")
        .bind(company_id)
        .bind(person_id)
        .execute(&mut **tx)
        .await?;
    Ok(r.rows_affected() == 1)
}

#[derive(Debug, Clone, Serialize)]
pub struct AgentKey {
    pub id: Uuid,
    pub company_id: Uuid,
    pub name: String,
    pub scopes: Vec<Permission>,
    pub created_by: Uuid,
    pub created_at: DateTime<Utc>,
    pub revoked_at: Option<DateTime<Utc>>,
}

fn agent_key(r: &sqlx::postgres::PgRow) -> AgentKey {
    AgentKey {
        id: r.get("id"),
        company_id: r.get("company_id"),
        name: r.get("name"),
        scopes: r
            .get::<Vec<String>, _>("scopes")
            .iter()
            .filter_map(|s| Permission::parse(s))
            .collect(),
        created_by: r.get("created_by"),
        created_at: r.get("created_at"),
        revoked_at: r.get("revoked_at"),
    }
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
        created_by,
        created_at: now,
        revoked_at: None,
    })
}

pub async fn list_agent_keys(tx: &mut Tx, company_id: Uuid, include_revoked: bool) -> anyhow::Result<Vec<AgentKey>> {
    let rows = sqlx::query(
        "SELECT id, company_id, name, scopes, created_by, created_at, revoked_at
         FROM agent_keys
         WHERE company_id = $1 AND ($2 OR revoked_at IS NULL)
         ORDER BY created_at DESC, id DESC",
    )
    .bind(company_id)
    .bind(include_revoked)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.iter().map(agent_key).collect())
}

pub async fn get_agent_key(tx: &mut Tx, company_id: Uuid, key_id: Uuid) -> anyhow::Result<Option<AgentKey>> {
    let r = sqlx::query(
        "SELECT id, company_id, name, scopes, created_by, created_at, revoked_at
         FROM agent_keys
         WHERE id = $1 AND company_id = $2",
    )
    .bind(key_id)
    .bind(company_id)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(r.as_ref().map(agent_key))
}

pub async fn revoke_agent_key(
    tx: &mut Tx,
    company_id: Uuid,
    key_id: Uuid,
    now: DateTime<Utc>,
) -> anyhow::Result<Option<AgentKey>> {
    let r = sqlx::query(
        "UPDATE agent_keys
         SET revoked_at = $3
         WHERE id = $1 AND company_id = $2 AND revoked_at IS NULL
         RETURNING id, company_id, name, scopes, created_by, created_at, revoked_at",
    )
    .bind(key_id)
    .bind(company_id)
    .bind(now)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(r.as_ref().map(agent_key))
}

/// The live key with this hash, if any.
pub async fn agent_key_by_hash(tx: &mut Tx, key_hash: &[u8]) -> anyhow::Result<Option<AgentKey>> {
    let r = sqlx::query(
        "SELECT id, company_id, name, scopes, created_by, created_at, revoked_at
         FROM agent_keys
         WHERE key_hash = $1 AND revoked_at IS NULL",
    )
    .bind(key_hash)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(r.as_ref().map(agent_key))
}
