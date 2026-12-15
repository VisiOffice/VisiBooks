//! Segment types, segments, and account segment requirements storage. Every
//! query runs inside a company-scoped [`Tx`] protected by forced row-level
//! security.

use std::fmt;

use chrono::{DateTime, Utc};
use serde::Serialize;
use sqlx::Row;
use uuid::Uuid;
use visibooks_domain::segment::SegmentStatus;

use crate::import::UpsertOutcome;
use crate::{Tx, new_id};

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SegmentType {
    pub id: Uuid,
    pub name: String,
    pub code: String,
    pub position: i32,
    pub active: bool,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Segment {
    pub id: Uuid,
    pub segment_type_id: Uuid,
    pub parent_id: Option<Uuid>,
    pub name: String,
    pub code: String,
    pub active: bool,
    pub status: SegmentStatus,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl Segment {
    pub fn accepts_postings(&self) -> bool {
        self.status.accepts_postings()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AccountSegmentRequirement {
    pub id: Uuid,
    pub account_id: Uuid,
    pub segment_type_id: Uuid,
    pub created_at: DateTime<Utc>,
}

const TYPE_COLS: &str = "id, name, code, position, active, created_at, updated_at";
const SEGMENT_COLS: &str = "id, segment_type_id, parent_id, name, code, active, status, created_at, updated_at";
const REQ_COLS: &str = "id, account_id, segment_type_id, created_at";

fn type_from_row(r: &sqlx::postgres::PgRow) -> SegmentType {
    SegmentType {
        id: r.get("id"),
        name: r.get("name"),
        code: r.get("code"),
        position: r.get("position"),
        active: r.get("active"),
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
    }
}

fn segment_from_row(r: &sqlx::postgres::PgRow) -> anyhow::Result<Segment> {
    let raw_status: &str = r.get("status");
    let status = SegmentStatus::parse(raw_status)
        .ok_or_else(|| anyhow::anyhow!("invalid segment status in db: {raw_status}"))?;
    Ok(Segment {
        id: r.get("id"),
        segment_type_id: r.get("segment_type_id"),
        parent_id: r.get("parent_id"),
        name: r.get("name"),
        code: r.get("code"),
        active: r.get("active"),
        status,
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
    })
}

fn req_from_row(r: &sqlx::postgres::PgRow) -> AccountSegmentRequirement {
    AccountSegmentRequirement {
        id: r.get("id"),
        account_id: r.get("account_id"),
        segment_type_id: r.get("segment_type_id"),
        created_at: r.get("created_at"),
    }
}

#[derive(Debug)]
pub enum WriteError {
    DuplicateTypeCode,
    MaxSegmentTypesReached,
    DuplicateSegmentCode,
    SegmentTypeHasSegments,
    ParentWrongType,
    DuplicateRequirement,
    Db(anyhow::Error),
}

impl fmt::Display for WriteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WriteError::DuplicateTypeCode => f.write_str("duplicate segment type code"),
            WriteError::MaxSegmentTypesReached => f.write_str("maximum of 5 segment types per company"),
            WriteError::DuplicateSegmentCode => f.write_str("duplicate segment code within segment type"),
            WriteError::SegmentTypeHasSegments => f.write_str("segment type still has segments"),
            WriteError::ParentWrongType => f.write_str("parent segment must belong to the same segment type"),
            WriteError::DuplicateRequirement => f.write_str("account already requires this segment type"),
            WriteError::Db(e) => fmt::Display::fmt(e, f),
        }
    }
}

impl std::error::Error for WriteError {}

fn map_sqlx_err(e: sqlx::Error) -> WriteError {
    if let sqlx::Error::Database(ref db_err) = e {
        match (db_err.code().as_deref(), db_err.constraint()) {
            (Some("23505"), Some("segment_types_company_code_unique")) => return WriteError::DuplicateTypeCode,
            (Some("23505"), Some("segments_company_type_code_unique")) => return WriteError::DuplicateSegmentCode,
            (Some("23505"), Some("account_segment_requirements_unique")) => return WriteError::DuplicateRequirement,
            (Some("23514"), Some("segment_types_max_per_company")) => return WriteError::MaxSegmentTypesReached,
            (Some("23503"), Some("segments_type_fk")) => return WriteError::SegmentTypeHasSegments,
            (Some("23503"), Some("segments_parent_fk")) => return WriteError::ParentWrongType,
            _ => {}
        }
    }
    WriteError::Db(e.into())
}

// ── Segment types ─────────────────────────────────────────────────────────────

pub struct NewSegmentType<'a> {
    pub name: &'a str,
    pub code: &'a str,
    pub position: i32,
    pub active: bool,
}

pub struct UpdateSegmentType<'a> {
    pub name: &'a str,
    pub code: &'a str,
    pub position: i32,
    pub active: bool,
}

pub async fn list_types(tx: &mut Tx, active: Option<bool>) -> anyhow::Result<Vec<SegmentType>> {
    let sql = format!(
        "SELECT {TYPE_COLS} FROM segment_types \
         WHERE ($1::boolean IS NULL OR active = $1) \
         ORDER BY position ASC, name ASC, id ASC"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(active)
        .fetch_all(&mut **tx)
        .await?;
    Ok(rows.iter().map(type_from_row).collect())
}

pub async fn get_type_by_id(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<SegmentType>> {
    let sql = format!("SELECT {TYPE_COLS} FROM segment_types WHERE id = $1");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    Ok(row.as_ref().map(type_from_row))
}

pub async fn get_type_by_code(tx: &mut Tx, code: &str) -> anyhow::Result<Option<SegmentType>> {
    let sql = format!("SELECT {TYPE_COLS} FROM segment_types WHERE code = $1");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(code)
        .fetch_optional(&mut **tx)
        .await?;
    Ok(row.as_ref().map(type_from_row))
}

pub async fn count_types(tx: &mut Tx) -> anyhow::Result<i64> {
    let row = sqlx::query("SELECT count(*) AS n FROM segment_types")
        .fetch_one(&mut **tx)
        .await?;
    Ok(row.get("n"))
}

pub async fn create_type(
    tx: &mut Tx,
    company_id: Uuid,
    new: NewSegmentType<'_>,
    now: DateTime<Utc>,
) -> Result<SegmentType, WriteError> {
    let id = new_id();
    let sql = format!(
        "INSERT INTO segment_types (id, company_id, name, code, position, active, created_at, updated_at) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $7) \
         RETURNING {TYPE_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(company_id)
        .bind(new.name)
        .bind(new.code)
        .bind(new.position)
        .bind(new.active)
        .bind(now)
        .fetch_one(&mut **tx)
        .await
        .map_err(map_sqlx_err)?;
    Ok(type_from_row(&row))
}

pub async fn update_type(
    tx: &mut Tx,
    id: Uuid,
    u: UpdateSegmentType<'_>,
    now: DateTime<Utc>,
) -> Result<Option<SegmentType>, WriteError> {
    let sql = format!(
        "UPDATE segment_types \
         SET name = $2, code = $3, position = $4, active = $5, updated_at = $6 \
         WHERE id = $1 \
         RETURNING {TYPE_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(u.name)
        .bind(u.code)
        .bind(u.position)
        .bind(u.active)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await
        .map_err(map_sqlx_err)?;
    Ok(row.as_ref().map(type_from_row))
}

pub async fn delete_type(tx: &mut Tx, id: Uuid) -> Result<bool, WriteError> {
    let r = sqlx::query("DELETE FROM segment_types WHERE id = $1")
        .bind(id)
        .execute(&mut **tx)
        .await
        .map_err(map_sqlx_err)?;
    Ok(r.rows_affected() == 1)
}

/// Whether this segment type has any journal line assignments.
///
/// Seam for issue #16 (journal entries & lines): until `line_segments` exists,
/// this returns `false`. When #16 lands, replace with an `EXISTS` query against
/// `line_segments` so `segment_type.delete` refuses types in use.
pub async fn type_has_line_segments(_tx: &mut Tx, _segment_type_id: Uuid) -> anyhow::Result<bool> {
    Ok(false)
}

// ── Segments ──────────────────────────────────────────────────────────────────

pub struct NewSegment<'a> {
    pub segment_type_id: Uuid,
    pub parent_id: Option<Uuid>,
    pub name: &'a str,
    pub code: &'a str,
    pub active: bool,
    pub status: SegmentStatus,
}

pub struct UpdateSegment<'a> {
    pub parent_id: Option<Uuid>,
    pub name: &'a str,
    pub code: &'a str,
    pub active: bool,
    pub status: SegmentStatus,
}

pub async fn list_segments(
    tx: &mut Tx,
    segment_type_id: Option<Uuid>,
    active: Option<bool>,
    status: Option<SegmentStatus>,
    roots_only: bool,
) -> anyhow::Result<Vec<Segment>> {
    let sql = format!(
        "SELECT {SEGMENT_COLS} FROM segments \
         WHERE ($1::uuid IS NULL OR segment_type_id = $1) \
           AND ($2::boolean IS NULL OR active = $2) \
           AND ($3::text IS NULL OR status = $3) \
           AND (NOT $4::boolean OR parent_id IS NULL) \
         ORDER BY name ASC, id ASC"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(segment_type_id)
        .bind(active)
        .bind(status.map(SegmentStatus::as_str))
        .bind(roots_only)
        .fetch_all(&mut **tx)
        .await?;
    rows.iter().map(segment_from_row).collect()
}

pub async fn get_segment_by_id(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<Segment>> {
    let sql = format!("SELECT {SEGMENT_COLS} FROM segments WHERE id = $1");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(segment_from_row).transpose()
}

pub async fn get_segment_by_code(tx: &mut Tx, segment_type_id: Uuid, code: &str) -> anyhow::Result<Option<Segment>> {
    let sql = format!("SELECT {SEGMENT_COLS} FROM segments WHERE segment_type_id = $1 AND code = $2");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(segment_type_id)
        .bind(code)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(segment_from_row).transpose()
}

pub async fn count_segments_for_type(tx: &mut Tx, segment_type_id: Uuid) -> anyhow::Result<i64> {
    let row = sqlx::query("SELECT count(*) AS n FROM segments WHERE segment_type_id = $1")
        .bind(segment_type_id)
        .fetch_one(&mut **tx)
        .await?;
    Ok(row.get("n"))
}

pub async fn count_children(tx: &mut Tx, parent_id: Uuid) -> anyhow::Result<i64> {
    let row = sqlx::query("SELECT count(*) AS n FROM segments WHERE parent_id = $1")
        .bind(parent_id)
        .fetch_one(&mut **tx)
        .await?;
    Ok(row.get("n"))
}

/// True if `candidate_ancestor` equals `node` or appears anywhere in `node`'s
/// ancestor chain. Used to refuse cycles when assigning `parent_id`.
pub async fn is_ancestor(tx: &mut Tx, candidate_ancestor: Uuid, node: Uuid) -> anyhow::Result<bool> {
    let row = sqlx::query(
        "WITH RECURSIVE chain AS (
             SELECT id, parent_id FROM segments WHERE id = $1
             UNION ALL
             SELECT s.id, s.parent_id FROM segments s JOIN chain c ON s.id = c.parent_id
         )
         SELECT EXISTS (SELECT 1 FROM chain WHERE id = $2) AS found",
    )
    .bind(node)
    .bind(candidate_ancestor)
    .fetch_one(&mut **tx)
    .await?;
    Ok(row.get("found"))
}

pub async fn create_segment(
    tx: &mut Tx,
    company_id: Uuid,
    new: NewSegment<'_>,
    now: DateTime<Utc>,
) -> Result<Segment, WriteError> {
    let id = new_id();
    let sql = format!(
        "INSERT INTO segments ( \
             id, company_id, segment_type_id, parent_id, name, code, active, status, created_at, updated_at \
         ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $9) \
         RETURNING {SEGMENT_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(company_id)
        .bind(new.segment_type_id)
        .bind(new.parent_id)
        .bind(new.name)
        .bind(new.code)
        .bind(new.active)
        .bind(new.status.as_str())
        .bind(now)
        .fetch_one(&mut **tx)
        .await
        .map_err(map_sqlx_err)?;
    segment_from_row(&row).map_err(WriteError::Db)
}

pub async fn update_segment(
    tx: &mut Tx,
    id: Uuid,
    u: UpdateSegment<'_>,
    now: DateTime<Utc>,
) -> Result<Option<Segment>, WriteError> {
    let sql = format!(
        "UPDATE segments SET \
             parent_id = $2, name = $3, code = $4, active = $5, status = $6, updated_at = $7 \
         WHERE id = $1 \
         RETURNING {SEGMENT_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(u.parent_id)
        .bind(u.name)
        .bind(u.code)
        .bind(u.active)
        .bind(u.status.as_str())
        .bind(now)
        .fetch_optional(&mut **tx)
        .await
        .map_err(map_sqlx_err)?;
    row.as_ref().map(segment_from_row).transpose().map_err(WriteError::Db)
}

/// Deletes a segment. Direct child segments have `parent_id` set to NULL via the FK.
pub async fn delete_segment(tx: &mut Tx, id: Uuid) -> anyhow::Result<bool> {
    let r = sqlx::query("DELETE FROM segments WHERE id = $1")
        .bind(id)
        .execute(&mut **tx)
        .await?;
    Ok(r.rows_affected() == 1)
}

/// Whether this segment has any journal line assignments.
///
/// Seam for issue #16 (journal entries & lines): until `line_segments` exists,
/// this returns `false`. When #16 lands, replace with an `EXISTS` query against
/// `line_segments` so `segment.delete` refuses segments in use.
pub async fn has_line_segments(_tx: &mut Tx, _segment_id: Uuid) -> anyhow::Result<bool> {
    Ok(false)
}

// ── Account segment requirements ──────────────────────────────────────────────

pub async fn list_requirements(
    tx: &mut Tx,
    account_id: Option<Uuid>,
    segment_type_id: Option<Uuid>,
) -> anyhow::Result<Vec<AccountSegmentRequirement>> {
    let sql = format!(
        "SELECT {REQ_COLS} FROM account_segment_requirements \
         WHERE ($1::uuid IS NULL OR account_id = $1) \
           AND ($2::uuid IS NULL OR segment_type_id = $2) \
         ORDER BY account_id ASC, segment_type_id ASC"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(account_id)
        .bind(segment_type_id)
        .fetch_all(&mut **tx)
        .await?;
    Ok(rows.iter().map(req_from_row).collect())
}

pub async fn count_requirements_for_type(tx: &mut Tx, segment_type_id: Uuid) -> anyhow::Result<i64> {
    let row = sqlx::query("SELECT count(*) AS n FROM account_segment_requirements WHERE segment_type_id = $1")
        .bind(segment_type_id)
        .fetch_one(&mut **tx)
        .await?;
    Ok(row.get("n"))
}

pub async fn add_requirement(
    tx: &mut Tx,
    company_id: Uuid,
    account_id: Uuid,
    segment_type_id: Uuid,
    now: DateTime<Utc>,
) -> Result<AccountSegmentRequirement, WriteError> {
    let id = new_id();
    let sql = format!(
        "INSERT INTO account_segment_requirements (id, company_id, account_id, segment_type_id, created_at) \
         VALUES ($1, $2, $3, $4, $5) \
         RETURNING {REQ_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(company_id)
        .bind(account_id)
        .bind(segment_type_id)
        .bind(now)
        .fetch_one(&mut **tx)
        .await
        .map_err(map_sqlx_err)?;
    Ok(req_from_row(&row))
}

pub async fn remove_requirement(tx: &mut Tx, account_id: Uuid, segment_type_id: Uuid) -> anyhow::Result<bool> {
    let r = sqlx::query("DELETE FROM account_segment_requirements WHERE account_id = $1 AND segment_type_id = $2")
        .bind(account_id)
        .bind(segment_type_id)
        .execute(&mut **tx)
        .await?;
    Ok(r.rows_affected() == 1)
}

pub async fn remove_all_requirements_for_account(tx: &mut Tx, account_id: Uuid) -> anyhow::Result<Vec<Uuid>> {
    let rows = sqlx::query(
        "DELETE FROM account_segment_requirements
         WHERE account_id = $1
         RETURNING segment_type_id",
    )
    .bind(account_id)
    .fetch_all(&mut **tx)
    .await?;
    let mut removed: Vec<Uuid> = rows.into_iter().map(|r| r.get("segment_type_id")).collect();
    removed.sort();
    Ok(removed)
}

// ── Rails import upserts ──────────────────────────────────────────────────────

#[allow(clippy::too_many_arguments)]
pub async fn upsert_type_for_import(
    tx: &mut Tx,
    company_id: Uuid,
    existing_id: Option<Uuid>,
    name: &str,
    code: &str,
    position: i32,
    active: bool,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
) -> Result<(SegmentType, UpsertOutcome), WriteError> {
    if let Some(id) = existing_id
        && let Some(cur) = get_type_by_id(tx, id).await.map_err(WriteError::Db)?
    {
        if cur.name == name && cur.code == code && cur.position == position && cur.active == active {
            return Ok((cur, UpsertOutcome::Unchanged));
        }
        let sql = format!(
            "UPDATE segment_types \
             SET name = $2, code = $3, position = $4, active = $5, updated_at = $6 \
             WHERE id = $1 \
             RETURNING {TYPE_COLS}"
        );
        let row = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(id)
            .bind(name)
            .bind(code)
            .bind(position)
            .bind(active)
            .bind(updated_at)
            .fetch_one(&mut **tx)
            .await
            .map_err(map_sqlx_err)?;
        return Ok((type_from_row(&row), UpsertOutcome::Updated));
    }

    let id = existing_id.unwrap_or_else(new_id);
    let sql = format!(
        "INSERT INTO segment_types (id, company_id, name, code, position, active, created_at, updated_at) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8) \
         RETURNING {TYPE_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(company_id)
        .bind(name)
        .bind(code)
        .bind(position)
        .bind(active)
        .bind(created_at)
        .bind(updated_at)
        .fetch_one(&mut **tx)
        .await
        .map_err(map_sqlx_err)?;
    Ok((type_from_row(&row), UpsertOutcome::Inserted))
}

#[allow(clippy::too_many_arguments)]
pub async fn upsert_segment_for_import(
    tx: &mut Tx,
    company_id: Uuid,
    existing_id: Option<Uuid>,
    segment_type_id: Uuid,
    parent_id: Option<Uuid>,
    name: &str,
    code: &str,
    active: bool,
    status: SegmentStatus,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
) -> Result<(Segment, UpsertOutcome), WriteError> {
    if let Some(id) = existing_id
        && let Some(cur) = get_segment_by_id(tx, id).await.map_err(WriteError::Db)?
    {
        if cur.segment_type_id == segment_type_id
            && cur.parent_id == parent_id
            && cur.name == name
            && cur.code == code
            && cur.active == active
            && cur.status == status
        {
            return Ok((cur, UpsertOutcome::Unchanged));
        }
        let sql = format!(
            "UPDATE segments \
             SET parent_id = $2, name = $3, code = $4, active = $5, status = $6, updated_at = $7 \
             WHERE id = $1 \
             RETURNING {SEGMENT_COLS}"
        );
        let row = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(id)
            .bind(parent_id)
            .bind(name)
            .bind(code)
            .bind(active)
            .bind(status.as_str())
            .bind(updated_at)
            .fetch_one(&mut **tx)
            .await
            .map_err(map_sqlx_err)?;
        let seg = segment_from_row(&row).map_err(WriteError::Db)?;
        return Ok((seg, UpsertOutcome::Updated));
    }

    let id = existing_id.unwrap_or_else(new_id);
    let sql = format!(
        "INSERT INTO segments ( \
             id, company_id, segment_type_id, parent_id, name, code, active, status, created_at, updated_at \
         ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10) \
         RETURNING {SEGMENT_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(company_id)
        .bind(segment_type_id)
        .bind(parent_id)
        .bind(name)
        .bind(code)
        .bind(active)
        .bind(status.as_str())
        .bind(created_at)
        .bind(updated_at)
        .fetch_one(&mut **tx)
        .await
        .map_err(map_sqlx_err)?;
    let seg = segment_from_row(&row).map_err(WriteError::Db)?;
    Ok((seg, UpsertOutcome::Inserted))
}

pub async fn upsert_requirement_for_import(
    tx: &mut Tx,
    company_id: Uuid,
    account_id: Uuid,
    segment_type_id: Uuid,
    created_at: DateTime<Utc>,
) -> anyhow::Result<(AccountSegmentRequirement, UpsertOutcome)> {
    let sql = format!(
        "SELECT {REQ_COLS} FROM account_segment_requirements \
         WHERE account_id = $1 AND segment_type_id = $2"
    );
    if let Some(row) = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(account_id)
        .bind(segment_type_id)
        .fetch_optional(&mut **tx)
        .await?
    {
        return Ok((req_from_row(&row), UpsertOutcome::Unchanged));
    }

    let id = new_id();
    let insert_sql = format!(
        "INSERT INTO account_segment_requirements (id, company_id, account_id, segment_type_id, created_at) \
         VALUES ($1, $2, $3, $4, $5) \
         RETURNING {REQ_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(insert_sql))
        .bind(id)
        .bind(company_id)
        .bind(account_id)
        .bind(segment_type_id)
        .bind(created_at)
        .fetch_one(&mut **tx)
        .await?;
    Ok((req_from_row(&row), UpsertOutcome::Inserted))
}
