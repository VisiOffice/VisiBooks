//! Segment types, segments, and account segment requirements storage. Every
//! query runs inside a company-scoped [`Tx`] protected by forced row-level
//! security.

use std::collections::{BTreeMap, HashMap};
use std::fmt;

use chrono::{DateTime, NaiveDate, Utc};
use serde::Serialize;
use sqlx::Row;
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::ledger::{EntryStatus, Side};
use visibooks_domain::segment::{LineSegmentAssignment, RequiredSegmentType, SegmentInfo, SegmentStatus};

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
    SegmentTypeHasLineSegments,
    SegmentHasLineSegments,
    ParentWrongType,
    DuplicateRequirement,
    DuplicateLineSegmentType,
    SegmentWrongType,
    Db(anyhow::Error),
}

impl fmt::Display for WriteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WriteError::DuplicateTypeCode => f.write_str("duplicate segment type code"),
            WriteError::MaxSegmentTypesReached => f.write_str("maximum of 5 segment types per company"),
            WriteError::DuplicateSegmentCode => f.write_str("duplicate segment code within segment type"),
            WriteError::SegmentTypeHasSegments => f.write_str("segment type still has segments"),
            WriteError::SegmentTypeHasLineSegments => {
                f.write_str("cannot delete segment type with journal line assignments")
            }
            WriteError::SegmentHasLineSegments => f.write_str("cannot delete segment with journal line assignments"),
            WriteError::ParentWrongType => f.write_str("parent segment must belong to the same segment type"),
            WriteError::DuplicateRequirement => f.write_str("account already requires this segment type"),
            WriteError::DuplicateLineSegmentType => {
                f.write_str("journal line already has a segment for this segment type")
            }
            WriteError::SegmentWrongType => f.write_str("segment must belong to the declared segment type"),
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
            (Some("23505"), Some("line_segments_line_type_unique")) => return WriteError::DuplicateLineSegmentType,
            (Some("23514"), Some("segment_types_max_per_company")) => return WriteError::MaxSegmentTypesReached,
            (Some("23503"), Some("segments_type_fk")) => return WriteError::SegmentTypeHasSegments,
            (Some("23503"), Some("segments_parent_fk")) => return WriteError::ParentWrongType,
            (Some("23503"), Some("line_segments_type_fk")) => return WriteError::SegmentTypeHasLineSegments,
            (Some("23503"), Some("line_segments_segment_fk")) => return WriteError::SegmentWrongType,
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
pub async fn type_has_line_segments(tx: &mut Tx, segment_type_id: Uuid) -> anyhow::Result<bool> {
    let exists: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM line_segments WHERE segment_type_id = $1)")
        .bind(segment_type_id)
        .fetch_one(&mut **tx)
        .await?;
    Ok(exists)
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
pub async fn has_line_segments(tx: &mut Tx, segment_id: Uuid) -> anyhow::Result<bool> {
    let exists: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM line_segments WHERE segment_id = $1)")
        .bind(segment_id)
        .fetch_one(&mut **tx)
        .await?;
    Ok(exists)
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

// ── Line segments ─────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LineSegmentRow {
    pub id: Uuid,
    pub journal_line_id: Uuid,
    pub segment_type_id: Uuid,
    pub segment_type_name: String,
    pub segment_type_code: String,
    pub segment_id: Uuid,
    pub segment_name: String,
    pub segment_code: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JournalLineMeta {
    pub id: Uuid,
    pub journal_entry_id: Uuid,
    pub status: EntryStatus,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MissingSegmentSampleLine {
    pub journal_line_id: Uuid,
    pub journal_entry_id: Uuid,
    pub entry_date: NaiveDate,
    pub status: EntryStatus,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MissingSegmentGap {
    pub account_id: Uuid,
    pub account_number: String,
    pub account_name: String,
    pub segment_type_id: Uuid,
    pub segment_type_name: String,
    pub missing_count: i64,
    pub sample_lines: Vec<MissingSegmentSampleLine>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MissingSegmentsReport {
    pub gaps: Vec<MissingSegmentGap>,
    pub total_missing: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UnassignedLineRow {
    pub id: Uuid,
    pub journal_entry_id: Uuid,
    pub entry_date: NaiveDate,
    pub memo: Option<String>,
    pub line_memo: Option<String>,
    pub account_id: Uuid,
    pub account_number: String,
    pub account_name: String,
    pub side: Side,
    pub amount: Cents,
}

/// Fetches all line segments attached to `line_ids`, grouped by `journal_line_id`
/// and ordered by segment type position, segment type name, then row id.
pub async fn list_line_segments_for_lines(
    tx: &mut Tx,
    line_ids: &[Uuid],
) -> anyhow::Result<BTreeMap<Uuid, Vec<LineSegmentRow>>> {
    if line_ids.is_empty() {
        return Ok(BTreeMap::new());
    }
    let rows = sqlx::query(
        "SELECT ls.id, ls.journal_line_id,
                ls.segment_type_id, st.name AS segment_type_name, st.code AS segment_type_code,
                ls.segment_id, s.name AS segment_name, s.code AS segment_code
         FROM line_segments ls
         JOIN segment_types st ON st.id = ls.segment_type_id
         JOIN segments s ON s.id = ls.segment_id
         WHERE ls.journal_line_id = ANY($1)
         ORDER BY st.position ASC, st.name ASC, ls.id ASC",
    )
    .bind(line_ids)
    .fetch_all(&mut **tx)
    .await?;

    let mut by_line: BTreeMap<Uuid, Vec<LineSegmentRow>> = BTreeMap::new();
    for r in rows {
        let item = LineSegmentRow {
            id: r.get("id"),
            journal_line_id: r.get("journal_line_id"),
            segment_type_id: r.get("segment_type_id"),
            segment_type_name: r.get("segment_type_name"),
            segment_type_code: r.get("segment_type_code"),
            segment_id: r.get("segment_id"),
            segment_name: r.get("segment_name"),
            segment_code: r.get("segment_code"),
        };
        by_line.entry(item.journal_line_id).or_default().push(item);
    }
    Ok(by_line)
}

/// Inserts line segment assignments for a single journal line.
pub async fn insert_line_segments(
    tx: &mut Tx,
    company_id: Uuid,
    journal_line_id: Uuid,
    assignments: &[LineSegmentAssignment],
    now: DateTime<Utc>,
) -> Result<(), WriteError> {
    for a in assignments {
        let id = new_id();
        sqlx::query(
            "INSERT INTO line_segments (
                 id, company_id, journal_line_id, segment_type_id, segment_id, created_at, updated_at
             ) VALUES ($1, $2, $3, $4, $5, $6, $6)",
        )
        .bind(id)
        .bind(company_id)
        .bind(journal_line_id)
        .bind(a.segment_type_id)
        .bind(a.segment_id)
        .bind(now)
        .execute(&mut **tx)
        .await
        .map_err(map_sqlx_err)?;
    }
    Ok(())
}

/// Loads [`SegmentInfo`] metadata for a set of segment ids, used by draft
/// validation and post-time `check_line_segments`.
pub async fn get_segments_info_by_ids(
    tx: &mut Tx,
    segment_ids: &[Uuid],
) -> anyhow::Result<BTreeMap<Uuid, SegmentInfo>> {
    if segment_ids.is_empty() {
        return Ok(BTreeMap::new());
    }
    let rows = sqlx::query(
        "SELECT s.id, s.segment_type_id, st.name AS segment_type_name, s.status, s.name
         FROM segments s
         JOIN segment_types st ON st.id = s.segment_type_id
         WHERE s.id = ANY($1)",
    )
    .bind(segment_ids)
    .fetch_all(&mut **tx)
    .await?;

    let mut out = BTreeMap::new();
    for r in rows {
        let id: Uuid = r.get("id");
        let raw_status: &str = r.get("status");
        let status = SegmentStatus::parse(raw_status)
            .ok_or_else(|| anyhow::anyhow!("invalid segment status in db: {raw_status}"))?;
        out.insert(
            id,
            SegmentInfo {
                segment_type_id: r.get("segment_type_id"),
                segment_type_name: Some(r.get("segment_type_name")),
                status,
                name: Some(r.get("name")),
            },
        );
    }
    Ok(out)
}

/// Loads required segment types for `account_ids`, grouped by `account_id` and
/// ordered deterministically by segment type position and name.
pub async fn list_required_types_for_accounts(
    tx: &mut Tx,
    account_ids: &[Uuid],
) -> anyhow::Result<BTreeMap<Uuid, Vec<RequiredSegmentType>>> {
    if account_ids.is_empty() {
        return Ok(BTreeMap::new());
    }
    let rows = sqlx::query(
        "SELECT r.account_id, r.segment_type_id, st.name AS segment_type_name
         FROM account_segment_requirements r
         JOIN segment_types st ON st.id = r.segment_type_id
         WHERE r.account_id = ANY($1)
         ORDER BY st.position ASC, st.name ASC, r.segment_type_id ASC",
    )
    .bind(account_ids)
    .fetch_all(&mut **tx)
    .await?;

    let mut out: BTreeMap<Uuid, Vec<RequiredSegmentType>> = BTreeMap::new();
    for r in rows {
        let account_id: Uuid = r.get("account_id");
        out.entry(account_id).or_default().push(RequiredSegmentType {
            segment_type_id: r.get("segment_type_id"),
            segment_type_name: Some(r.get("segment_type_name")),
        });
    }
    Ok(out)
}

/// Returns metadata for all requested journal line ids visible under the
/// company's RLS scope.
pub async fn find_journal_lines_meta(tx: &mut Tx, line_ids: &[Uuid]) -> anyhow::Result<Vec<JournalLineMeta>> {
    if line_ids.is_empty() {
        return Ok(Vec::new());
    }
    let rows = sqlx::query(
        "SELECT jl.id, jl.journal_entry_id, je.status
         FROM journal_lines jl
         JOIN journal_entries je ON je.id = jl.journal_entry_id
         WHERE jl.id = ANY($1)
         ORDER BY jl.id ASC",
    )
    .bind(line_ids)
    .fetch_all(&mut **tx)
    .await?;

    rows.iter()
        .map(|r| {
            let raw_status: &str = r.get("status");
            let status =
                EntryStatus::parse(raw_status).ok_or_else(|| anyhow::anyhow!("invalid status in db: {raw_status}"))?;
            Ok(JournalLineMeta {
                id: r.get("id"),
                journal_entry_id: r.get("journal_entry_id"),
                status,
            })
        })
        .collect()
}

/// Creates or updates one `(journal_line_id, segment_type_id)` assignment to
/// `segment_id`. Works on both draft and posted lines.
pub async fn upsert_line_segment(
    tx: &mut Tx,
    company_id: Uuid,
    journal_line_id: Uuid,
    segment_type_id: Uuid,
    segment_id: Uuid,
    now: DateTime<Utc>,
) -> Result<UpsertOutcome, WriteError> {
    let existing = sqlx::query(
        "SELECT id, segment_id FROM line_segments
         WHERE journal_line_id = $1 AND segment_type_id = $2",
    )
    .bind(journal_line_id)
    .bind(segment_type_id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(map_sqlx_err)?;

    if let Some(row) = existing {
        let id: Uuid = row.get("id");
        let cur_segment_id: Uuid = row.get("segment_id");
        if cur_segment_id == segment_id {
            return Ok(UpsertOutcome::Unchanged);
        }
        sqlx::query("UPDATE line_segments SET segment_id = $2, updated_at = $3 WHERE id = $1")
            .bind(id)
            .bind(segment_id)
            .bind(now)
            .execute(&mut **tx)
            .await
            .map_err(map_sqlx_err)?;
        return Ok(UpsertOutcome::Updated);
    }

    let id = new_id();
    sqlx::query(
        "INSERT INTO line_segments (
             id, company_id, journal_line_id, segment_type_id, segment_id, created_at, updated_at
         ) VALUES ($1, $2, $3, $4, $5, $6, $6)",
    )
    .bind(id)
    .bind(company_id)
    .bind(journal_line_id)
    .bind(segment_type_id)
    .bind(segment_id)
    .bind(now)
    .execute(&mut **tx)
    .await
    .map_err(map_sqlx_err)?;
    Ok(UpsertOutcome::Inserted)
}

/// Gap report: for every account segment requirement, counts journal lines (of
/// any status) on that account lacking that segment type, along with the 5 most
/// recent sample lines, sorted by `missing_count DESC`.
pub async fn missing_segments_report(tx: &mut Tx) -> anyhow::Result<MissingSegmentsReport> {
    let rows = sqlx::query(
        "WITH missing AS (
             SELECT
                 r.account_id,
                 a.number AS account_number,
                 a.name AS account_name,
                 r.segment_type_id,
                 st.name AS segment_type_name,
                 jl.id AS journal_line_id,
                 jl.journal_entry_id,
                 je.entry_date,
                 je.status,
                 COUNT(*) OVER (PARTITION BY r.account_id, r.segment_type_id) AS missing_count,
                 ROW_NUMBER() OVER (
                     PARTITION BY r.account_id, r.segment_type_id
                     ORDER BY je.entry_date DESC, je.created_at DESC, jl.id DESC
                 ) AS rn
             FROM account_segment_requirements r
             JOIN accounts a ON a.id = r.account_id
             JOIN segment_types st ON st.id = r.segment_type_id
             JOIN journal_lines jl ON jl.account_id = r.account_id
             JOIN journal_entries je ON je.id = jl.journal_entry_id
             WHERE NOT EXISTS (
                 SELECT 1 FROM line_segments ls
                 WHERE ls.journal_line_id = jl.id
                   AND ls.segment_type_id = r.segment_type_id
             )
         )
         SELECT account_id, account_number, account_name,
                segment_type_id, segment_type_name,
                missing_count, journal_line_id, journal_entry_id, entry_date, status
         FROM missing
         WHERE rn <= 5
         ORDER BY missing_count DESC, account_number ASC, segment_type_name ASC,
                  account_id ASC, segment_type_id ASC, rn ASC",
    )
    .fetch_all(&mut **tx)
    .await?;

    let mut gaps: Vec<MissingSegmentGap> = Vec::new();
    let mut index: HashMap<(Uuid, Uuid), usize> = HashMap::new();

    for r in rows {
        let account_id: Uuid = r.get("account_id");
        let segment_type_id: Uuid = r.get("segment_type_id");
        let raw_status: &str = r.get("status");
        let status =
            EntryStatus::parse(raw_status).ok_or_else(|| anyhow::anyhow!("invalid status in db: {raw_status}"))?;
        let sample = MissingSegmentSampleLine {
            journal_line_id: r.get("journal_line_id"),
            journal_entry_id: r.get("journal_entry_id"),
            entry_date: r.get("entry_date"),
            status,
        };
        if let Some(&pos) = index.get(&(account_id, segment_type_id)) {
            gaps[pos].sample_lines.push(sample);
        } else {
            let pos = gaps.len();
            index.insert((account_id, segment_type_id), pos);
            gaps.push(MissingSegmentGap {
                account_id,
                account_number: r.get("account_number"),
                account_name: r.get("account_name"),
                segment_type_id,
                segment_type_name: r.get("segment_type_name"),
                missing_count: r.get("missing_count"),
                sample_lines: vec![sample],
            });
        }
    }

    let total_missing: i64 = gaps.iter().map(|g| g.missing_count).sum();
    Ok(MissingSegmentsReport { gaps, total_missing })
}

/// Up to `limit` posted, non-reversing journal lines in `[from, to]` lacking a
/// segment of `segment_type_id`, plus the total matching count without the limit.
pub async fn unassigned_lines_report(
    tx: &mut Tx,
    segment_type_id: Uuid,
    from: NaiveDate,
    to: NaiveDate,
    limit: i64,
) -> anyhow::Result<(Vec<UnassignedLineRow>, i64)> {
    let total_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*)
         FROM journal_lines jl
         JOIN journal_entries je ON je.id = jl.journal_entry_id
         WHERE je.status = 'posted'
           AND je.entry_type <> 'reversing'
           AND je.entry_date >= $2
           AND je.entry_date <= $3
           AND NOT EXISTS (
               SELECT 1 FROM line_segments ls
               WHERE ls.journal_line_id = jl.id
                 AND ls.segment_type_id = $1
           )",
    )
    .bind(segment_type_id)
    .bind(from)
    .bind(to)
    .fetch_one(&mut **tx)
    .await?;

    if total_count == 0 {
        return Ok((Vec::new(), 0));
    }

    let rows = sqlx::query(
        "SELECT jl.id, jl.journal_entry_id, je.entry_date,
                je.memo AS entry_memo, jl.memo AS line_memo,
                jl.account_id, a.number AS account_number, a.name AS account_name,
                jl.side, jl.amount_cents
         FROM journal_lines jl
         JOIN journal_entries je ON je.id = jl.journal_entry_id
         JOIN accounts a ON a.id = jl.account_id
         WHERE je.status = 'posted'
           AND je.entry_type <> 'reversing'
           AND je.entry_date >= $2
           AND je.entry_date <= $3
           AND NOT EXISTS (
               SELECT 1 FROM line_segments ls
               WHERE ls.journal_line_id = jl.id
                 AND ls.segment_type_id = $1
           )
         ORDER BY je.entry_date DESC, jl.id ASC
         LIMIT $4",
    )
    .bind(segment_type_id)
    .bind(from)
    .bind(to)
    .bind(limit)
    .fetch_all(&mut **tx)
    .await?;

    let lines = rows
        .iter()
        .map(|r| {
            let raw_side: &str = r.get("side");
            let side = Side::parse(raw_side).ok_or_else(|| anyhow::anyhow!("invalid side in db: {raw_side}"))?;
            Ok(UnassignedLineRow {
                id: r.get("id"),
                journal_entry_id: r.get("journal_entry_id"),
                entry_date: r.get("entry_date"),
                memo: r.get("entry_memo"),
                line_memo: r.get("line_memo"),
                account_id: r.get("account_id"),
                account_number: r.get("account_number"),
                account_name: r.get("account_name"),
                side,
                amount: Cents(r.get("amount_cents")),
            })
        })
        .collect::<anyhow::Result<Vec<_>>>()?;

    Ok((lines, total_count))
}

/// Returns `segment_id -> segment_type_id` for all segments in this company
/// (used by the Rails line segments importer).
pub async fn list_segment_types_by_segment_id(tx: &mut Tx) -> anyhow::Result<HashMap<Uuid, Uuid>> {
    let rows = sqlx::query("SELECT id, segment_type_id FROM segments")
        .fetch_all(&mut **tx)
        .await?;
    Ok(rows
        .into_iter()
        .map(|r| (r.get("id"), r.get("segment_type_id")))
        .collect())
}

/// Idempotent upsert of one imported `line_segments` row.
#[allow(clippy::too_many_arguments)]
pub async fn upsert_line_segment_for_import(
    tx: &mut Tx,
    company_id: Uuid,
    existing_id: Option<Uuid>,
    journal_line_id: Uuid,
    segment_type_id: Uuid,
    segment_id: Uuid,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
) -> Result<(Uuid, UpsertOutcome), WriteError> {
    let existing = sqlx::query(
        "SELECT id, segment_id FROM line_segments
         WHERE journal_line_id = $1 AND segment_type_id = $2",
    )
    .bind(journal_line_id)
    .bind(segment_type_id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(map_sqlx_err)?;

    if let Some(row) = existing {
        let id: Uuid = row.get("id");
        let cur_segment_id: Uuid = row.get("segment_id");
        if cur_segment_id == segment_id {
            return Ok((id, UpsertOutcome::Unchanged));
        }
        sqlx::query("UPDATE line_segments SET segment_id = $2, updated_at = $3 WHERE id = $1")
            .bind(id)
            .bind(segment_id)
            .bind(updated_at)
            .execute(&mut **tx)
            .await
            .map_err(map_sqlx_err)?;
        return Ok((id, UpsertOutcome::Updated));
    }

    let id = existing_id.unwrap_or_else(new_id);
    sqlx::query(
        "INSERT INTO line_segments (
             id, company_id, journal_line_id, segment_type_id, segment_id, created_at, updated_at
         ) VALUES ($1, $2, $3, $4, $5, $6, $7)",
    )
    .bind(id)
    .bind(company_id)
    .bind(journal_line_id)
    .bind(segment_type_id)
    .bind(segment_id)
    .bind(created_at)
    .bind(updated_at)
    .execute(&mut **tx)
    .await
    .map_err(map_sqlx_err)?;
    Ok((id, UpsertOutcome::Inserted))
}

/// Lists one cursor page of segments paired with their `SegmentType`, ordered
/// strictly by `segments.id ASC`, for adapter catalog syncs. Fetches up to
/// `limit + 1` rows so the caller can determine `has_more`.
pub async fn list_segments_page_by_id(
    tx: &mut Tx,
    after: Option<Uuid>,
    limit: i64,
) -> anyhow::Result<Vec<(Segment, SegmentType)>> {
    let fetch_limit = limit.clamp(1, 100) + 1;
    let rows = sqlx::query(
        "SELECT s.id, s.segment_type_id, s.parent_id, s.name, s.code, s.active, s.status,
                s.created_at, s.updated_at,
                st.id AS st_id, st.name AS st_name, st.code AS st_code,
                st.position AS st_position, st.active AS st_active,
                st.created_at AS st_created_at, st.updated_at AS st_updated_at
         FROM segments s
         JOIN segment_types st ON st.id = s.segment_type_id
         WHERE ($1::uuid IS NULL OR s.id > $1)
         ORDER BY s.id ASC
         LIMIT $2",
    )
    .bind(after)
    .bind(fetch_limit)
    .fetch_all(&mut **tx)
    .await?;

    let mut out = Vec::with_capacity(rows.len());
    for r in &rows {
        let seg = segment_from_row(r)?;
        let st = SegmentType {
            id: r.get("st_id"),
            name: r.get("st_name"),
            code: r.get("st_code"),
            position: r.get("st_position"),
            active: r.get("st_active"),
            created_at: r.get("st_created_at"),
            updated_at: r.get("st_updated_at"),
        };
        out.push((seg, st));
    }
    Ok(out)
}

/// Returns required `segment_type_id`s (sorted ascending) grouped by
/// `account_id` for the supplied accounts.
pub async fn list_required_segment_type_ids_for_accounts(
    tx: &mut Tx,
    account_ids: &[Uuid],
) -> anyhow::Result<HashMap<Uuid, Vec<Uuid>>> {
    if account_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let rows = sqlx::query(
        "SELECT account_id, segment_type_id
         FROM account_segment_requirements
         WHERE account_id = ANY($1)
         ORDER BY account_id ASC, segment_type_id ASC",
    )
    .bind(account_ids)
    .fetch_all(&mut **tx)
    .await?;

    let mut out: HashMap<Uuid, Vec<Uuid>> = HashMap::new();
    for r in rows {
        let acct_id: Uuid = r.get("account_id");
        let st_id: Uuid = r.get("segment_type_id");
        out.entry(acct_id).or_default().push(st_id);
    }
    Ok(out)
}
