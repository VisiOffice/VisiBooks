//! Durable, reusable Payvy idempotency receipt storage (`payvy_receipts`).
//!
//! Every query runs inside a company-scoped [`Tx`] protected by forced
//! row-level security. Built as a generic helper so `#95` (`bill`) and `#96`
//! (`vendor_payment`) share one receipt table and concurrency protocol.

use std::fmt;

use chrono::{DateTime, Utc};
use sqlx::{Acquire, Row};
use uuid::Uuid;
use visibooks_domain::payvy::PayvyReceiptKind;

use crate::import::UpsertOutcome;
use crate::{Tx, new_id};

const PG_UNIQUE_VIOLATION: &str = "23505";
const PG_DEADLOCK_DETECTED: &str = "40P01";
const PG_LOCK_NOT_AVAILABLE: &str = "55P03";
const PG_SERIALIZATION_FAILURE: &str = "40001";

/// Returns `true` when `err` is a PostgreSQL deadlock, lock timeout, or
/// serialization failure that callers should retry with the same key and body.
pub fn is_pg_busy_sqlx(err: &sqlx::Error) -> bool {
    matches!(
        err,
        sqlx::Error::Database(db)
            if matches!(
                db.code().as_deref(),
                Some(PG_DEADLOCK_DETECTED | PG_LOCK_NOT_AVAILABLE | PG_SERIALIZATION_FAILURE)
            )
    )
}

/// Walks an [`anyhow::Error`] chain and returns `true` if any cause is a
/// PostgreSQL deadlock, lock timeout, or serialization failure.
pub fn is_pg_busy_anyhow(err: &anyhow::Error) -> bool {
    err.chain()
        .any(|cause| cause.downcast_ref::<sqlx::Error>().is_some_and(is_pg_busy_sqlx))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PayvyReceipt {
    pub id: Uuid,
    pub company_id: Uuid,
    pub kind: PayvyReceiptKind,
    pub external_id: String,
    pub body_hash: String,
    pub resource_id: Option<Uuid>,
    pub bank_account_id: Option<Uuid>,
    pub request_method: Option<String>,
    pub request_path: Option<String>,
    pub response_status: Option<i16>,
    pub response_body: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Outcome of [`claim_receipt`] for `(company_id, kind, external_id)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClaimOutcome {
    /// This transaction inserted the receipt and holds its row lock; proceed
    /// to create the underlying resource and call [`attach_resource`].
    Claimed(PayvyReceipt),
    /// A committed receipt already exists with the identical `body_hash`,
    /// locked `FOR UPDATE`.
    Replay(PayvyReceipt),
    /// A committed receipt already exists with a different `body_hash`.
    BodyMismatch { receipt_id: Uuid, existing_hash: String },
}

#[derive(Debug)]
pub enum PayvyStoreError {
    Busy,
    DuplicateKey,
    DuplicateResource,
    Db(anyhow::Error),
}

impl fmt::Display for PayvyStoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PayvyStoreError::Busy => f.write_str("ledger is busy; retry the same request"),
            PayvyStoreError::DuplicateKey => f.write_str("duplicate payvy receipt key"),
            PayvyStoreError::DuplicateResource => f.write_str("duplicate payvy receipt resource_id"),
            PayvyStoreError::Db(e) => fmt::Display::fmt(e, f),
        }
    }
}

impl std::error::Error for PayvyStoreError {}

fn map_err(e: sqlx::Error) -> PayvyStoreError {
    if is_pg_busy_sqlx(&e) {
        return PayvyStoreError::Busy;
    }
    if let sqlx::Error::Database(ref db) = e
        && db.code().as_deref() == Some(PG_UNIQUE_VIOLATION)
    {
        match db.constraint() {
            Some("payvy_receipts_company_kind_external_id_unique") => return PayvyStoreError::DuplicateKey,
            Some("payvy_receipts_company_kind_resource_unique") => return PayvyStoreError::DuplicateResource,
            _ => {}
        }
    }
    PayvyStoreError::Db(e.into())
}

const COLS: &str = "id, company_id, kind, external_id, body_hash, resource_id, bank_account_id, \
    request_method, request_path, response_status, response_body, created_at, updated_at";

fn from_row(r: &sqlx::postgres::PgRow) -> anyhow::Result<PayvyReceipt> {
    let raw_kind: &str = r.get("kind");
    let kind = PayvyReceiptKind::parse(raw_kind)
        .ok_or_else(|| anyhow::anyhow!("invalid payvy_receipts.kind in db: {raw_kind}"))?;
    Ok(PayvyReceipt {
        id: r.get("id"),
        company_id: r.get("company_id"),
        kind,
        external_id: r.get("external_id"),
        body_hash: r.get("body_hash"),
        resource_id: r.get("resource_id"),
        bank_account_id: r.get("bank_account_id"),
        request_method: r.get("request_method"),
        request_path: r.get("request_path"),
        response_status: r.get("response_status"),
        response_body: r.get("response_body"),
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
    })
}

/// Race-safely claims or finds a receipt for `(company_id, kind, external_id)`.
///
/// Uses `INSERT ... ON CONFLICT (company_id, kind, external_id) DO NOTHING`:
/// - If a concurrent transaction inserted the same key and has not yet
///   committed, PostgreSQL blocks here on its transaction lock.
/// - If the competitor commits, this insert yields 0 rows and we immediately
///   `SELECT ... FOR UPDATE` to inspect the committed `body_hash` and
///   `resource_id`.
/// - If the competitor rolls back, this insert succeeds and claims the key.
///
/// Shared by bill (`PayvyReceiptKind::Bill`) and vendor payment
/// (`PayvyReceiptKind::VendorPayment`) recording.
pub async fn claim_receipt(
    tx: &mut Tx,
    company_id: Uuid,
    kind: PayvyReceiptKind,
    external_id: &str,
    body_hash: &str,
    now: DateTime<Utc>,
) -> Result<ClaimOutcome, PayvyStoreError> {
    let id = new_id();
    let insert_sql = format!(
        "INSERT INTO payvy_receipts ( \
             id, company_id, kind, external_id, body_hash, created_at, updated_at \
         ) VALUES ($1, $2, $3, $4, $5, $6, $6) \
         ON CONFLICT (company_id, kind, external_id) DO NOTHING \
         RETURNING {COLS}"
    );
    let inserted = sqlx::query(sqlx::AssertSqlSafe(insert_sql))
        .bind(id)
        .bind(company_id)
        .bind(kind.as_str())
        .bind(external_id)
        .bind(body_hash)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await
        .map_err(map_err)?;

    if let Some(row) = inserted {
        let receipt = from_row(&row).map_err(PayvyStoreError::Db)?;
        return Ok(ClaimOutcome::Claimed(receipt));
    }

    let select_sql = format!(
        "SELECT {COLS} \
         FROM payvy_receipts \
         WHERE kind = $1 AND external_id = $2 \
         FOR UPDATE"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(select_sql))
        .bind(kind.as_str())
        .bind(external_id)
        .fetch_one(&mut **tx)
        .await
        .map_err(map_err)?;
    let existing = from_row(&row).map_err(PayvyStoreError::Db)?;

    if existing.body_hash != body_hash {
        return Ok(ClaimOutcome::BodyMismatch {
            receipt_id: existing.id,
            existing_hash: existing.body_hash,
        });
    }
    Ok(ClaimOutcome::Replay(existing))
}

/// Attaches the newly created `resource_id` (and optional `bank_account_id` for
/// `#96` vendor payments) onto a claimed receipt inside the same transaction.
pub async fn attach_resource(
    tx: &mut Tx,
    receipt_id: Uuid,
    resource_id: Uuid,
    bank_account_id: Option<Uuid>,
    now: DateTime<Utc>,
) -> Result<PayvyReceipt, PayvyStoreError> {
    let sql = format!(
        "UPDATE payvy_receipts \
         SET resource_id = $2, bank_account_id = $3, updated_at = $4 \
         WHERE id = $1 \
         RETURNING {COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(receipt_id)
        .bind(resource_id)
        .bind(bank_account_id)
        .bind(now)
        .fetch_one(&mut **tx)
        .await
        .map_err(map_err)?;
    from_row(&row).map_err(PayvyStoreError::Db)
}

/// Attaches a cached non-5xx HTTP response onto a claimed `http_idempotency`
/// receipt inside the same transaction. Refuses 5xx statuses.
pub async fn attach_http_response(
    tx: &mut Tx,
    receipt_id: Uuid,
    request_method: &str,
    request_path: &str,
    response_status: u16,
    response_body: &str,
    now: DateTime<Utc>,
) -> Result<PayvyReceipt, PayvyStoreError> {
    if !(100..500).contains(&response_status) {
        return Err(PayvyStoreError::Db(anyhow::anyhow!(
            "cannot cache HTTP status {response_status} on idempotency receipt"
        )));
    }
    let sql = format!(
        "UPDATE payvy_receipts \
         SET request_method = $2, request_path = $3, response_status = $4, \
             response_body = $5, updated_at = $6 \
         WHERE id = $1 \
         RETURNING {COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(receipt_id)
        .bind(request_method)
        .bind(request_path)
        .bind(response_status as i16)
        .bind(response_body)
        .bind(now)
        .fetch_one(&mut **tx)
        .await
        .map_err(map_err)?;
    from_row(&row).map_err(PayvyStoreError::Db)
}

/// Locks and returns the receipt for `(kind, external_id)` in the current company.
pub async fn get_by_external_id_for_update(
    tx: &mut Tx,
    kind: PayvyReceiptKind,
    external_id: &str,
) -> Result<Option<PayvyReceipt>, PayvyStoreError> {
    let sql = format!(
        "SELECT {COLS} \
         FROM payvy_receipts \
         WHERE kind = $1 AND external_id = $2 \
         FOR UPDATE"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(kind.as_str())
        .bind(external_id)
        .fetch_optional(&mut **tx)
        .await
        .map_err(map_err)?;
    row.as_ref().map(from_row).transpose().map_err(PayvyStoreError::Db)
}

/// Locks and returns the receipt for `(kind, resource_id)` in the current company.
pub async fn get_by_resource_id_for_update(
    tx: &mut Tx,
    kind: PayvyReceiptKind,
    resource_id: Uuid,
) -> Result<Option<PayvyReceipt>, PayvyStoreError> {
    let sql = format!(
        "SELECT {COLS} \
         FROM payvy_receipts \
         WHERE kind = $1 AND resource_id = $2 \
         FOR UPDATE"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(kind.as_str())
        .bind(resource_id)
        .fetch_optional(&mut **tx)
        .await
        .map_err(map_err)?;
    row.as_ref().map(from_row).transpose().map_err(PayvyStoreError::Db)
}

/// Lists all Payvy receipts in the current company ordered by `(created_at, id)`.
pub async fn list(tx: &mut Tx, kind: Option<PayvyReceiptKind>) -> anyhow::Result<Vec<PayvyReceipt>> {
    let sql = format!(
        "SELECT {COLS} \
         FROM payvy_receipts \
         WHERE ($1::text IS NULL OR kind = $1) \
         ORDER BY created_at ASC, id ASC"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(kind.map(PayvyReceiptKind::as_str))
        .fetch_all(&mut **tx)
        .await?;
    rows.iter().map(from_row).collect()
}

/// Payload for idempotently importing a Rails `books_payvy_receipts` row.
pub struct ImportPayvyReceipt<'a> {
    pub kind: PayvyReceiptKind,
    pub external_id: &'a str,
    pub body_hash: &'a str,
    pub resource_id: Option<Uuid>,
    pub bank_account_id: Option<Uuid>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Idempotently upserts an imported `books_payvy_receipts` row inside a
/// savepoint so a colliding row never poisons the enclosing import transaction.
pub async fn upsert_for_import(
    tx: &mut Tx,
    company_id: Uuid,
    existing_id: Option<Uuid>,
    rec: &ImportPayvyReceipt<'_>,
) -> Result<(PayvyReceipt, UpsertOutcome), PayvyStoreError> {
    let mut sp = tx.begin().await.map_err(map_err)?;

    if let Some(id) = existing_id {
        let sel = format!("SELECT {COLS} FROM payvy_receipts WHERE id = $1");
        if let Some(row) = sqlx::query(sqlx::AssertSqlSafe(sel))
            .bind(id)
            .fetch_optional(&mut *sp)
            .await
            .map_err(map_err)?
        {
            let current = from_row(&row).map_err(PayvyStoreError::Db)?;
            if current.kind == rec.kind
                && current.external_id == rec.external_id
                && current.body_hash == rec.body_hash
                && current.resource_id == rec.resource_id
                && current.bank_account_id == rec.bank_account_id
            {
                sp.commit().await.map_err(map_err)?;
                return Ok((current, UpsertOutcome::Unchanged));
            }

            let upd = format!(
                "UPDATE payvy_receipts \
                 SET kind = $2, external_id = $3, body_hash = $4, \
                     resource_id = $5, bank_account_id = $6, updated_at = $7 \
                 WHERE id = $1 \
                 RETURNING {COLS}"
            );
            let res = sqlx::query(sqlx::AssertSqlSafe(upd))
                .bind(id)
                .bind(rec.kind.as_str())
                .bind(rec.external_id)
                .bind(rec.body_hash)
                .bind(rec.resource_id)
                .bind(rec.bank_account_id)
                .bind(rec.updated_at)
                .fetch_one(&mut *sp)
                .await;
            return match res {
                Ok(r) => {
                    sp.commit().await.map_err(map_err)?;
                    Ok((from_row(&r).map_err(PayvyStoreError::Db)?, UpsertOutcome::Updated))
                }
                Err(e) => {
                    sp.rollback().await.ok();
                    Err(map_err(e))
                }
            };
        }
    }

    let id = existing_id.unwrap_or_else(new_id);
    let ins = format!(
        "INSERT INTO payvy_receipts ( \
             id, company_id, kind, external_id, body_hash, resource_id, \
             bank_account_id, created_at, updated_at \
         ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9) \
         RETURNING {COLS}"
    );
    let res = sqlx::query(sqlx::AssertSqlSafe(ins))
        .bind(id)
        .bind(company_id)
        .bind(rec.kind.as_str())
        .bind(rec.external_id)
        .bind(rec.body_hash)
        .bind(rec.resource_id)
        .bind(rec.bank_account_id)
        .bind(rec.created_at)
        .bind(rec.updated_at)
        .fetch_one(&mut *sp)
        .await;

    match res {
        Ok(r) => {
            sp.commit().await.map_err(map_err)?;
            Ok((from_row(&r).map_err(PayvyStoreError::Db)?, UpsertOutcome::Inserted))
        }
        Err(e) => {
            sp.rollback().await.ok();
            Err(map_err(e))
        }
    }
}

/// Attaches the serialized JSON result of a committed command onto a claimed
/// `command_idempotency` receipt inside the same transaction.
pub async fn attach_command_result(
    tx: &mut Tx,
    receipt_id: Uuid,
    actor_tag: &str,
    command_name: &str,
    response_body: &str,
    now: DateTime<Utc>,
) -> Result<PayvyReceipt, PayvyStoreError> {
    let sql = format!(
        "UPDATE payvy_receipts \
         SET request_method = $2, request_path = $3, response_status = 200, \
             response_body = $4, updated_at = $5 \
         WHERE id = $1 \
         RETURNING {COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(receipt_id)
        .bind(actor_tag)
        .bind(command_name)
        .bind(response_body)
        .bind(now)
        .fetch_one(&mut **tx)
        .await
        .map_err(map_err)?;
    from_row(&row).map_err(PayvyStoreError::Db)
}

/// Discovers distinct company IDs that have at least one `command_idempotency`
/// receipt created strictly before `cutoff`.
///
/// Must be called inside an unscoped transaction (`Store::begin_unscoped`);
/// relies on the narrow SELECT-only `payvy_receipts_idempotency_purge_worker_lookup`
/// RLS policy and immediately clears the GUC afterwards.
pub async fn list_companies_with_expired_command_receipts(
    tx: &mut Tx,
    cutoff: DateTime<Utc>,
) -> anyhow::Result<Vec<Uuid>> {
    sqlx::query("SELECT set_config('visibooks.idempotency_purge_worker', '1', true)")
        .execute(&mut **tx)
        .await?;

    let rows: Result<Vec<Uuid>, _> = sqlx::query_scalar(
        "SELECT DISTINCT company_id
         FROM payvy_receipts
         WHERE kind = 'command_idempotency'
           AND created_at < $1
         ORDER BY company_id ASC",
    )
    .bind(cutoff)
    .fetch_all(&mut **tx)
    .await;

    if rows.is_ok() {
        sqlx::query("SELECT set_config('visibooks.idempotency_purge_worker', '', true)")
            .execute(&mut **tx)
            .await?;
    }

    Ok(rows?)
}

/// Deletes `command_idempotency` receipts created strictly before `cutoff` in
/// the current company-scoped transaction (enforced by forced RLS).
///
/// Never deletes `bill`, `vendor_payment`, or `http_idempotency` rows.
pub async fn purge_expired_command_receipts(tx: &mut Tx, cutoff: DateTime<Utc>) -> anyhow::Result<u64> {
    let result = sqlx::query(
        "DELETE FROM payvy_receipts
         WHERE kind = 'command_idempotency'
           AND created_at < $1",
    )
    .bind(cutoff)
    .execute(&mut **tx)
    .await?;
    Ok(result.rows_affected())
}
