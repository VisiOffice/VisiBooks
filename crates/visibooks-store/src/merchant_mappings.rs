//! Merchant memory storage. Every query runs inside a company-scoped [`Tx`]
//! protected by forced row-level security.

use std::fmt;

use chrono::{DateTime, Utc};
use sqlx::{Acquire, PgConnection, Row};
use uuid::Uuid;
use visibooks_domain::merchant_mapping::{
    self, LearnAction, MappingCandidate, MappingState, is_auto_apply_eligible, is_high_override_rate, override_rate,
    round_override_rate,
};
use visibooks_domain::search::escape_like;

use crate::events::ActorKind;
use crate::import::UpsertOutcome;
use crate::{Tx, new_id};

/// Actor attribution stored on merchant mapping provenance columns
/// (`created_by`, `last_used_by`, `last_override_by`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ActorRef {
    pub kind: ActorKind,
    pub id: Option<Uuid>,
}

impl ActorRef {
    pub fn person(person_id: Uuid) -> Self {
        Self {
            kind: ActorKind::Person,
            id: Some(person_id),
        }
    }

    pub fn agent(key_id: Uuid) -> Self {
        Self {
            kind: ActorKind::Agent,
            id: Some(key_id),
        }
    }

    pub fn system() -> Self {
        Self {
            kind: ActorKind::System,
            id: None,
        }
    }
}

/// Hydrated merchant mapping joined with contact name, default account name,
/// and actor display names.
#[derive(Debug, Clone, PartialEq)]
pub struct MerchantMapping {
    pub id: Uuid,
    pub normalized_merchant_name: String,
    pub contact_id: Option<Uuid>,
    pub contact_name: Option<String>,
    pub default_account_id: Option<Uuid>,
    pub default_account_name: Option<String>,
    pub use_count: i32,
    pub override_count: i32,
    pub confidence_score: f64,
    pub last_used_at: Option<DateTime<Utc>>,
    pub last_override_at: Option<DateTime<Utc>>,
    pub last_auto_applied_at: Option<DateTime<Utc>>,
    pub created_by_kind: Option<ActorKind>,
    pub created_by_id: Option<Uuid>,
    pub created_by_name: Option<String>,
    pub last_used_by_kind: Option<ActorKind>,
    pub last_used_by_id: Option<Uuid>,
    pub last_used_by_name: Option<String>,
    pub last_override_by_kind: Option<ActorKind>,
    pub last_override_by_id: Option<Uuid>,
    pub last_override_by_name: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl MerchantMapping {
    pub fn override_rate(&self) -> f64 {
        override_rate(self.use_count, self.override_count)
    }

    pub fn rounded_override_rate(&self) -> f64 {
        round_override_rate(self.override_rate())
    }

    pub fn auto_apply_eligible(&self) -> bool {
        is_auto_apply_eligible(
            &self.normalized_merchant_name,
            self.confidence_score,
            self.default_account_id,
            self.contact_id,
            self.use_count,
            self.override_count,
        )
    }

    pub fn high_override_rate(&self) -> bool {
        is_high_override_rate(self.use_count, self.override_count)
    }

    pub fn to_candidate(&self) -> MappingCandidate {
        MappingCandidate {
            normalized_merchant_name: self.normalized_merchant_name.clone(),
            contact_id: self.contact_id,
            contact_name: self.contact_name.clone(),
            default_account_id: self.default_account_id,
            default_account_name: self.default_account_name.clone(),
            confidence_score: self.confidence_score,
            use_count: self.use_count,
        }
    }
}

/// Outcome returned by [`learn`] and [`learn_from_description`].
#[derive(Debug, Clone, PartialEq)]
pub struct LearnResult {
    pub action: LearnAction,
    pub mapping: MerchantMapping,
}

const SELECT_HYDRATED: &str = "SELECT m.id,
         m.normalized_merchant_name,
         m.contact_id,
         ct.name AS contact_name,
         m.default_account_id,
         a.name AS default_account_name,
         m.use_count,
         m.override_count,
         m.confidence_score,
         m.last_used_at,
         m.last_override_at,
         m.last_auto_applied_at,
         m.created_by_kind,
         m.created_by_id,
         COALESCE(NULLIF(btrim(cp.name), ''), NULLIF(btrim(cp.email), ''), cak.name) AS created_by_name,
         m.last_used_by_kind,
         m.last_used_by_id,
         COALESCE(NULLIF(btrim(up.name), ''), NULLIF(btrim(up.email), ''), uak.name) AS last_used_by_name,
         m.last_override_by_kind,
         m.last_override_by_id,
         COALESCE(NULLIF(btrim(op.name), ''), NULLIF(btrim(op.email), ''), oak.name) AS last_override_by_name,
         m.created_at,
         m.updated_at
     FROM merchant_mappings m
     LEFT JOIN contacts ct ON ct.id = m.contact_id
     LEFT JOIN accounts a ON a.id = m.default_account_id
     LEFT JOIN people cp ON m.created_by_kind = 'person' AND cp.id = m.created_by_id
     LEFT JOIN agent_keys cak ON m.created_by_kind = 'agent' AND cak.id = m.created_by_id AND cak.company_id = m.company_id
     LEFT JOIN people up ON m.last_used_by_kind = 'person' AND up.id = m.last_used_by_id
     LEFT JOIN agent_keys uak ON m.last_used_by_kind = 'agent' AND uak.id = m.last_used_by_id AND uak.company_id = m.company_id
     LEFT JOIN people op ON m.last_override_by_kind = 'person' AND op.id = m.last_override_by_id
     LEFT JOIN agent_keys oak ON m.last_override_by_kind = 'agent' AND oak.id = m.last_override_by_id AND oak.company_id = m.company_id";

fn parse_actor_kind(raw: Option<&str>) -> anyhow::Result<Option<ActorKind>> {
    match raw {
        None => Ok(None),
        Some("person") => Ok(Some(ActorKind::Person)),
        Some("agent") => Ok(Some(ActorKind::Agent)),
        Some("system") => Ok(Some(ActorKind::System)),
        Some(other) => Err(anyhow::anyhow!("invalid actor kind in merchant_mappings: {other}")),
    }
}

fn from_row(r: &sqlx::postgres::PgRow) -> anyhow::Result<MerchantMapping> {
    Ok(MerchantMapping {
        id: r.get("id"),
        normalized_merchant_name: r.get("normalized_merchant_name"),
        contact_id: r.get("contact_id"),
        contact_name: r.get("contact_name"),
        default_account_id: r.get("default_account_id"),
        default_account_name: r.get("default_account_name"),
        use_count: r.get("use_count"),
        override_count: r.get("override_count"),
        confidence_score: r.get("confidence_score"),
        last_used_at: r.get("last_used_at"),
        last_override_at: r.get("last_override_at"),
        last_auto_applied_at: r.get("last_auto_applied_at"),
        created_by_kind: parse_actor_kind(r.get::<Option<&str>, _>("created_by_kind"))?,
        created_by_id: r.get("created_by_id"),
        created_by_name: r.get("created_by_name"),
        last_used_by_kind: parse_actor_kind(r.get::<Option<&str>, _>("last_used_by_kind"))?,
        last_used_by_id: r.get("last_used_by_id"),
        last_used_by_name: r.get("last_used_by_name"),
        last_override_by_kind: parse_actor_kind(r.get::<Option<&str>, _>("last_override_by_kind"))?,
        last_override_by_id: r.get("last_override_by_id"),
        last_override_by_name: r.get("last_override_by_name"),
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
    })
}

#[derive(Debug)]
pub enum WriteError {
    DuplicateNormalizedName,
    ForeignKeyViolation(String),
    Db(anyhow::Error),
}

impl fmt::Display for WriteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WriteError::DuplicateNormalizedName => {
                f.write_str("a merchant mapping with this normalized_merchant_name already exists")
            }
            WriteError::ForeignKeyViolation(constraint) => {
                write!(f, "foreign key constraint violated: {constraint}")
            }
            WriteError::Db(e) => fmt::Display::fmt(e, f),
        }
    }
}

impl std::error::Error for WriteError {}

fn map_write_err(e: sqlx::Error) -> WriteError {
    if let sqlx::Error::Database(ref db_err) = e {
        match db_err.code().as_deref() {
            Some("23505") if db_err.constraint() == Some("merchant_mappings_company_name_unique") => {
                return WriteError::DuplicateNormalizedName;
            }
            Some("23503") => {
                let constraint = db_err.constraint().unwrap_or("unknown").to_owned();
                return WriteError::ForeignKeyViolation(constraint);
            }
            _ => {}
        }
    }
    WriteError::Db(e.into())
}

pub struct NewMerchantMapping<'a> {
    pub normalized_merchant_name: &'a str,
    pub contact_id: Option<Uuid>,
    pub default_account_id: Option<Uuid>,
    pub created_by: Option<ActorRef>,
}

pub struct UpdateMerchantMapping<'a> {
    pub normalized_merchant_name: &'a str,
    pub contact_id: Option<Uuid>,
    pub default_account_id: Option<Uuid>,
}

pub struct ImportMerchantMapping<'a> {
    pub normalized_merchant_name: &'a str,
    pub contact_id: Option<Uuid>,
    pub default_account_id: Option<Uuid>,
    pub use_count: i32,
    pub override_count: i32,
    pub confidence_score: f64,
    pub last_used_at: Option<DateTime<Utc>>,
    pub last_override_at: Option<DateTime<Utc>>,
    pub last_auto_applied_at: Option<DateTime<Utc>>,
    pub created_by_kind: Option<ActorKind>,
    pub created_by_id: Option<Uuid>,
    pub last_used_by_kind: Option<ActorKind>,
    pub last_used_by_id: Option<Uuid>,
    pub last_override_by_kind: Option<ActorKind>,
    pub last_override_by_id: Option<Uuid>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Lists all merchant mappings in the current company ordered by `use_count DESC`,
/// `last_used_at DESC NULLS LAST`, `id DESC`.
pub async fn list(tx: &mut Tx) -> anyhow::Result<Vec<MerchantMapping>> {
    let sql = format!(
        "{SELECT_HYDRATED} \
         ORDER BY m.use_count DESC, m.last_used_at DESC NULLS LAST, m.id DESC"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql)).fetch_all(&mut **tx).await?;
    rows.iter().map(from_row).collect()
}

pub async fn get_by_id(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<MerchantMapping>> {
    get_by_id_on(tx, id).await
}

async fn get_by_id_on(conn: &mut PgConnection, id: Uuid) -> anyhow::Result<Option<MerchantMapping>> {
    let sql = format!("{SELECT_HYDRATED} WHERE m.id = $1");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(conn)
        .await?;
    row.as_ref().map(from_row).transpose()
}

/// Looks up one merchant mapping by exact `normalized_merchant_name`.
pub async fn get_by_normalized_name(
    tx: &mut Tx,
    normalized_merchant_name: &str,
) -> anyhow::Result<Option<MerchantMapping>> {
    let sql = format!("{SELECT_HYDRATED} WHERE m.normalized_merchant_name = $1");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(normalized_merchant_name)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(from_row).transpose()
}

/// Looks up an exact mapping and returns it only when it satisfies
/// [`is_auto_apply_eligible`] (including the aggregator `use_count >= 5` guard).
pub async fn find_auto_apply_eligible(
    tx: &mut Tx,
    normalized_merchant_name: &str,
) -> anyhow::Result<Option<MerchantMapping>> {
    let Some(mapping) = get_by_normalized_name(tx, normalized_merchant_name).await? else {
        return Ok(None);
    };
    if mapping.auto_apply_eligible() {
        Ok(Some(mapping))
    } else {
        Ok(None)
    }
}

/// Fetches candidate merchant mappings whose `normalized_merchant_name` contains
/// at least one of `tokens` (escaped LIKE substring match), excluding
/// `exclude_normalized`, ordered by `use_count DESC, last_used_at DESC NULLS LAST`.
pub async fn find_fuzzy_candidates(
    tx: &mut Tx,
    exclude_normalized: &str,
    tokens: &[&str],
    limit: i64,
) -> anyhow::Result<Vec<MerchantMapping>> {
    if tokens.is_empty() || limit <= 0 {
        return Ok(Vec::new());
    }
    let patterns: Vec<String> = tokens.iter().map(|t| format!("%{}%", escape_like(t))).collect();
    let sql = format!(
        "{SELECT_HYDRATED} \
         WHERE m.normalized_merchant_name <> $1 \
           AND EXISTS ( \
               SELECT 1 \
               FROM unnest($2::text[]) AS pat \
               WHERE m.normalized_merchant_name LIKE pat ESCAPE '\\' \
           ) \
         ORDER BY m.use_count DESC, m.last_used_at DESC NULLS LAST, m.id DESC \
         LIMIT $3"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(exclude_normalized)
        .bind(&patterns)
        .bind(limit)
        .fetch_all(&mut **tx)
        .await?;
    rows.iter().map(from_row).collect()
}

/// Creates a manually curated merchant mapping (`use_count = 1`, `override_count = 0`,
/// `confidence_score = 1.0`).
pub async fn create(
    tx: &mut Tx,
    company_id: Uuid,
    new: NewMerchantMapping<'_>,
    now: DateTime<Utc>,
) -> Result<MerchantMapping, WriteError> {
    let id = new_id();
    let (created_by_kind, created_by_id) = match new.created_by {
        Some(a) => (Some(a.kind.as_str()), a.id),
        None => (None, None),
    };
    sqlx::query(
        "INSERT INTO merchant_mappings (
             id, company_id, normalized_merchant_name, contact_id, default_account_id,
             use_count, override_count, confidence_score,
             created_by_kind, created_by_id, created_at, updated_at
         ) VALUES (
             $1, $2, $3, $4, $5,
             1, 0, 1.0,
             $6, $7, $8, $8
         )",
    )
    .bind(id)
    .bind(company_id)
    .bind(new.normalized_merchant_name)
    .bind(new.contact_id)
    .bind(new.default_account_id)
    .bind(created_by_kind)
    .bind(created_by_id)
    .bind(now)
    .execute(&mut **tx)
    .await
    .map_err(map_write_err)?;

    get_by_id(tx, id)
        .await
        .map_err(WriteError::Db)?
        .ok_or_else(|| WriteError::Db(anyhow::anyhow!("newly inserted merchant_mapping missing")))
}

/// Updates `normalized_merchant_name`, `contact_id`, and `default_account_id`
/// on an existing merchant mapping.
pub async fn update(
    tx: &mut Tx,
    id: Uuid,
    upd: UpdateMerchantMapping<'_>,
    now: DateTime<Utc>,
) -> Result<Option<MerchantMapping>, WriteError> {
    let done = sqlx::query(
        "UPDATE merchant_mappings
         SET normalized_merchant_name = $2,
             contact_id = $3,
             default_account_id = $4,
             updated_at = $5
         WHERE id = $1",
    )
    .bind(id)
    .bind(upd.normalized_merchant_name)
    .bind(upd.contact_id)
    .bind(upd.default_account_id)
    .bind(now)
    .execute(&mut **tx)
    .await
    .map_err(map_write_err)?;

    if done.rows_affected() == 0 {
        return Ok(None);
    }
    get_by_id(tx, id).await.map_err(WriteError::Db)
}

/// Permanently deletes a merchant mapping by id.
pub async fn delete(tx: &mut Tx, id: Uuid) -> anyhow::Result<bool> {
    let done = sqlx::query("DELETE FROM merchant_mappings WHERE id = $1")
        .bind(id)
        .execute(&mut **tx)
        .await?;
    Ok(done.rows_affected() > 0)
}

/// Stamps `last_auto_applied_at = now` on a mapping that was just auto-applied
/// during post-import processing (without re-learning).
pub async fn mark_auto_applied(tx: &mut Tx, id: Uuid, now: DateTime<Utc>) -> anyhow::Result<Option<MerchantMapping>> {
    let done = sqlx::query(
        "UPDATE merchant_mappings
         SET last_auto_applied_at = $2, updated_at = $2
         WHERE id = $1",
    )
    .bind(id)
    .bind(now)
    .execute(&mut **tx)
    .await?;
    if done.rows_affected() == 0 {
        return Ok(None);
    }
    get_by_id(tx, id).await
}

/// Records one categorization observation into merchant memory inside the
/// caller's transaction (`tx`).
///
/// Designed to be called inside the bank-transaction categorize transaction
/// (#51). Errors are never swallowed: any database or foreign-key failure
/// returns `Err(WriteError)` so the enclosing transaction rolls back cleanly.
///
/// Returns `Ok(None)` when `normalized` is blank or both `contact_id` and
/// `default_account_id` are `None` (e.g. a split entry with no contact).
pub async fn learn(
    tx: &mut Tx,
    company_id: Uuid,
    normalized: &str,
    contact_id: Option<Uuid>,
    default_account_id: Option<Uuid>,
    actor: ActorRef,
    now: DateTime<Utc>,
) -> Result<Option<LearnResult>, WriteError> {
    let normalized = normalized.trim();
    if normalized.is_empty() || (contact_id.is_none() && default_account_id.is_none()) {
        return Ok(None);
    }

    let existing_row = sqlx::query(
        "SELECT id, contact_id, default_account_id, use_count, override_count, confidence_score
         FROM merchant_mappings
         WHERE normalized_merchant_name = $1
         FOR UPDATE",
    )
    .bind(normalized)
    .fetch_optional(&mut **tx)
    .await
    .map_err(map_write_err)?;

    let existing = existing_row.map(|r| {
        let id: Uuid = r.get("id");
        let state = MappingState {
            contact_id: r.get("contact_id"),
            default_account_id: r.get("default_account_id"),
            use_count: r.get("use_count"),
            override_count: r.get("override_count"),
            confidence_score: r.get("confidence_score"),
        };
        (id, state)
    });

    let Some(transition) = merchant_mapping::learn_step(existing.map(|(_, s)| s), contact_id, default_account_id)
    else {
        return Ok(None);
    };

    let actor_kind = actor.kind.as_str();
    let actor_id = actor.id;

    let id = match existing {
        None => {
            let id = new_id();
            sqlx::query(
                "INSERT INTO merchant_mappings (
                     id, company_id, normalized_merchant_name, contact_id, default_account_id,
                     use_count, override_count, confidence_score,
                     last_used_at, created_by_kind, created_by_id,
                     last_used_by_kind, last_used_by_id,
                     created_at, updated_at
                 ) VALUES (
                     $1, $2, $3, $4, $5,
                     $6, $7, $8,
                     $9, $10, $11,
                     $10, $11,
                     $9, $9
                 )",
            )
            .bind(id)
            .bind(company_id)
            .bind(normalized)
            .bind(transition.state.contact_id)
            .bind(transition.state.default_account_id)
            .bind(transition.state.use_count)
            .bind(transition.state.override_count)
            .bind(transition.state.confidence_score)
            .bind(now)
            .bind(actor_kind)
            .bind(actor_id)
            .execute(&mut **tx)
            .await
            .map_err(map_write_err)?;
            id
        }
        Some((id, _)) => {
            if transition.action.is_override() {
                sqlx::query(
                    "UPDATE merchant_mappings
                     SET contact_id = $2,
                         default_account_id = $3,
                         use_count = $4,
                         override_count = $5,
                         confidence_score = $6,
                         last_used_at = $7,
                         last_used_by_kind = $8,
                         last_used_by_id = $9,
                         last_override_at = $7,
                         last_override_by_kind = $8,
                         last_override_by_id = $9,
                         updated_at = $7
                     WHERE id = $1",
                )
                .bind(id)
                .bind(transition.state.contact_id)
                .bind(transition.state.default_account_id)
                .bind(transition.state.use_count)
                .bind(transition.state.override_count)
                .bind(transition.state.confidence_score)
                .bind(now)
                .bind(actor_kind)
                .bind(actor_id)
                .execute(&mut **tx)
                .await
                .map_err(map_write_err)?;
            } else {
                sqlx::query(
                    "UPDATE merchant_mappings
                     SET contact_id = $2,
                         default_account_id = $3,
                         use_count = $4,
                         override_count = $5,
                         confidence_score = $6,
                         last_used_at = $7,
                         last_used_by_kind = $8,
                         last_used_by_id = $9,
                         updated_at = $7
                     WHERE id = $1",
                )
                .bind(id)
                .bind(transition.state.contact_id)
                .bind(transition.state.default_account_id)
                .bind(transition.state.use_count)
                .bind(transition.state.override_count)
                .bind(transition.state.confidence_score)
                .bind(now)
                .bind(actor_kind)
                .bind(actor_id)
                .execute(&mut **tx)
                .await
                .map_err(map_write_err)?;
            }
            id
        }
    };

    let mapping = get_by_id(tx, id)
        .await
        .map_err(WriteError::Db)?
        .ok_or_else(|| WriteError::Db(anyhow::anyhow!("learned merchant_mapping missing after write")))?;

    Ok(Some(LearnResult {
        action: transition.action,
        mapping,
    }))
}

/// Normalizes a raw bank transaction `description` and calls [`learn`].
pub async fn learn_from_description(
    tx: &mut Tx,
    company_id: Uuid,
    description: Option<&str>,
    contact_id: Option<Uuid>,
    default_account_id: Option<Uuid>,
    actor: ActorRef,
    now: DateTime<Utc>,
) -> Result<Option<LearnResult>, WriteError> {
    let normalized = merchant_mapping::normalize_opt(description);
    if normalized.is_empty() {
        return Ok(None);
    }
    learn(tx, company_id, &normalized, contact_id, default_account_id, actor, now).await
}

/// Idempotently upserts an imported merchant mapping inside a Postgres
/// savepoint so a unique-constraint failure rolls back only this row without
/// poisoning the enclosing import transaction.
pub async fn import_upsert_in_savepoint(
    tx: &mut Tx,
    company_id: Uuid,
    existing_id: Option<Uuid>,
    input: ImportMerchantMapping<'_>,
) -> Result<(MerchantMapping, UpsertOutcome), WriteError> {
    let mut sp = tx.begin().await.map_err(|e| WriteError::Db(e.into()))?;

    if let Some(id) = existing_id
        && let Some(current) = get_by_id_on(&mut sp, id).await.map_err(WriteError::Db)?
    {
        let unchanged = current.normalized_merchant_name == input.normalized_merchant_name
            && current.contact_id == input.contact_id
            && current.default_account_id == input.default_account_id
            && current.use_count == input.use_count
            && current.override_count == input.override_count
            && (current.confidence_score - input.confidence_score).abs() < 1e-12
            && current.last_used_at == input.last_used_at
            && current.last_override_at == input.last_override_at
            && current.last_auto_applied_at == input.last_auto_applied_at
            && current.created_by_kind == input.created_by_kind
            && current.created_by_id == input.created_by_id
            && current.last_used_by_kind == input.last_used_by_kind
            && current.last_used_by_id == input.last_used_by_id
            && current.last_override_by_kind == input.last_override_by_kind
            && current.last_override_by_id == input.last_override_by_id;
        if unchanged {
            sp.commit().await.map_err(|e| WriteError::Db(e.into()))?;
            return Ok((current, UpsertOutcome::Unchanged));
        }

        let res = sqlx::query(
            "UPDATE merchant_mappings
             SET normalized_merchant_name = $2,
                 contact_id = $3,
                 default_account_id = $4,
                 use_count = $5,
                 override_count = $6,
                 confidence_score = $7,
                 last_used_at = $8,
                 last_override_at = $9,
                 last_auto_applied_at = $10,
                 created_by_kind = $11,
                 created_by_id = $12,
                 last_used_by_kind = $13,
                 last_used_by_id = $14,
                 last_override_by_kind = $15,
                 last_override_by_id = $16,
                 updated_at = $17
             WHERE id = $1",
        )
        .bind(id)
        .bind(input.normalized_merchant_name)
        .bind(input.contact_id)
        .bind(input.default_account_id)
        .bind(input.use_count)
        .bind(input.override_count)
        .bind(input.confidence_score)
        .bind(input.last_used_at)
        .bind(input.last_override_at)
        .bind(input.last_auto_applied_at)
        .bind(input.created_by_kind.map(ActorKind::as_str))
        .bind(input.created_by_id)
        .bind(input.last_used_by_kind.map(ActorKind::as_str))
        .bind(input.last_used_by_id)
        .bind(input.last_override_by_kind.map(ActorKind::as_str))
        .bind(input.last_override_by_id)
        .bind(input.updated_at)
        .execute(&mut *sp)
        .await;

        match res {
            Ok(_) => {
                let updated = get_by_id_on(&mut sp, id)
                    .await
                    .map_err(WriteError::Db)?
                    .ok_or_else(|| WriteError::Db(anyhow::anyhow!("updated merchant_mapping missing")))?;
                sp.commit().await.map_err(|e| WriteError::Db(e.into()))?;
                return Ok((updated, UpsertOutcome::Updated));
            }
            Err(e) => {
                sp.rollback().await.ok();
                return Err(map_write_err(e));
            }
        }
    }

    let id = existing_id.unwrap_or_else(new_id);
    let res = sqlx::query(
        "INSERT INTO merchant_mappings (
             id, company_id, normalized_merchant_name, contact_id, default_account_id,
             use_count, override_count, confidence_score,
             last_used_at, last_override_at, last_auto_applied_at,
             created_by_kind, created_by_id,
             last_used_by_kind, last_used_by_id,
             last_override_by_kind, last_override_by_id,
             created_at, updated_at
         ) VALUES (
             $1, $2, $3, $4, $5,
             $6, $7, $8,
             $9, $10, $11,
             $12, $13,
             $14, $15,
             $16, $17,
             $18, $19
         )",
    )
    .bind(id)
    .bind(company_id)
    .bind(input.normalized_merchant_name)
    .bind(input.contact_id)
    .bind(input.default_account_id)
    .bind(input.use_count)
    .bind(input.override_count)
    .bind(input.confidence_score)
    .bind(input.last_used_at)
    .bind(input.last_override_at)
    .bind(input.last_auto_applied_at)
    .bind(input.created_by_kind.map(ActorKind::as_str))
    .bind(input.created_by_id)
    .bind(input.last_used_by_kind.map(ActorKind::as_str))
    .bind(input.last_used_by_id)
    .bind(input.last_override_by_kind.map(ActorKind::as_str))
    .bind(input.last_override_by_id)
    .bind(input.created_at)
    .bind(input.updated_at)
    .execute(&mut *sp)
    .await;

    match res {
        Ok(_) => {
            let inserted = get_by_id_on(&mut sp, id)
                .await
                .map_err(WriteError::Db)?
                .ok_or_else(|| WriteError::Db(anyhow::anyhow!("inserted merchant_mapping missing")))?;
            sp.commit().await.map_err(|e| WriteError::Db(e.into()))?;
            Ok((inserted, UpsertOutcome::Inserted))
        }
        Err(e) => {
            sp.rollback().await.ok();
            Err(map_write_err(e))
        }
    }
}
