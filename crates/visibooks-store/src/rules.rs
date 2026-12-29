//! Categorization rules and immutable content-addressed rule versions storage.
//!
//! Every query runs inside a company-scoped [`Tx`] protected by forced
//! row-level security. Rule versions are append-only and row-locked on the
//! parent rule row during capture.

use std::collections::BTreeMap;

use chrono::{DateTime, NaiveDate, Utc};
use serde::Serialize;
use serde_json::Value;
use sqlx::{PgConnection, Row};
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::bank_transaction::TransactionStatus;
use visibooks_domain::rule::{
    AmountMatch, MatchCandidate, RuleAction, RuleDefinition, canonical_segments, is_equivalent_definition,
    matches_transaction,
};
use visibooks_domain::search::like_substring_pattern;
use visibooks_domain::segment::LineSegmentAssignment;

use crate::import::UpsertOutcome;
use crate::{Tx, new_id};

/// Hydrated segment assignment attached to a categorization rule.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RuleSegmentRow {
    pub segment_type_id: Uuid,
    pub segment_type_name: String,
    pub segment_type_code: String,
    pub segment_id: Uuid,
    pub segment_name: String,
    pub segment_code: String,
}

/// Hydrated categorization rule row joined with its category account, feed
/// account, optional contact, segments, and current rule version + provenance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CategorizationRuleRow {
    pub id: Uuid,
    pub name: String,
    pub description_pattern: String,
    pub rule_action: RuleAction,
    pub amount_match: AmountMatch,
    pub amount_value_cents: Option<Cents>,
    pub amount_max_cents: Option<Cents>,
    pub category_account_id: Option<Uuid>,
    pub category_account_number: Option<String>,
    pub category_account_name: Option<String>,
    pub feed_account_id: Option<Uuid>,
    pub feed_account_name: Option<String>,
    pub contact_id: Option<Uuid>,
    pub contact_name: Option<String>,
    pub segments: Vec<RuleSegmentRow>,
    pub active: bool,
    pub auto_apply: bool,
    pub applied_count: i32,
    pub current_rule_version_id: Option<Uuid>,
    pub rule_version: Option<i32>,
    pub definition_sha256: Option<String>,
    pub source: Option<String>,
    pub created_by: Option<Uuid>,
    pub created_by_name: Option<String>,
    pub provenance: Value,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl CategorizationRuleRow {
    pub fn segment_assignments(&self) -> Vec<LineSegmentAssignment> {
        self.segments
            .iter()
            .map(|s| LineSegmentAssignment {
                segment_type_id: s.segment_type_id,
                segment_id: s.segment_id,
            })
            .collect()
    }

    pub fn to_definition(&self) -> RuleDefinition {
        RuleDefinition {
            name: self.name.clone(),
            description_pattern: self.description_pattern.clone(),
            rule_action: self.rule_action,
            amount_match: self.amount_match,
            amount_value_cents: self.amount_value_cents,
            amount_max_cents: self.amount_max_cents,
            category_account_id: self.category_account_id,
            feed_account_id: self.feed_account_id,
            contact_id: self.contact_id,
            segments: self.segment_assignments(),
            active: self.active,
            auto_apply: self.auto_apply,
        }
    }
}

/// One historical rule version across the company, joined with its parent rule
/// name and creator name (for playbook history).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuleVersionHistoryRow {
    pub id: Uuid,
    pub rule_id: Uuid,
    pub rule_name: String,
    pub version_number: i32,
    pub definition_sha256: String,
    pub snapshot: Value,
    pub evidence: Value,
    pub source: String,
    pub created_by: Option<Uuid>,
    pub created_by_name: Option<String>,
    pub created_at: DateTime<Utc>,
}

/// Immutable content-addressed rule version row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RuleVersionRow {
    pub id: Uuid,
    pub rule_id: Uuid,
    pub version_number: i32,
    pub definition_sha256: String,
    pub snapshot: Value,
    pub evidence: Value,
    pub source: String,
    pub created_by: Option<Uuid>,
    pub created_by_name: Option<String>,
    pub created_at: DateTime<Utc>,
}

/// Input to [`capture_rule_version`].
pub struct NewRuleVersion<'a> {
    pub rule_id: Uuid,
    pub definition_sha256: &'a str,
    pub snapshot: &'a Value,
    pub evidence: &'a Value,
    pub source: &'a str,
    pub created_by: Option<Uuid>,
}

/// Result of [`capture_rule_version`]: the resolved version row and whether a
/// new immutable version was inserted (`true`) or an existing content-addressed
/// version was reused (`false`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapturedVersion {
    pub version: RuleVersionRow,
    pub created: bool,
}

/// Optional filters for [`list`].
#[derive(Debug, Default, Clone, Copy)]
pub struct ListRulesFilter {
    pub active: Option<bool>,
    pub auto_apply: Option<bool>,
    pub rule_action: Option<RuleAction>,
    pub feed_account_id: Option<Uuid>,
}

/// Pending transaction summary returned by [`preview_matches`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MatchingTransactionPreview {
    pub id: Uuid,
    pub posted_on: NaiveDate,
    pub description: Option<String>,
    pub amount_cents: Cents,
    pub feed_account_id: Uuid,
    pub feed_account_name: String,
}

/// Historical bank transaction summary returned by [`preview_historical_matches`]
/// (across all statuses: pending, categorized, matched, ignored).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HistoricalMatchPreview {
    pub id: Uuid,
    pub posted_on: NaiveDate,
    pub description: Option<String>,
    pub amount_cents: Cents,
    pub status: TransactionStatus,
    pub feed_account_id: Uuid,
    pub feed_account_name: String,
}

/// Hydrated rule + version record used by `ledger.lineage`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuleLineageVersion {
    pub rule_id: Uuid,
    pub rule_name: String,
    pub version_id: Uuid,
    pub version_number: i32,
    pub definition_sha256: String,
    pub snapshot: Value,
}

const RULE_SELECT: &str = "SELECT r.id,
         r.name,
         r.description_pattern,
         r.rule_action,
         r.amount_match,
         r.amount_value_cents,
         r.amount_max_cents,
         r.category_account_id,
         a.number AS category_account_number,
         a.name AS category_account_name,
         r.feed_account_id,
         fa.name AS feed_account_name,
         r.contact_id,
         ct.name AS contact_name,
         r.active,
         r.auto_apply,
         r.applied_count,
         r.current_rule_version_id,
         rv.version_number AS rule_version,
         rv.definition_sha256 AS definition_sha256,
         rv.source AS version_source,
         rv.created_by AS version_created_by,
         COALESCE(NULLIF(btrim(rvp.name), ''), NULLIF(btrim(rvp.email), '')) AS version_created_by_name,
         COALESCE(rv.evidence, '{}'::jsonb) AS version_evidence,
         r.created_at,
         r.updated_at
     FROM categorization_rules r
     LEFT JOIN accounts a ON a.id = r.category_account_id
     LEFT JOIN feed_accounts fa ON fa.id = r.feed_account_id
     LEFT JOIN contacts ct ON ct.id = r.contact_id
     LEFT JOIN rule_versions rv ON rv.id = r.current_rule_version_id
     LEFT JOIN people rvp ON rvp.id = rv.created_by";

const VERSION_SELECT: &str = "SELECT v.id,
         v.rule_id,
         v.version_number,
         v.definition_sha256,
         v.snapshot,
         v.evidence,
         v.source,
         v.created_by,
         COALESCE(NULLIF(btrim(p.name), ''), NULLIF(btrim(p.email), '')) AS created_by_name,
         v.created_at
     FROM rule_versions v
     LEFT JOIN people p ON p.id = v.created_by";

fn rule_from_row(r: &sqlx::postgres::PgRow) -> anyhow::Result<CategorizationRuleRow> {
    let raw_action: &str = r.get("rule_action");
    let rule_action = RuleAction::parse(raw_action)
        .ok_or_else(|| anyhow::anyhow!("invalid categorization_rules.rule_action in db: {raw_action:?}"))?;

    let raw_match: &str = r.get("amount_match");
    let amount_match = AmountMatch::parse(raw_match)
        .ok_or_else(|| anyhow::anyhow!("invalid categorization_rules.amount_match in db: {raw_match:?}"))?;

    Ok(CategorizationRuleRow {
        id: r.get("id"),
        name: r.get("name"),
        description_pattern: r.get("description_pattern"),
        rule_action,
        amount_match,
        amount_value_cents: r.get::<Option<i64>, _>("amount_value_cents").map(Cents),
        amount_max_cents: r.get::<Option<i64>, _>("amount_max_cents").map(Cents),
        category_account_id: r.get("category_account_id"),
        category_account_number: r.get("category_account_number"),
        category_account_name: r.get("category_account_name"),
        feed_account_id: r.get("feed_account_id"),
        feed_account_name: r.get("feed_account_name"),
        contact_id: r.get("contact_id"),
        contact_name: r.get("contact_name"),
        segments: Vec::new(),
        active: r.get("active"),
        auto_apply: r.get("auto_apply"),
        applied_count: r.get("applied_count"),
        current_rule_version_id: r.get("current_rule_version_id"),
        rule_version: r.get("rule_version"),
        definition_sha256: r.get("definition_sha256"),
        source: r.get("version_source"),
        created_by: r.get("version_created_by"),
        created_by_name: r.get("version_created_by_name"),
        provenance: r.get("version_evidence"),
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
    })
}

async fn list_segments_for_rules(
    tx: &mut Tx,
    rule_ids: &[Uuid],
) -> anyhow::Result<BTreeMap<Uuid, Vec<RuleSegmentRow>>> {
    if rule_ids.is_empty() {
        return Ok(BTreeMap::new());
    }
    let rows = sqlx::query(
        "SELECT rs.rule_id,
                rs.segment_type_id,
                st.name AS segment_type_name,
                st.code AS segment_type_code,
                rs.segment_id,
                s.name AS segment_name,
                s.code AS segment_code
         FROM categorization_rule_segments rs
         JOIN segment_types st ON st.id = rs.segment_type_id
         JOIN segments s ON s.id = rs.segment_id
         WHERE rs.rule_id = ANY($1)
         ORDER BY st.position ASC, st.name ASC, rs.id ASC",
    )
    .bind(rule_ids)
    .fetch_all(&mut **tx)
    .await?;

    let mut by_rule: BTreeMap<Uuid, Vec<RuleSegmentRow>> = BTreeMap::new();
    for r in rows {
        let rule_id: Uuid = r.get("rule_id");
        by_rule.entry(rule_id).or_default().push(RuleSegmentRow {
            segment_type_id: r.get("segment_type_id"),
            segment_type_name: r.get("segment_type_name"),
            segment_type_code: r.get("segment_type_code"),
            segment_id: r.get("segment_id"),
            segment_name: r.get("segment_name"),
            segment_code: r.get("segment_code"),
        });
    }
    Ok(by_rule)
}

async fn attach_segments(tx: &mut Tx, rules: &mut [CategorizationRuleRow]) -> anyhow::Result<()> {
    if rules.is_empty() {
        return Ok(());
    }
    let ids: Vec<Uuid> = rules.iter().map(|r| r.id).collect();
    let mut by_rule = list_segments_for_rules(tx, &ids).await?;
    for r in rules.iter_mut() {
        if let Some(segs) = by_rule.remove(&r.id) {
            r.segments = segs;
        }
    }
    Ok(())
}

async fn replace_rule_segments(
    tx: &mut Tx,
    company_id: Uuid,
    rule_id: Uuid,
    segments: &[LineSegmentAssignment],
    now: DateTime<Utc>,
) -> anyhow::Result<()> {
    sqlx::query("DELETE FROM categorization_rule_segments WHERE rule_id = $1")
        .bind(rule_id)
        .execute(&mut **tx)
        .await?;
    for seg in canonical_segments(segments) {
        sqlx::query(
            "INSERT INTO categorization_rule_segments (
                 id, company_id, rule_id, segment_type_id, segment_id, created_at
             ) VALUES ($1, $2, $3, $4, $5, $6)",
        )
        .bind(new_id())
        .bind(company_id)
        .bind(rule_id)
        .bind(seg.segment_type_id)
        .bind(seg.segment_id)
        .bind(now)
        .execute(&mut **tx)
        .await?;
    }
    Ok(())
}

fn version_from_row(r: &sqlx::postgres::PgRow) -> RuleVersionRow {
    RuleVersionRow {
        id: r.get("id"),
        rule_id: r.get("rule_id"),
        version_number: r.get("version_number"),
        definition_sha256: r.get("definition_sha256"),
        snapshot: r.get("snapshot"),
        evidence: r.get("evidence"),
        source: r.get("source"),
        created_by: r.get("created_by"),
        created_by_name: r.get("created_by_name"),
        created_at: r.get("created_at"),
    }
}

pub async fn get(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<CategorizationRuleRow>> {
    let sql = format!("{RULE_SELECT} WHERE r.id = $1");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    let Some(mut rule) = row.as_ref().map(rule_from_row).transpose()? else {
        return Ok(None);
    };
    attach_segments(tx, std::slice::from_mut(&mut rule)).await?;
    Ok(Some(rule))
}

/// Locks the rule row (`FOR UPDATE`) and returns the hydrated rule.
pub async fn get_for_update(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<CategorizationRuleRow>> {
    let locked: Option<Uuid> = sqlx::query_scalar("SELECT id FROM categorization_rules WHERE id = $1 FOR UPDATE")
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    let Some(rule_id) = locked else {
        return Ok(None);
    };
    get(tx, rule_id).await
}

pub async fn list(tx: &mut Tx, filter: &ListRulesFilter) -> anyhow::Result<Vec<CategorizationRuleRow>> {
    let sql = format!(
        "{RULE_SELECT}
         WHERE ($1::boolean IS NULL OR r.active = $1)
           AND ($2::boolean IS NULL OR r.auto_apply = $2)
           AND ($3::text IS NULL OR r.rule_action = $3)
           AND ($4::uuid IS NULL OR r.feed_account_id = $4)
         ORDER BY r.created_at DESC, r.id DESC"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(filter.active)
        .bind(filter.auto_apply)
        .bind(filter.rule_action.map(RuleAction::as_str))
        .bind(filter.feed_account_id)
        .fetch_all(&mut **tx)
        .await?;
    let mut out: Vec<CategorizationRuleRow> = rows.iter().map(rule_from_row).collect::<anyhow::Result<_>>()?;
    attach_segments(tx, &mut out).await?;
    Ok(out)
}

/// Lists active `auto_apply` rules oldest-first, matching post-import automation order.
pub async fn list_auto_apply(tx: &mut Tx) -> anyhow::Result<Vec<CategorizationRuleRow>> {
    let sql = format!(
        "{RULE_SELECT}
         WHERE r.active = true AND r.auto_apply = true
         ORDER BY r.created_at ASC, r.id ASC"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql)).fetch_all(&mut **tx).await?;
    let mut out: Vec<CategorizationRuleRow> = rows.iter().map(rule_from_row).collect::<anyhow::Result<_>>()?;
    attach_segments(tx, &mut out).await?;
    Ok(out)
}

/// Lists active categorization rules oldest-first (used by conflict checks and
/// `business_context.playbook`).
pub async fn list_active_oldest_first(tx: &mut Tx) -> anyhow::Result<Vec<CategorizationRuleRow>> {
    let sql = format!(
        "{RULE_SELECT}
         WHERE r.active = true
         ORDER BY r.created_at ASC, r.id ASC"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql)).fetch_all(&mut **tx).await?;
    let mut out: Vec<CategorizationRuleRow> = rows.iter().map(rule_from_row).collect::<anyhow::Result<_>>()?;
    attach_segments(tx, &mut out).await?;
    Ok(out)
}

pub async fn create(
    tx: &mut Tx,
    company_id: Uuid,
    def: &RuleDefinition,
    now: DateTime<Utc>,
) -> anyhow::Result<CategorizationRuleRow> {
    let id = new_id();
    sqlx::query(
        "INSERT INTO categorization_rules (
             id, company_id, name, description_pattern, rule_action,
             amount_match, amount_value_cents, amount_max_cents,
             category_account_id, feed_account_id, contact_id,
             active, auto_apply, applied_count, created_at, updated_at
         ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, 0, $14, $14)",
    )
    .bind(id)
    .bind(company_id)
    .bind(&def.name)
    .bind(&def.description_pattern)
    .bind(def.rule_action.as_str())
    .bind(def.amount_match.as_str())
    .bind(def.amount_value_cents.map(|c| c.0))
    .bind(def.amount_max_cents.map(|c| c.0))
    .bind(def.category_account_id)
    .bind(def.feed_account_id)
    .bind(def.contact_id)
    .bind(def.active)
    .bind(def.auto_apply)
    .bind(now)
    .execute(&mut **tx)
    .await?;

    if !def.segments.is_empty() {
        replace_rule_segments(tx, company_id, id, &def.segments, now).await?;
    }

    get(tx, id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("inserted categorization_rule {id} disappeared"))
}

pub async fn update(
    tx: &mut Tx,
    id: Uuid,
    def: &RuleDefinition,
    now: DateTime<Utc>,
) -> anyhow::Result<Option<CategorizationRuleRow>> {
    let updated: Option<(Uuid, Uuid)> = sqlx::query_as(
        "UPDATE categorization_rules
         SET name = $2,
             description_pattern = $3,
             rule_action = $4,
             amount_match = $5,
             amount_value_cents = $6,
             amount_max_cents = $7,
             category_account_id = $8,
             feed_account_id = $9,
             contact_id = $10,
             active = $11,
             auto_apply = $12,
             updated_at = $13
         WHERE id = $1
         RETURNING id, company_id",
    )
    .bind(id)
    .bind(&def.name)
    .bind(&def.description_pattern)
    .bind(def.rule_action.as_str())
    .bind(def.amount_match.as_str())
    .bind(def.amount_value_cents.map(|c| c.0))
    .bind(def.amount_max_cents.map(|c| c.0))
    .bind(def.category_account_id)
    .bind(def.feed_account_id)
    .bind(def.contact_id)
    .bind(def.active)
    .bind(def.auto_apply)
    .bind(now)
    .fetch_optional(&mut **tx)
    .await?;

    match updated {
        Some((rid, company_id)) => {
            replace_rule_segments(tx, company_id, rid, &def.segments, now).await?;
            get(tx, rid).await
        }
        None => Ok(None),
    }
}

pub async fn deactivate(tx: &mut Tx, id: Uuid, now: DateTime<Utc>) -> anyhow::Result<Option<CategorizationRuleRow>> {
    let updated: Option<Uuid> = sqlx::query_scalar(
        "UPDATE categorization_rules
         SET active = false,
             auto_apply = false,
             updated_at = $2
         WHERE id = $1
         RETURNING id",
    )
    .bind(id)
    .bind(now)
    .fetch_optional(&mut **tx)
    .await?;

    match updated {
        Some(rid) => get(tx, rid).await,
        None => Ok(None),
    }
}

pub async fn increment_applied_count(
    tx: &mut Tx,
    id: Uuid,
    delta: i32,
    now: DateTime<Utc>,
) -> anyhow::Result<Option<CategorizationRuleRow>> {
    let updated: Option<Uuid> = sqlx::query_scalar(
        "UPDATE categorization_rules
         SET applied_count = applied_count + $2,
             updated_at = $3
         WHERE id = $1
         RETURNING id",
    )
    .bind(id)
    .bind(delta)
    .bind(now)
    .fetch_optional(&mut **tx)
    .await?;

    match updated {
        Some(rid) => get(tx, rid).await,
        None => Ok(None),
    }
}

/// Content-addressed capture of an immutable `rule_versions` row.
///
/// Row-locks the parent `categorization_rules` row (`FOR UPDATE`). If a version
/// with the same `definition_sha256` already exists for this rule, reuses it
/// without incrementing `version_number`. Otherwise inserts `MAX(version_number) + 1`.
/// Always updates `categorization_rules.current_rule_version_id`.
pub async fn capture_rule_version(
    tx: &mut Tx,
    company_id: Uuid,
    new: NewRuleVersion<'_>,
    now: DateTime<Utc>,
) -> anyhow::Result<CapturedVersion> {
    sqlx::query("SELECT id FROM categorization_rules WHERE id = $1 FOR UPDATE")
        .bind(new.rule_id)
        .fetch_one(&mut **tx)
        .await?;

    let existing_sql = format!(
        "{VERSION_SELECT}
         WHERE v.rule_id = $1 AND v.definition_sha256 = $2"
    );
    if let Some(row) = sqlx::query(sqlx::AssertSqlSafe(existing_sql))
        .bind(new.rule_id)
        .bind(new.definition_sha256)
        .fetch_optional(&mut **tx)
        .await?
    {
        let existing = version_from_row(&row);
        sqlx::query(
            "UPDATE categorization_rules
             SET current_rule_version_id = $2
             WHERE id = $1",
        )
        .bind(new.rule_id)
        .bind(existing.id)
        .execute(&mut **tx)
        .await?;
        return Ok(CapturedVersion {
            version: existing,
            created: false,
        });
    }

    let next_version: i32 = sqlx::query_scalar(
        "SELECT COALESCE(MAX(version_number), 0) + 1
         FROM rule_versions
         WHERE rule_id = $1",
    )
    .bind(new.rule_id)
    .fetch_one(&mut **tx)
    .await?;

    let id = new_id();
    sqlx::query(
        "INSERT INTO rule_versions (
             id, company_id, rule_id, version_number,
             definition_sha256, snapshot, evidence, source, created_by, created_at
         ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)",
    )
    .bind(id)
    .bind(company_id)
    .bind(new.rule_id)
    .bind(next_version)
    .bind(new.definition_sha256)
    .bind(new.snapshot)
    .bind(new.evidence)
    .bind(new.source)
    .bind(new.created_by)
    .bind(now)
    .execute(&mut **tx)
    .await?;

    sqlx::query(
        "UPDATE categorization_rules
         SET current_rule_version_id = $2
         WHERE id = $1",
    )
    .bind(new.rule_id)
    .bind(id)
    .execute(&mut **tx)
    .await?;

    let version = get_version(tx, id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("inserted rule_version {id} disappeared"))?;

    Ok(CapturedVersion { version, created: true })
}

pub async fn list_versions(tx: &mut Tx, rule_id: Uuid) -> anyhow::Result<Vec<RuleVersionRow>> {
    let sql = format!(
        "{VERSION_SELECT}
         WHERE v.rule_id = $1
         ORDER BY v.version_number DESC, v.id DESC"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(rule_id)
        .fetch_all(&mut **tx)
        .await?;
    Ok(rows.iter().map(version_from_row).collect())
}

pub async fn get_version(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<RuleVersionRow>> {
    let sql = format!("{VERSION_SELECT} WHERE v.id = $1");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    Ok(row.as_ref().map(version_from_row))
}

/// Fetches a `rule_versions` row joined with its parent rule name for lineage
/// resolution.
pub async fn get_version_with_rule(tx: &mut Tx, version_id: Uuid) -> anyhow::Result<Option<RuleLineageVersion>> {
    let row = sqlx::query(
        "SELECT r.id AS rule_id,
                r.name AS rule_name,
                v.id AS version_id,
                v.version_number,
                v.definition_sha256,
                v.snapshot
         FROM rule_versions v
         JOIN categorization_rules r ON r.id = v.rule_id
         WHERE v.id = $1",
    )
    .bind(version_id)
    .fetch_optional(&mut **tx)
    .await?;

    Ok(row.map(|r| RuleLineageVersion {
        rule_id: r.get("rule_id"),
        rule_name: r.get("rule_name"),
        version_id: r.get("version_id"),
        version_number: r.get("version_number"),
        definition_sha256: r.get("definition_sha256"),
        snapshot: r.get("snapshot"),
    }))
}

/// Lists every immutable rule version across the company oldest-first, joined
/// with its rule name and creator name (used by `business_context.playbook` history).
pub async fn list_all_versions_oldest_first(tx: &mut Tx) -> anyhow::Result<Vec<RuleVersionHistoryRow>> {
    let rows = sqlx::query(
        "SELECT v.id,
                v.rule_id,
                r.name AS rule_name,
                v.version_number,
                v.definition_sha256,
                v.snapshot,
                v.evidence,
                v.source,
                v.created_by,
                COALESCE(NULLIF(btrim(p.name), ''), NULLIF(btrim(p.email), '')) AS created_by_name,
                v.created_at
         FROM rule_versions v
         JOIN categorization_rules r ON r.id = v.rule_id
         LEFT JOIN people p ON p.id = v.created_by
         ORDER BY v.created_at ASC, v.id ASC",
    )
    .fetch_all(&mut **tx)
    .await?;

    Ok(rows
        .into_iter()
        .map(|r| RuleVersionHistoryRow {
            id: r.get("id"),
            rule_id: r.get("rule_id"),
            rule_name: r.get("rule_name"),
            version_number: r.get("version_number"),
            definition_sha256: r.get("definition_sha256"),
            snapshot: r.get("snapshot"),
            evidence: r.get("evidence"),
            source: r.get("source"),
            created_by: r.get("created_by"),
            created_by_name: r.get("created_by_name"),
            created_at: r.get("created_at"),
        })
        .collect())
}

/// Returns the ID of an existing equivalent rule in the same company, if any.
pub async fn find_equivalent(tx: &mut Tx, def: &RuleDefinition) -> anyhow::Result<Option<Uuid>> {
    let sql = format!(
        "{RULE_SELECT}
         WHERE LOWER(r.description_pattern) = LOWER($1)
           AND r.rule_action = $2
           AND r.category_account_id IS NOT DISTINCT FROM $3
           AND r.feed_account_id IS NOT DISTINCT FROM $4
           AND r.contact_id IS NOT DISTINCT FROM $5
           AND r.amount_match = $6
           AND r.amount_value_cents IS NOT DISTINCT FROM $7
           AND r.amount_max_cents IS NOT DISTINCT FROM $8
         ORDER BY r.created_at ASC, r.id ASC"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(&def.description_pattern)
        .bind(def.rule_action.as_str())
        .bind(def.category_account_id)
        .bind(def.feed_account_id)
        .bind(def.contact_id)
        .bind(def.amount_match.as_str())
        .bind(def.amount_value_cents.map(|c| c.0))
        .bind(def.amount_max_cents.map(|c| c.0))
        .fetch_all(&mut **tx)
        .await?;
    let mut candidates: Vec<CategorizationRuleRow> = rows.iter().map(rule_from_row).collect::<anyhow::Result<_>>()?;
    attach_segments(tx, &mut candidates).await?;
    Ok(candidates
        .into_iter()
        .find(|c| is_equivalent_definition(&c.to_definition(), def))
        .map(|c| c.id))
}

/// Counts all pending imported transactions matching `def` and returns up to
/// `limit` newest matching pending rows (`posted_on DESC, created_at DESC, id DESC`).
pub async fn preview_matches(
    tx: &mut Tx,
    def: &RuleDefinition,
    limit: i64,
) -> anyhow::Result<(i64, Vec<MatchingTransactionPreview>)> {
    let like_pat = like_substring_pattern(&def.description_pattern.to_lowercase());
    let amount_match = def.amount_match.as_str();
    let amount_val = def.amount_value_cents.map(|c| c.0);
    let amount_max = def.amount_max_cents.map(|c| c.0);

    let count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*)::bigint
         FROM imported_transactions t
         WHERE t.status = 'pending'
           AND t.description IS NOT NULL
           AND LOWER(t.description) LIKE $1 ESCAPE '\\'
           AND ($2::uuid IS NULL OR t.feed_account_id = $2)
           AND (
               $3 = 'any'
               OR ($3 = 'equals' AND ABS(t.amount_cents) = $4)
               OR (
                   $3 = 'between'
                   AND ($4::bigint IS NULL OR ABS(t.amount_cents) >= $4)
                   AND ($5::bigint IS NULL OR ABS(t.amount_cents) <= $5)
               )
           )",
    )
    .bind(&like_pat)
    .bind(def.feed_account_id)
    .bind(amount_match)
    .bind(amount_val)
    .bind(amount_max)
    .fetch_one(&mut **tx)
    .await?;

    let rows = sqlx::query(
        "SELECT t.id,
                t.posted_on,
                t.description,
                t.amount_cents,
                t.feed_account_id,
                fa.name AS feed_account_name
         FROM imported_transactions t
         JOIN feed_accounts fa ON fa.id = t.feed_account_id
         WHERE t.status = 'pending'
           AND t.description IS NOT NULL
           AND LOWER(t.description) LIKE $1 ESCAPE '\\'
           AND ($2::uuid IS NULL OR t.feed_account_id = $2)
           AND (
               $3 = 'any'
               OR ($3 = 'equals' AND ABS(t.amount_cents) = $4)
               OR (
                   $3 = 'between'
                   AND ($4::bigint IS NULL OR ABS(t.amount_cents) >= $4)
                   AND ($5::bigint IS NULL OR ABS(t.amount_cents) <= $5)
               )
           )
         ORDER BY t.posted_on DESC, t.created_at DESC, t.id DESC
         LIMIT $6",
    )
    .bind(&like_pat)
    .bind(def.feed_account_id)
    .bind(amount_match)
    .bind(amount_val)
    .bind(amount_max)
    .bind(limit)
    .fetch_all(&mut **tx)
    .await?;

    let transactions = rows
        .into_iter()
        .map(|r| MatchingTransactionPreview {
            id: r.get("id"),
            posted_on: r.get("posted_on"),
            description: r.get("description"),
            amount_cents: Cents(r.get("amount_cents")),
            feed_account_id: r.get("feed_account_id"),
            feed_account_name: r.get("feed_account_name"),
        })
        .collect();

    Ok((count, transactions))
}

/// Returns IDs of matching pending imported transactions ordered oldest-first
/// (`posted_on ASC, created_at ASC, id ASC`), respecting optional `exclude_ids`
/// and `only_ids`.
pub async fn matching_pending_ids_oldest_first(
    tx: &mut Tx,
    def: &RuleDefinition,
    exclude_ids: Option<&[Uuid]>,
    only_ids: Option<&[Uuid]>,
) -> anyhow::Result<Vec<Uuid>> {
    let like_pat = like_substring_pattern(&def.description_pattern.to_lowercase());
    let amount_match = def.amount_match.as_str();
    let amount_val = def.amount_value_cents.map(|c| c.0);
    let amount_max = def.amount_max_cents.map(|c| c.0);

    let exclude_slice: Option<&[Uuid]> = exclude_ids.filter(|s| !s.is_empty());

    let ids: Vec<Uuid> = sqlx::query_scalar(
        "SELECT t.id
         FROM imported_transactions t
         WHERE t.status = 'pending'
           AND t.description IS NOT NULL
           AND LOWER(t.description) LIKE $1 ESCAPE '\\'
           AND ($2::uuid IS NULL OR t.feed_account_id = $2)
           AND (
               $3 = 'any'
               OR ($3 = 'equals' AND ABS(t.amount_cents) = $4)
               OR (
                   $3 = 'between'
                   AND ($4::bigint IS NULL OR ABS(t.amount_cents) >= $4)
                   AND ($5::bigint IS NULL OR ABS(t.amount_cents) <= $5)
               )
           )
           AND ($6::uuid[] IS NULL OR NOT (t.id = ANY($6)))
           AND ($7::uuid[] IS NULL OR t.id = ANY($7))
         ORDER BY t.posted_on ASC, t.created_at ASC, t.id ASC",
    )
    .bind(&like_pat)
    .bind(def.feed_account_id)
    .bind(amount_match)
    .bind(amount_val)
    .bind(amount_max)
    .bind(exclude_slice)
    .bind(only_ids)
    .fetch_all(&mut **tx)
    .await?;

    Ok(ids)
}

/// Input for idempotent Rails import of one `categorization_rules` row.
pub struct ImportRuleRow<'a> {
    pub name: &'a str,
    pub description_pattern: &'a str,
    pub rule_action: RuleAction,
    pub amount_match: AmountMatch,
    pub amount_value_cents: Option<Cents>,
    pub amount_max_cents: Option<Cents>,
    pub category_account_id: Option<Uuid>,
    pub feed_account_id: Option<Uuid>,
    pub contact_id: Option<Uuid>,
    pub active: bool,
    pub auto_apply: bool,
    pub applied_count: i32,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Idempotently upserts one `categorization_rules` row on a raw connection
/// (allowing savepoints per row in `visibooks-import-rails`).
pub async fn upsert_rule_for_import_on_conn(
    conn: &mut PgConnection,
    company_id: Uuid,
    existing_id: Option<Uuid>,
    imp: &ImportRuleRow<'_>,
) -> anyhow::Result<(Uuid, UpsertOutcome)> {
    let amount_val = imp.amount_value_cents.map(|c| c.0);
    let amount_max = imp.amount_max_cents.map(|c| c.0);

    if let Some(id) = existing_id
        && let Some(ex) = sqlx::query(
            "SELECT name, description_pattern, rule_action, amount_match,
                    amount_value_cents, amount_max_cents, category_account_id,
                    feed_account_id, contact_id, active, auto_apply, applied_count
             FROM categorization_rules
             WHERE id = $1",
        )
        .bind(id)
        .fetch_optional(&mut *conn)
        .await?
    {
        let same = ex.get::<String, _>("name") == imp.name
            && ex.get::<String, _>("description_pattern") == imp.description_pattern
            && ex.get::<String, _>("rule_action") == imp.rule_action.as_str()
            && ex.get::<String, _>("amount_match") == imp.amount_match.as_str()
            && ex.get::<Option<i64>, _>("amount_value_cents") == amount_val
            && ex.get::<Option<i64>, _>("amount_max_cents") == amount_max
            && ex.get::<Option<Uuid>, _>("category_account_id") == imp.category_account_id
            && ex.get::<Option<Uuid>, _>("feed_account_id") == imp.feed_account_id
            && ex.get::<Option<Uuid>, _>("contact_id") == imp.contact_id
            && ex.get::<bool, _>("active") == imp.active
            && ex.get::<bool, _>("auto_apply") == imp.auto_apply
            && ex.get::<i32, _>("applied_count") == imp.applied_count;

        if same {
            return Ok((id, UpsertOutcome::Unchanged));
        }

        sqlx::query(
            "UPDATE categorization_rules
             SET name = $2,
                 description_pattern = $3,
                 rule_action = $4,
                 amount_match = $5,
                 amount_value_cents = $6,
                 amount_max_cents = $7,
                 category_account_id = $8,
                 feed_account_id = $9,
                 contact_id = $10,
                 active = $11,
                 auto_apply = $12,
                 applied_count = $13,
                 updated_at = $14
             WHERE id = $1",
        )
        .bind(id)
        .bind(imp.name)
        .bind(imp.description_pattern)
        .bind(imp.rule_action.as_str())
        .bind(imp.amount_match.as_str())
        .bind(amount_val)
        .bind(amount_max)
        .bind(imp.category_account_id)
        .bind(imp.feed_account_id)
        .bind(imp.contact_id)
        .bind(imp.active)
        .bind(imp.auto_apply)
        .bind(imp.applied_count)
        .bind(imp.updated_at)
        .execute(&mut *conn)
        .await?;

        return Ok((id, UpsertOutcome::Updated));
    }

    let id = existing_id.unwrap_or_else(new_id);
    sqlx::query(
        "INSERT INTO categorization_rules (
             id, company_id, name, description_pattern, rule_action,
             amount_match, amount_value_cents, amount_max_cents,
             category_account_id, feed_account_id, contact_id,
             active, auto_apply, applied_count, created_at, updated_at
         ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16)",
    )
    .bind(id)
    .bind(company_id)
    .bind(imp.name)
    .bind(imp.description_pattern)
    .bind(imp.rule_action.as_str())
    .bind(imp.amount_match.as_str())
    .bind(amount_val)
    .bind(amount_max)
    .bind(imp.category_account_id)
    .bind(imp.feed_account_id)
    .bind(imp.contact_id)
    .bind(imp.active)
    .bind(imp.auto_apply)
    .bind(imp.applied_count)
    .bind(imp.created_at)
    .bind(imp.updated_at)
    .execute(&mut *conn)
    .await?;

    Ok((id, UpsertOutcome::Inserted))
}

/// Lists active categorization rules that have a linked contact, ordered
/// deterministically (`applied_count DESC, created_at ASC, id ASC`), for
/// `bank_transaction.suggest` Layer 2.
pub async fn list_active_with_contact(tx: &mut Tx) -> anyhow::Result<Vec<CategorizationRuleRow>> {
    let sql = format!(
        "{RULE_SELECT}
         WHERE r.active = true
           AND r.contact_id IS NOT NULL
           AND ct.id IS NOT NULL
         ORDER BY r.applied_count DESC, r.created_at ASC, r.id ASC"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql)).fetch_all(&mut **tx).await?;
    let mut out: Vec<CategorizationRuleRow> = rows.iter().map(rule_from_row).collect::<anyhow::Result<_>>()?;
    attach_segments(tx, &mut out).await?;
    Ok(out)
}

/// Counts all bank rows in the company (across all statuses: pending,
/// categorized, matched, ignored) that `def` would have matched using the
/// rule's own pure matcher [`matches_transaction`], and returns up to
/// `sample_limit` newest matching rows (`posted_on DESC, created_at DESC, id DESC`).
pub async fn preview_historical_matches(
    tx: &mut Tx,
    def: &RuleDefinition,
    sample_limit: usize,
) -> anyhow::Result<(i64, Vec<HistoricalMatchPreview>)> {
    let like_pat = like_substring_pattern(&def.description_pattern.to_lowercase());
    let rows = sqlx::query(
        "SELECT t.id,
                t.posted_on,
                t.description,
                t.amount_cents,
                t.status,
                t.feed_account_id,
                fa.name AS feed_account_name
         FROM imported_transactions t
         JOIN feed_accounts fa ON fa.id = t.feed_account_id
         WHERE t.description IS NOT NULL
           AND LOWER(t.description) LIKE $1 ESCAPE '\\'
           AND ($2::uuid IS NULL OR t.feed_account_id = $2)
         ORDER BY t.posted_on DESC, t.created_at DESC, t.id DESC",
    )
    .bind(&like_pat)
    .bind(def.feed_account_id)
    .fetch_all(&mut **tx)
    .await?;

    let mut count: i64 = 0;
    let mut sample: Vec<HistoricalMatchPreview> = Vec::with_capacity(sample_limit);
    for r in rows {
        let description: Option<String> = r.get("description");
        let feed_account_id: Uuid = r.get("feed_account_id");
        let amount_cents = Cents(r.get("amount_cents"));
        let candidate = MatchCandidate {
            description: description.as_deref(),
            feed_account_id,
            amount_cents,
        };
        if !matches_transaction(def, candidate) {
            continue;
        }
        count += 1;
        if sample.len() < sample_limit {
            let raw_status: &str = r.get("status");
            let status = TransactionStatus::parse(raw_status)
                .ok_or_else(|| anyhow::anyhow!("invalid imported_transactions.status in db: {raw_status}"))?;
            sample.push(HistoricalMatchPreview {
                id: r.get("id"),
                posted_on: r.get("posted_on"),
                description,
                amount_cents,
                status,
                feed_account_id,
                feed_account_name: r.get("feed_account_name"),
            });
        }
    }

    Ok((count, sample))
}
