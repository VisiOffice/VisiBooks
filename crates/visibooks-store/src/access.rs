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

/// Issuer assigned to people imported from the legacy Rails database.
/// Matches `visibooks_import_rails::DEFAULT_ISSUER`.
pub const RAILS_IMPORT_ISSUER: &str = "rails-import";

/// How a suite sign-in identity was matched to a `people` row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PersonResolution {
    /// Matched an existing person by `(issuer, subject)`.
    Existing,
    /// Created a new person row.
    Created,
}

#[derive(Debug, Clone)]
pub struct ResolvedPerson {
    pub person: Person,
    pub outcome: PersonResolution,
}

/// Resolves a verified suite identity `(issuer, subject)` to a VisiBooks `Person`.
///
/// Identity is `(issuer, subject)` only — never email. Matches an existing
/// person by `(issuer, subject)` (refreshing email/non-empty name) or creates
/// a new person row.
pub async fn resolve_suite_person(
    tx: &mut Tx,
    issuer: &str,
    subject: &str,
    email: &str,
    name: &str,
    now: DateTime<Utc>,
) -> Result<ResolvedPerson, sqlx::Error> {
    let trimmed_email = email.trim();
    let trimmed_name = name.trim();

    if let Some(row) = sqlx::query(
        "SELECT id, issuer, subject, email, name
         FROM people
         WHERE issuer = $1 AND subject = $2",
    )
    .bind(issuer)
    .bind(subject)
    .fetch_optional(&mut **tx)
    .await?
    {
        let existing = person(&row);
        let next_name = if trimmed_name.is_empty() {
            existing.name.as_str()
        } else {
            trimmed_name
        };
        if existing.email == trimmed_email && existing.name == next_name {
            return Ok(ResolvedPerson {
                person: existing,
                outcome: PersonResolution::Existing,
            });
        }
        let updated = sqlx::query(
            "UPDATE people
             SET email = $2, name = $3
             WHERE id = $1
             RETURNING id, issuer, subject, email, name",
        )
        .bind(existing.id)
        .bind(trimmed_email)
        .bind(next_name)
        .fetch_one(&mut **tx)
        .await?;
        return Ok(ResolvedPerson {
            person: person(&updated),
            outcome: PersonResolution::Existing,
        });
    }

    let inserted = sqlx::query(
        "INSERT INTO people (id, issuer, subject, email, name, created_at)
         VALUES ($1, $2, $3, $4, $5, $6)
         ON CONFLICT (issuer, subject) DO UPDATE SET
             email = EXCLUDED.email,
             name = CASE WHEN EXCLUDED.name = '' THEN people.name ELSE EXCLUDED.name END
         RETURNING id, issuer, subject, email, name, (xmax = 0) AS inserted",
    )
    .bind(new_id())
    .bind(issuer)
    .bind(subject)
    .bind(trimmed_email)
    .bind(trimmed_name)
    .bind(now)
    .fetch_one(&mut **tx)
    .await?;

    let outcome = if inserted.get::<bool, _>("inserted") {
        PersonResolution::Created
    } else {
        PersonResolution::Existing
    };

    Ok(ResolvedPerson {
        person: person(&inserted),
        outcome,
    })
}

#[derive(Debug, Clone, Serialize)]
pub struct Company {
    pub id: Uuid,
    pub name: String,
    pub base_currency: String,
    pub fiscal_year_start_month: i16,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub organisation_id: Option<Uuid>,
}

fn company(r: &sqlx::postgres::PgRow) -> Company {
    Company {
        id: r.get("id"),
        name: r.get("name"),
        base_currency: r.get("base_currency"),
        fiscal_year_start_month: r.get("fiscal_year_start_month"),
        organisation_id: r.get("organisation_id"),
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
         RETURNING id, name, base_currency, fiscal_year_start_month, organisation_id",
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
    let r = sqlx::query(
        "SELECT id, name, base_currency, fiscal_year_start_month, organisation_id FROM companies WHERE id = $1",
    )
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
        "SELECT c.id, c.name, c.base_currency, c.fiscal_year_start_month, c.organisation_id, g.role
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

pub async fn grant_count(tx: &mut Tx, company_id: Uuid) -> anyhow::Result<i64> {
    let r = sqlx::query("SELECT count(*) AS n FROM grants WHERE company_id = $1")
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
    pub read_only: bool,
    pub expires_at: Option<DateTime<Utc>>,
    pub paused_at: Option<DateTime<Utc>>,
    pub paused_by: Option<Uuid>,
    pub last_used_at: Option<DateTime<Utc>>,
    pub created_by: Uuid,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub revoked_at: Option<DateTime<Utc>>,
    pub revoked_by: Option<Uuid>,
    pub review_flagged_at: Option<DateTime<Utc>>,
    pub review_reason: Option<String>,
}

const AGENT_KEY_COLS: &str = "id, company_id, name, scopes, read_only, expires_at, paused_at, paused_by, \
                              last_used_at, created_by, created_at, updated_at, revoked_at, revoked_by, \
                              review_flagged_at, review_reason";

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
        read_only: r.get("read_only"),
        expires_at: r.get("expires_at"),
        paused_at: r.get("paused_at"),
        paused_by: r.get("paused_by"),
        last_used_at: r.get("last_used_at"),
        created_by: r.get("created_by"),
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
        revoked_at: r.get("revoked_at"),
        revoked_by: r.get("revoked_by"),
        review_flagged_at: r.get("review_flagged_at"),
        review_reason: r.get("review_reason"),
    }
}

pub struct NewAgentKey<'a> {
    pub company_id: Uuid,
    pub name: &'a str,
    pub key_hash: &'a [u8],
    pub scopes: &'a [Permission],
    pub read_only: bool,
    pub expires_at: Option<DateTime<Utc>>,
    pub created_by: Uuid,
    pub now: DateTime<Utc>,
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
    create_agent_key_with_options(
        tx,
        NewAgentKey {
            company_id,
            name,
            key_hash,
            scopes,
            read_only: false,
            expires_at: None,
            created_by,
            now,
        },
    )
    .await
}

pub async fn create_agent_key_with_options(tx: &mut Tx, new_key: NewAgentKey<'_>) -> anyhow::Result<AgentKey> {
    let id = new_id();
    let s: Vec<&str> = new_key.scopes.iter().map(|p| p.as_str()).collect();
    sqlx::query(
        "INSERT INTO agent_keys (
             id, company_id, name, key_hash, scopes, read_only, expires_at,
             created_by, created_at, updated_at
         ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $9)",
    )
    .bind(id)
    .bind(new_key.company_id)
    .bind(new_key.name)
    .bind(new_key.key_hash)
    .bind(&s)
    .bind(new_key.read_only)
    .bind(new_key.expires_at)
    .bind(new_key.created_by)
    .bind(new_key.now)
    .execute(&mut **tx)
    .await?;
    Ok(AgentKey {
        id,
        company_id: new_key.company_id,
        name: new_key.name.to_owned(),
        scopes: new_key.scopes.to_vec(),
        read_only: new_key.read_only,
        expires_at: new_key.expires_at,
        paused_at: None,
        paused_by: None,
        last_used_at: None,
        created_by: new_key.created_by,
        created_at: new_key.now,
        updated_at: new_key.now,
        revoked_at: None,
        revoked_by: None,
        review_flagged_at: None,
        review_reason: None,
    })
}

pub async fn list_agent_keys(tx: &mut Tx, company_id: Uuid, include_revoked: bool) -> anyhow::Result<Vec<AgentKey>> {
    let sql = format!(
        "SELECT {AGENT_KEY_COLS}
         FROM agent_keys
         WHERE company_id = $1 AND ($2 OR revoked_at IS NULL)
         ORDER BY created_at DESC, id DESC"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(company_id)
        .bind(include_revoked)
        .fetch_all(&mut **tx)
        .await?;
    Ok(rows.iter().map(agent_key).collect())
}

pub async fn get_agent_key(tx: &mut Tx, company_id: Uuid, key_id: Uuid) -> anyhow::Result<Option<AgentKey>> {
    let sql = format!("SELECT {AGENT_KEY_COLS} FROM agent_keys WHERE id = $1 AND company_id = $2");
    let r = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(key_id)
        .bind(company_id)
        .fetch_optional(&mut **tx)
        .await?;
    Ok(r.as_ref().map(agent_key))
}

pub struct UpdateAgentKey<'a> {
    pub name: &'a str,
    pub scopes: &'a [Permission],
    pub read_only: bool,
    pub expires_at: Option<DateTime<Utc>>,
    pub clear_review: bool,
    pub now: DateTime<Utc>,
}

pub async fn update_agent_key(
    tx: &mut Tx,
    company_id: Uuid,
    key_id: Uuid,
    update: UpdateAgentKey<'_>,
) -> anyhow::Result<Option<AgentKey>> {
    let s: Vec<&str> = update.scopes.iter().map(|p| p.as_str()).collect();
    let sql = format!(
        "UPDATE agent_keys
         SET name = $3,
             scopes = $4,
             read_only = $5,
             expires_at = $6,
             review_flagged_at = CASE WHEN $7 THEN NULL ELSE review_flagged_at END,
             review_reason = CASE WHEN $7 THEN NULL ELSE review_reason END,
             updated_at = $8
         WHERE id = $1 AND company_id = $2 AND revoked_at IS NULL
         RETURNING {AGENT_KEY_COLS}"
    );
    let r = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(key_id)
        .bind(company_id)
        .bind(update.name)
        .bind(&s)
        .bind(update.read_only)
        .bind(update.expires_at)
        .bind(update.clear_review)
        .bind(update.now)
        .fetch_optional(&mut **tx)
        .await?;
    Ok(r.as_ref().map(agent_key))
}

pub async fn pause_agent_key(
    tx: &mut Tx,
    company_id: Uuid,
    key_id: Uuid,
    paused_by: Uuid,
    now: DateTime<Utc>,
) -> anyhow::Result<Option<AgentKey>> {
    let sql = format!(
        "UPDATE agent_keys
         SET paused_at = $4, paused_by = $3, updated_at = $4
         WHERE id = $1 AND company_id = $2 AND revoked_at IS NULL AND paused_at IS NULL
         RETURNING {AGENT_KEY_COLS}"
    );
    let r = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(key_id)
        .bind(company_id)
        .bind(paused_by)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await?;
    Ok(r.as_ref().map(agent_key))
}

pub async fn resume_agent_key(
    tx: &mut Tx,
    company_id: Uuid,
    key_id: Uuid,
    now: DateTime<Utc>,
) -> anyhow::Result<Option<AgentKey>> {
    let sql = format!(
        "UPDATE agent_keys
         SET paused_at = NULL, paused_by = NULL, updated_at = $3
         WHERE id = $1 AND company_id = $2 AND revoked_at IS NULL AND paused_at IS NOT NULL
         RETURNING {AGENT_KEY_COLS}"
    );
    let r = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(key_id)
        .bind(company_id)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await?;
    Ok(r.as_ref().map(agent_key))
}

pub async fn revoke_agent_key(
    tx: &mut Tx,
    company_id: Uuid,
    key_id: Uuid,
    revoked_by: Option<Uuid>,
    now: DateTime<Utc>,
) -> anyhow::Result<Option<AgentKey>> {
    let sql = format!(
        "UPDATE agent_keys
         SET revoked_at = $4, revoked_by = $3, review_flagged_at = NULL, review_reason = NULL, updated_at = $4
         WHERE id = $1 AND company_id = $2 AND revoked_at IS NULL
         RETURNING {AGENT_KEY_COLS}"
    );
    let r = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(key_id)
        .bind(company_id)
        .bind(revoked_by)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await?;
    Ok(r.as_ref().map(agent_key))
}

/// Looks up an agent key by its SHA-256 hash regardless of lifecycle state so
/// authentication can distinguish unknown keys from revoked, paused, or expired ones.
pub async fn agent_key_by_hash(tx: &mut Tx, key_hash: &[u8]) -> anyhow::Result<Option<AgentKey>> {
    let sql = format!("SELECT {AGENT_KEY_COLS} FROM agent_keys WHERE key_hash = $1");
    let r = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(key_hash)
        .fetch_optional(&mut **tx)
        .await?;
    Ok(r.as_ref().map(agent_key))
}

/// Records the timestamp of a successful authentication using `key_id`.
pub async fn touch_agent_key_last_used(tx: &mut Tx, key_id: Uuid, now: DateTime<Utc>) -> anyhow::Result<()> {
    // At most one write per key per minute, so concurrent requests on one key
    // do not serialize on its row.
    sqlx::query(
        "UPDATE agent_keys SET last_used_at = $2
         WHERE id = $1 AND (last_used_at IS NULL OR last_used_at < $2 - interval '1 minute')",
    )
    .bind(key_id)
    .bind(now)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Resolves a deterministic owner's OIDC `subject` for `company_id`, preferring
/// suite-linked owners over legacy `rails-import` rows.
///
/// Used when an agent key or background system actor needs to check the
/// company's entitlement against the suite accounts service.
pub async fn company_owner_subject(tx: &mut Tx, company_id: Uuid) -> anyhow::Result<Option<String>> {
    let row = sqlx::query(
        "SELECT p.subject
         FROM grants g
         JOIN people p ON p.id = g.person_id
         WHERE g.company_id = $1 AND g.role = 'owner'
         ORDER BY (p.issuer = $2) ASC, g.created_at ASC, g.person_id ASC
         LIMIT 1",
    )
    .bind(company_id)
    .bind(RAILS_IMPORT_ISSUER)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.map(|r| r.get("subject")))
}

/// Creates a hosted company belonging to `organisation_id`.
///
/// Does not write a `grants` row: on hosted installs the organisation's owner
/// and admins get computed roles from live membership on each check.
pub async fn create_company_in_organisation(
    tx: &mut Tx,
    name: &str,
    base_currency: &str,
    fiscal_year_start_month: i16,
    organisation_id: Uuid,
    now: DateTime<Utc>,
) -> anyhow::Result<Company> {
    let id = new_id();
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
    .bind(now)
    .fetch_one(&mut **tx)
    .await?;
    Ok(company(&r))
}

/// Returns every candidate company for a hosted person's company list:
/// companies belonging to any of `organisation_ids` plus companies where the
/// person holds an explicit grant, paired with their stored grant role (if any),
/// deterministically ordered by `(name, id)`.
pub async fn hosted_candidate_companies(
    tx: &mut Tx,
    person_id: Uuid,
    organisation_ids: &[Uuid],
) -> anyhow::Result<Vec<(Company, Option<Role>)>> {
    let rows = sqlx::query(
        "SELECT c.id, c.name, c.base_currency, c.fiscal_year_start_month, c.organisation_id, g.role
         FROM companies c
         LEFT JOIN grants g ON g.company_id = c.id AND g.person_id = $1
         WHERE c.organisation_id = ANY($2) OR g.person_id IS NOT NULL
         ORDER BY c.name, c.id",
    )
    .bind(person_id)
    .bind(organisation_ids)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows
        .iter()
        .map(|r| {
            let role = r.get::<Option<&str>, _>("role").and_then(Role::parse);
            (company(r), role)
        })
        .collect())
}

/// Finds an existing person by `(issuer, subject)` without overwriting their
/// stored email or name, or inserts a new person row when absent.
pub async fn find_or_create_person_by_subject(
    tx: &mut Tx,
    issuer: &str,
    subject: &str,
    email: &str,
    name: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<Person> {
    if let Some(row) = sqlx::query(
        "SELECT id, issuer, subject, email, name
         FROM people
         WHERE issuer = $1 AND subject = $2",
    )
    .bind(issuer)
    .bind(subject)
    .fetch_optional(&mut **tx)
    .await?
    {
        return Ok(person(&row));
    }
    let inserted = sqlx::query(
        "INSERT INTO people (id, issuer, subject, email, name, created_at)
         VALUES ($1, $2, $3, $4, $5, $6)
         ON CONFLICT (issuer, subject) DO NOTHING
         RETURNING id, issuer, subject, email, name",
    )
    .bind(new_id())
    .bind(issuer)
    .bind(subject)
    .bind(email.trim())
    .bind(name.trim())
    .bind(now)
    .fetch_optional(&mut **tx)
    .await?;
    if let Some(row) = inserted {
        return Ok(person(&row));
    }
    let row = sqlx::query(
        "SELECT id, issuer, subject, email, name
         FROM people
         WHERE issuer = $1 AND subject = $2",
    )
    .bind(issuer)
    .bind(subject)
    .fetch_one(&mut **tx)
    .await?;
    Ok(person(&row))
}

/// Returns every non-legacy-import person matching OIDC `subject`.
pub async fn people_by_subject(tx: &mut Tx, subject: &str) -> anyhow::Result<Vec<Person>> {
    let rows = sqlx::query(
        "SELECT id, issuer, subject, email, name
         FROM people
         WHERE subject = $1 AND issuer <> $2
         ORDER BY created_at ASC, id ASC",
    )
    .bind(subject)
    .bind(RAILS_IMPORT_ISSUER)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.iter().map(person).collect())
}

/// Returns every company belonging to `organisation_id`, deterministically ordered.
pub async fn companies_in_organisation(tx: &mut Tx, organisation_id: Uuid) -> anyhow::Result<Vec<Company>> {
    let rows = sqlx::query(
        "SELECT id, name, base_currency, fiscal_year_start_month, organisation_id
         FROM companies
         WHERE organisation_id = $1
         ORDER BY id ASC",
    )
    .bind(organisation_id)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.iter().map(company).collect())
}

/// Returns every distinct suite `organisation_id` that currently owns at least one company.
pub async fn distinct_company_organisations(tx: &mut Tx) -> anyhow::Result<Vec<Uuid>> {
    let rows = sqlx::query(
        "SELECT DISTINCT organisation_id
         FROM companies
         WHERE organisation_id IS NOT NULL
         ORDER BY organisation_id ASC",
    )
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.iter().map(|r| r.get("organisation_id")).collect())
}

/// Returns every non-legacy-import person who currently holds a company grant
/// or owns a non-revoked agent key on any company in `organisation_id`.
pub async fn people_with_access_in_organisation(tx: &mut Tx, organisation_id: Uuid) -> anyhow::Result<Vec<Person>> {
    let rows = sqlx::query(
        "SELECT DISTINCT p.id, p.issuer, p.subject, p.email, p.name
         FROM people p
         WHERE p.issuer <> $2
           AND (
               EXISTS (
                   SELECT 1
                   FROM grants g
                   JOIN companies c ON c.id = g.company_id
                   WHERE c.organisation_id = $1 AND g.person_id = p.id
               )
               OR EXISTS (
                   SELECT 1
                   FROM agent_keys ak
                   JOIN companies c ON c.id = ak.company_id
                   WHERE c.organisation_id = $1 AND ak.created_by = p.id AND ak.revoked_at IS NULL
               )
           )
         ORDER BY p.id ASC",
    )
    .bind(organisation_id)
    .bind(RAILS_IMPORT_ISSUER)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.iter().map(person).collect())
}

/// Revokes every non-revoked agent key owned (`created_by`) by `person_id` on `company_id`.
pub async fn revoke_agent_keys_owned_by(
    tx: &mut Tx,
    company_id: Uuid,
    person_id: Uuid,
    now: DateTime<Utc>,
) -> anyhow::Result<Vec<AgentKey>> {
    let sql = format!(
        "UPDATE agent_keys
         SET revoked_at = $3, revoked_by = NULL, review_flagged_at = NULL, review_reason = NULL, updated_at = $3
         WHERE company_id = $1 AND created_by = $2 AND revoked_at IS NULL
         RETURNING {AGENT_KEY_COLS}"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(company_id)
        .bind(person_id)
        .bind(now)
        .fetch_all(&mut **tx)
        .await?;
    Ok(rows.iter().map(agent_key).collect())
}

/// Flags every active (non-revoked) agent key on `company_id` NOT owned by
/// any person in `exclude_person_ids` for owner review.
pub async fn flag_other_agent_keys_for_review(
    tx: &mut Tx,
    company_id: Uuid,
    exclude_person_ids: &[Uuid],
    reason: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<Vec<AgentKey>> {
    let sql = format!(
        "UPDATE agent_keys
         SET review_flagged_at = $4, review_reason = $3, updated_at = $4
         WHERE company_id = $1
           AND revoked_at IS NULL
           AND NOT (created_by = ANY($2))
         RETURNING {AGENT_KEY_COLS}"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(company_id)
        .bind(exclude_person_ids)
        .bind(reason)
        .bind(now)
        .fetch_all(&mut **tx)
        .await?;
    Ok(rows.iter().map(agent_key).collect())
}

/// Suspends (pauses) every active, non-paused agent key on `company_id`.
pub async fn suspend_company_agent_keys(
    tx: &mut Tx,
    company_id: Uuid,
    now: DateTime<Utc>,
) -> anyhow::Result<Vec<AgentKey>> {
    let sql = format!(
        "UPDATE agent_keys
         SET paused_at = $2, paused_by = NULL, updated_at = $2
         WHERE company_id = $1 AND revoked_at IS NULL AND paused_at IS NULL
         RETURNING {AGENT_KEY_COLS}"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(company_id)
        .bind(now)
        .fetch_all(&mut **tx)
        .await?;
    Ok(rows.iter().map(agent_key).collect())
}

/// Lists all company IDs in deterministic order (used by background workers
/// that process companies one by one inside company-scoped transactions).
pub async fn list_all_company_ids(tx: &mut Tx) -> anyhow::Result<Vec<Uuid>> {
    let rows = sqlx::query_scalar::<_, Uuid>("SELECT id FROM companies ORDER BY id ASC")
        .fetch_all(&mut **tx)
        .await?;
    Ok(rows)
}

/// Grants `agent_key_id` access to each company in `company_ids` (idempotent).
pub async fn grant_agent_key_companies(
    tx: &mut Tx,
    agent_key_id: Uuid,
    company_ids: &[Uuid],
    now: DateTime<Utc>,
) -> anyhow::Result<()> {
    for &company_id in company_ids {
        sqlx::query(
            "INSERT INTO agent_key_entity_grants (agent_key_id, granted_company_id, created_at)
             VALUES ($1, $2, $3)
             ON CONFLICT (agent_key_id, granted_company_id) DO NOTHING",
        )
        .bind(agent_key_id)
        .bind(company_id)
        .bind(now)
        .execute(&mut **tx)
        .await?;
    }
    Ok(())
}

/// Returns the company IDs explicitly granted to `agent_key_id` in deterministic
/// order (`granted_company_id ASC`). Empty for single-company keys bound solely
/// via `agent_keys.company_id`.
pub async fn list_agent_key_granted_company_ids(tx: &mut Tx, agent_key_id: Uuid) -> anyhow::Result<Vec<Uuid>> {
    let rows = sqlx::query_scalar::<_, Uuid>(
        "SELECT granted_company_id
         FROM agent_key_entity_grants
         WHERE agent_key_id = $1
         ORDER BY granted_company_id ASC",
    )
    .bind(agent_key_id)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows)
}

/// Creates an agent key and records explicit multi-company entity grants for
/// every company in `granted_company_ids` in the same transaction.
pub async fn create_multi_company_agent_key(
    tx: &mut Tx,
    new_key: NewAgentKey<'_>,
    granted_company_ids: &[Uuid],
) -> anyhow::Result<AgentKey> {
    let now = new_key.now;
    let key = create_agent_key_with_options(tx, new_key).await?;
    grant_agent_key_companies(tx, key.id, granted_company_ids, now).await?;
    Ok(key)
}

/// Minimum interval between writes to `agent_keys.last_used_at`.
pub const AGENT_KEY_TOUCH_INTERVAL: chrono::Duration = chrono::Duration::minutes(1);

/// Returns `true` when `last_used_at` is unset or older than
/// [`AGENT_KEY_TOUCH_INTERVAL`] relative to `now`, matching the SQL guard in
/// [`touch_agent_key_last_used`].
pub fn agent_key_needs_last_used_touch(last_used_at: Option<DateTime<Utc>>, now: DateTime<Utc>) -> bool {
    last_used_at.is_none_or(|prev| prev < now - AGENT_KEY_TOUCH_INTERVAL)
}

/// Looks up an agent key by its SHA-256 hash directly on the pool without
/// opening an explicit transaction.
pub async fn agent_key_by_hash_pool(pool: &sqlx::PgPool, key_hash: &[u8]) -> anyhow::Result<Option<AgentKey>> {
    let sql = format!("SELECT {AGENT_KEY_COLS} FROM agent_keys WHERE key_hash = $1");
    let r = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(key_hash)
        .fetch_optional(pool)
        .await?;
    Ok(r.as_ref().map(agent_key))
}

/// Updates `agent_keys.last_used_at` directly on the pool without an explicit
/// transaction, guarded so at most one write occurs per key per minute.
pub async fn touch_agent_key_last_used_pool(
    pool: &sqlx::PgPool,
    key_id: Uuid,
    now: DateTime<Utc>,
) -> anyhow::Result<()> {
    sqlx::query(
        "UPDATE agent_keys SET last_used_at = $2
         WHERE id = $1 AND (last_used_at IS NULL OR last_used_at < $2 - interval '1 minute')",
    )
    .bind(key_id)
    .bind(now)
    .execute(pool)
    .await?;
    Ok(())
}

/// Looks up an existing person by `(issuer, subject)` directly on the pool
/// without opening a transaction (fast path for authenticated requests whose
/// profile fields have not changed).
pub async fn find_person_by_subject_pool(
    pool: &sqlx::PgPool,
    issuer: &str,
    subject: &str,
) -> anyhow::Result<Option<Person>> {
    let r = sqlx::query(
        "SELECT id, issuer, subject, email, name
         FROM people
         WHERE issuer = $1 AND subject = $2",
    )
    .bind(issuer)
    .bind(subject)
    .fetch_optional(pool)
    .await?;
    Ok(r.as_ref().map(person))
}

/// Returns the company IDs explicitly granted to `agent_key_id` directly on
/// the pool without opening an explicit transaction.
pub async fn list_agent_key_granted_company_ids_pool(
    pool: &sqlx::PgPool,
    agent_key_id: Uuid,
) -> anyhow::Result<Vec<Uuid>> {
    let rows = sqlx::query_scalar::<_, Uuid>(
        "SELECT granted_company_id
         FROM agent_key_entity_grants
         WHERE agent_key_id = $1
         ORDER BY granted_company_id ASC",
    )
    .bind(agent_key_id)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}
