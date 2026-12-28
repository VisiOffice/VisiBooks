//! Storage for persisted per-message email ingest routing decisions (#100).
//!
//! Every query runs inside a company-scoped [`Tx`] protected by forced RLS on
//! `email_ingest_routes`.

use chrono::{DateTime, Utc};
use sqlx::Row;
use uuid::Uuid;
use visibooks_domain::email_ingest::{IngestRoute, StoredRouteDecision};

use crate::{Tx, new_id};

const ROUTE_COLS: &str = "id, message_id, route, forward_to, contact_id, email_from, created_at, updated_at";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmailIngestRouteRow {
    pub id: Uuid,
    pub message_id: String,
    pub route: IngestRoute,
    pub forward_to: Option<String>,
    pub contact_id: Option<Uuid>,
    pub email_from: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl EmailIngestRouteRow {
    pub fn as_stored_decision(&self) -> StoredRouteDecision {
        StoredRouteDecision {
            route: self.route,
            forward_to: self.forward_to.clone(),
        }
    }
}

fn from_row(r: &sqlx::postgres::PgRow) -> anyhow::Result<EmailIngestRouteRow> {
    let raw_route: &str = r.get("route");
    let route = IngestRoute::parse(raw_route)
        .ok_or_else(|| anyhow::anyhow!("invalid email_ingest_routes.route in db: {raw_route}"))?;
    Ok(EmailIngestRouteRow {
        id: r.get("id"),
        message_id: r.get("message_id"),
        route,
        forward_to: r.get("forward_to"),
        contact_id: r.get("contact_id"),
        email_from: r.get("email_from"),
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
    })
}

/// Acquires a transaction-scoped advisory lock on `(company_id, message_id)` so
/// concurrent attachment posts or retries for the same message serialize cleanly
/// before reading or inserting the routing decision.
pub async fn lock_message_route(tx: &mut Tx, company_id: Uuid, message_id: &str) -> anyhow::Result<()> {
    sqlx::query(
        "SELECT pg_advisory_xact_lock(hashtextextended('visibooks_email_ingest_route:' || $1::text || ':' || $2, 0))",
    )
    .bind(company_id)
    .bind(message_id)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Loads the persisted routing decision for `message_id` in the current company
/// (locking the row `FOR UPDATE` if it exists).
pub async fn find_route_for_update(tx: &mut Tx, message_id: &str) -> anyhow::Result<Option<EmailIngestRouteRow>> {
    let sql = format!("SELECT {ROUTE_COLS} FROM email_ingest_routes WHERE message_id = $1 FOR UPDATE");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(message_id)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(from_row).transpose()
}

/// Persists ONE routing decision for `(company_id, message_id)`.
#[allow(clippy::too_many_arguments)]
pub async fn insert_route(
    tx: &mut Tx,
    company_id: Uuid,
    message_id: &str,
    route: IngestRoute,
    forward_to: Option<&str>,
    contact_id: Option<Uuid>,
    email_from: Option<&str>,
    now: DateTime<Utc>,
) -> anyhow::Result<EmailIngestRouteRow> {
    let id = new_id();
    let sql = format!(
        "INSERT INTO email_ingest_routes (
             id, company_id, message_id, route, forward_to, contact_id, email_from, created_at, updated_at
         ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $8)
         RETURNING {ROUTE_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(company_id)
        .bind(message_id)
        .bind(route.as_str())
        .bind(forward_to)
        .bind(contact_id)
        .bind(email_from)
        .bind(now)
        .fetch_one(&mut **tx)
        .await?;
    from_row(&row)
}
