//! Persistence for suite membership webhook deduplication and pending company
//! grants keyed by suite invitation id (issue #231).

use chrono::{DateTime, Utc};
use serde::Serialize;
use sqlx::Row;
use uuid::Uuid;
use visibooks_domain::permissions::Role;

use crate::{Tx, new_id};

/// Records an inbound suite webhook event id.
///
/// Returns `Ok(true)` if the event id is new and was inserted, or `Ok(false)`
/// if it was already processed (retry/duplicate).
pub async fn record_webhook_event(
    tx: &mut Tx,
    id: Uuid,
    event_type: &str,
    organisation_id: Uuid,
    occurred_at: DateTime<Utc>,
    received_at: DateTime<Utc>,
) -> anyhow::Result<bool> {
    let row = sqlx::query(
        "INSERT INTO suite_webhook_events (id, event_type, organisation_id, occurred_at, received_at)
         VALUES ($1, $2, $3, $4, $5)
         ON CONFLICT (id) DO NOTHING
         RETURNING id",
    )
    .bind(id)
    .bind(event_type)
    .bind(organisation_id)
    .bind(occurred_at)
    .bind(received_at)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.is_some())
}

/// Deletes webhook dedupe records received strictly before `cutoff`.
pub async fn prune_old_webhook_events(tx: &mut Tx, cutoff: DateTime<Utc>) -> anyhow::Result<u64> {
    let res = sqlx::query("DELETE FROM suite_webhook_events WHERE received_at < $1")
        .bind(cutoff)
        .execute(&mut **tx)
        .await?;
    Ok(res.rows_affected())
}

#[derive(Debug, Clone, Serialize)]
pub struct PendingGrant {
    pub id: Uuid,
    pub company_id: Uuid,
    pub organisation_id: Uuid,
    pub invitation_id: Uuid,
    pub email: String,
    pub role: Role,
    pub invited_by: Uuid,
    pub expires_at: Option<DateTime<Utc>>,
    pub accepted_at: Option<DateTime<Utc>>,
    pub accepted_by: Option<Uuid>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

const PENDING_GRANT_COLS: &str = "id, company_id, organisation_id, invitation_id, email, role, \
                                  invited_by, expires_at, accepted_at, accepted_by, created_at, updated_at";

fn pending_grant(r: &sqlx::postgres::PgRow) -> Option<PendingGrant> {
    let role = Role::parse(r.get::<&str, _>("role"))?;
    Some(PendingGrant {
        id: r.get("id"),
        company_id: r.get("company_id"),
        organisation_id: r.get("organisation_id"),
        invitation_id: r.get("invitation_id"),
        email: r.get("email"),
        role,
        invited_by: r.get("invited_by"),
        expires_at: r.get("expires_at"),
        accepted_at: r.get("accepted_at"),
        accepted_by: r.get("accepted_by"),
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
    })
}

pub struct NewPendingGrant<'a> {
    pub company_id: Uuid,
    pub organisation_id: Uuid,
    pub invitation_id: Uuid,
    pub email: &'a str,
    pub role: Role,
    pub invited_by: Uuid,
    pub expires_at: Option<DateTime<Utc>>,
    pub now: DateTime<Utc>,
}

/// Inserts or updates a pending grant keyed by `(company_id, invitation_id)`.
/// Must run inside a company-scoped transaction (`Store::begin(company_id)`).
pub async fn upsert_pending_grant(tx: &mut Tx, input: NewPendingGrant<'_>) -> anyhow::Result<PendingGrant> {
    let id = new_id();
    let sql = format!(
        "INSERT INTO pending_grants (
             id, company_id, organisation_id, invitation_id, email, role,
             invited_by, expires_at, created_at, updated_at
         ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $9)
         ON CONFLICT (company_id, invitation_id) DO UPDATE SET
             email = EXCLUDED.email,
             role = EXCLUDED.role,
             invited_by = EXCLUDED.invited_by,
             expires_at = EXCLUDED.expires_at,
             updated_at = EXCLUDED.updated_at
         RETURNING {PENDING_GRANT_COLS}"
    );
    let r = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(input.company_id)
        .bind(input.organisation_id)
        .bind(input.invitation_id)
        .bind(input.email)
        .bind(input.role.as_str())
        .bind(input.invited_by)
        .bind(input.expires_at)
        .bind(input.now)
        .fetch_one(&mut **tx)
        .await?;
    pending_grant(&r).ok_or_else(|| anyhow::anyhow!("invalid role stored in pending_grants"))
}

/// Lists unaccepted pending grants for `company_id`.
/// Must run inside a company-scoped transaction (`Store::begin(company_id)`).
pub async fn list_pending_grants(tx: &mut Tx, company_id: Uuid) -> anyhow::Result<Vec<PendingGrant>> {
    let sql = format!(
        "SELECT {PENDING_GRANT_COLS}
         FROM pending_grants
         WHERE company_id = $1 AND accepted_at IS NULL
         ORDER BY created_at ASC, id ASC"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(company_id)
        .fetch_all(&mut **tx)
        .await?;
    Ok(rows.iter().filter_map(pending_grant).collect())
}

/// Looks up one pending grant by `(company_id, invitation_id)`.
/// Must run inside a company-scoped transaction (`Store::begin(company_id)`).
pub async fn get_pending_grant_by_invitation(
    tx: &mut Tx,
    company_id: Uuid,
    invitation_id: Uuid,
) -> anyhow::Result<Option<PendingGrant>> {
    let sql = format!(
        "SELECT {PENDING_GRANT_COLS}
         FROM pending_grants
         WHERE company_id = $1 AND invitation_id = $2"
    );
    let r = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(company_id)
        .bind(invitation_id)
        .fetch_optional(&mut **tx)
        .await?;
    Ok(r.as_ref().and_then(pending_grant))
}

/// Locks and returns one pending grant by `(company_id, invitation_id)` for acceptance.
pub async fn lock_pending_grant_by_invitation(
    tx: &mut Tx,
    company_id: Uuid,
    invitation_id: Uuid,
) -> anyhow::Result<Option<PendingGrant>> {
    let sql = format!(
        "SELECT {PENDING_GRANT_COLS}
         FROM pending_grants
         WHERE company_id = $1 AND invitation_id = $2
         FOR UPDATE"
    );
    let r = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(company_id)
        .bind(invitation_id)
        .fetch_optional(&mut **tx)
        .await?;
    Ok(r.as_ref().and_then(pending_grant))
}

/// Marks a pending grant as accepted if it has not been accepted yet.
pub async fn mark_pending_grant_accepted(
    tx: &mut Tx,
    id: Uuid,
    person_id: Uuid,
    now: DateTime<Utc>,
) -> anyhow::Result<Option<PendingGrant>> {
    let sql = format!(
        "UPDATE pending_grants
         SET accepted_at = $3, accepted_by = $2, updated_at = $3
         WHERE id = $1 AND accepted_at IS NULL
         RETURNING {PENDING_GRANT_COLS}"
    );
    let r = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(person_id)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await?;
    Ok(r.as_ref().and_then(pending_grant))
}
