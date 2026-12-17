//! Importers for legacy Rails `books_categorization_rules` and
//! `books_rule_versions` (`rule_type = 'Books::CategorizationRule'`).
//!
//! Preserves Rails `definition_sha256` digests exactly as recorded while
//! remapping entity IDs (`category_account_id`, `feed_account_id`, `contact_id`)
//! through `import_id_map`.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::{Acquire, PgConnection, Row};
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::rule::{AmountMatch, RAILS_RULE_TYPE_CATEGORIZATION, RuleAction};
use visibooks_store::import::UpsertOutcome;
use visibooks_store::new_id;
use visibooks_store::rules::{self, ImportRuleRow};

use super::accounts::RAILS_TABLE_ACCOUNTS;
use super::connections::RAILS_TABLE_FEED_ACCOUNTS;
use super::contacts::RAILS_TABLE_CONTACTS;
use super::people::RAILS_TABLE_USERS;
use super::recurring::RAILS_TABLE_RULE_VERSIONS;
use super::{BoxFuture, TableImporter};
use crate::ImportContext;
use crate::report::TableOutcome;

pub const RAILS_TABLE_CATEGORIZATION_RULES: &str = "books_categorization_rules";
pub const RAILS_TABLE_CATEGORIZATION_RULE_VERSIONS_REPORT: &str = "books_rule_versions:categorization_rules";

const RAILS_ACTION_CATEGORIZE: i32 = 0;
const RAILS_ACTION_IGNORE: i32 = 1;
const RAILS_ACTION_ASSIGN: i32 = 2;

const RAILS_AMOUNT_MATCH_ANY: i32 = 0;
const RAILS_AMOUNT_MATCH_EQUALS: i32 = 1;
const RAILS_AMOUNT_MATCH_BETWEEN: i32 = 2;

fn normalize_sha256(raw: &str) -> Option<String> {
    let trimmed = raw.trim().to_ascii_lowercase();
    if trimmed.len() == 64 && trimmed.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        Some(trimmed)
    } else {
        None
    }
}

fn remap_rule_snapshot_ids(
    mut snapshot: Value,
    account_map: &HashMap<i64, Uuid>,
    feed_account_map: &HashMap<i64, Uuid>,
    contact_map: &HashMap<i64, Uuid>,
) -> Value {
    if let Some(obj) = snapshot.as_object_mut() {
        if let Some(rails_aid) = obj.get("category_account_id").and_then(Value::as_i64)
            && let Some(mapped) = account_map.get(&rails_aid)
        {
            obj.insert("category_account_id".into(), Value::String(mapped.to_string()));
        }
        if let Some(rails_fid) = obj.get("feed_account_id").and_then(Value::as_i64)
            && let Some(mapped) = feed_account_map.get(&rails_fid)
        {
            obj.insert("feed_account_id".into(), Value::String(mapped.to_string()));
        }
        if let Some(rails_cid) = obj.get("contact_id").and_then(Value::as_i64)
            && let Some(mapped) = contact_map.get(&rails_cid)
        {
            obj.insert("contact_id".into(), Value::String(mapped.to_string()));
        }
    }
    snapshot
}

async fn record_id_on_conn(
    conn: &mut PgConnection,
    company_id: Uuid,
    rails_table: &str,
    rails_id: i64,
    mapped_id: Uuid,
    at: DateTime<Utc>,
) -> anyhow::Result<()> {
    sqlx::query(
        "INSERT INTO import_id_map (company_id, rails_table, rails_id, new_id, imported_at)
         VALUES ($1, $2, $3, $4, $5)
         ON CONFLICT (company_id, rails_table, rails_id) DO NOTHING",
    )
    .bind(company_id)
    .bind(rails_table)
    .bind(rails_id)
    .bind(mapped_id)
    .bind(at)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Imports Rails `books_categorization_rules` rows for one company.
pub struct CategorizationRulesImporter;

impl TableImporter for CategorizationRulesImporter {
    fn table_name(&self) -> &'static str {
        RAILS_TABLE_CATEGORIZATION_RULES
    }

    fn import<'a>(&'a self, cx: &'a mut ImportContext) -> BoxFuture<'a, anyhow::Result<TableOutcome>> {
        Box::pin(async move {
            let mut outcome = TableOutcome::new(RAILS_TABLE_CATEGORIZATION_RULES);

            if !cx.rails_table_exists(RAILS_TABLE_CATEGORIZATION_RULES).await? {
                return Ok(outcome);
            }

            let rows = sqlx::query(
                "SELECT id, name, description_pattern, action, amount_match,
                        amount_value_minor, amount_max_minor,
                        category_account_id, feed_account_id, contact_id,
                        active, auto_apply, applied_count,
                        created_at::timestamptz AS created_at,
                        updated_at::timestamptz AS updated_at
                 FROM books_categorization_rules
                 WHERE owner_type = $1
                   AND owner_id = $2
                 ORDER BY created_at ASC, id ASC",
            )
            .bind(cx.rails_owner_type)
            .bind(cx.rails_company_id)
            .fetch_all(&mut *cx.rails_tx)
            .await?;

            if rows.is_empty() {
                return Ok(outcome);
            }

            let account_map = cx.load_id_map(RAILS_TABLE_ACCOUNTS).await?;
            let feed_account_map = cx.load_id_map(RAILS_TABLE_FEED_ACCOUNTS).await?;
            let contact_map = cx.load_id_map(RAILS_TABLE_CONTACTS).await?;
            let mut rule_map = cx.load_id_map(RAILS_TABLE_CATEGORIZATION_RULES).await?;

            for row in &rows {
                let rails_id: i64 = row.get("id");
                let raw_name: String = row.get("name");
                let raw_pattern: String = row.get("description_pattern");
                let raw_action: i32 = row.get("action");
                let raw_amount_match: i32 = row.get("amount_match");
                let raw_amount_val: Option<i64> = row.get("amount_value_minor");
                let raw_amount_max: Option<i64> = row.get("amount_max_minor");
                let rails_category_account_id: Option<i64> = row.get("category_account_id");
                let rails_feed_account_id: Option<i64> = row.get("feed_account_id");
                let rails_contact_id: Option<i64> = row.get("contact_id");
                let active: bool = row.get("active");
                let auto_apply: bool = row.get("auto_apply");
                let raw_applied_count: i32 = row.get("applied_count");
                let created_at: DateTime<Utc> = row.get("created_at");
                let updated_at: DateTime<Utc> = row.get("updated_at");

                let name = raw_name.trim();
                if name.is_empty() {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "blank_name",
                        format!("Rails categorization_rule {rails_id} has a blank name; skipped"),
                    );
                    continue;
                }

                let description_pattern = raw_pattern.trim();
                if description_pattern.is_empty() {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "blank_pattern",
                        format!("Rails categorization_rule {rails_id} has a blank description_pattern; skipped"),
                    );
                    continue;
                }

                let rule_action = match raw_action {
                    RAILS_ACTION_CATEGORIZE => RuleAction::Categorize,
                    RAILS_ACTION_IGNORE => RuleAction::Ignore,
                    RAILS_ACTION_ASSIGN => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "unsupported_assign_action",
                            format!(
                                "Rails categorization_rule {rails_id} has action=assign (personal ledger only); skipped"
                            ),
                        );
                        continue;
                    }
                    other => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "unknown_action",
                            format!("Rails categorization_rule {rails_id} has unknown action enum {other}; skipped"),
                        );
                        continue;
                    }
                };

                let amount_match = match raw_amount_match {
                    RAILS_AMOUNT_MATCH_ANY => AmountMatch::Any,
                    RAILS_AMOUNT_MATCH_EQUALS => AmountMatch::Equals,
                    RAILS_AMOUNT_MATCH_BETWEEN => AmountMatch::Between,
                    other => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "unknown_amount_match",
                            format!(
                                "Rails categorization_rule {rails_id} has unknown amount_match enum {other}; skipped"
                            ),
                        );
                        continue;
                    }
                };

                let (amount_value_cents, amount_max_cents) = match amount_match {
                    AmountMatch::Any => {
                        if raw_amount_val.is_some() || raw_amount_max.is_some() {
                            outcome.flag(
                                rails_id,
                                "cleared_unused_amount_bounds",
                                format!(
                                    "Rails categorization_rule {rails_id} has amount_match=any with non-null bounds; cleared"
                                ),
                            );
                        }
                        (None, None)
                    }
                    AmountMatch::Equals => {
                        let Some(v) = raw_amount_val.filter(|&v| v >= 0) else {
                            outcome.record_skipped();
                            outcome.flag(
                                rails_id,
                                "invalid_amount_bounds",
                                format!(
                                    "Rails categorization_rule {rails_id} (equals) has invalid amount_value_minor={raw_amount_val:?}; skipped"
                                ),
                            );
                            continue;
                        };
                        if raw_amount_max.is_some() {
                            outcome.flag(
                                rails_id,
                                "cleared_unused_amount_max",
                                format!(
                                    "Rails categorization_rule {rails_id} (equals) had amount_max_minor set; cleared"
                                ),
                            );
                        }
                        (Some(Cents(v)), None)
                    }
                    AmountMatch::Between => {
                        let invalid = (raw_amount_val.is_none() && raw_amount_max.is_none())
                            || raw_amount_val.is_some_and(|v| v < 0)
                            || raw_amount_max.is_some_and(|v| v < 0)
                            || match (raw_amount_val, raw_amount_max) {
                                (Some(a), Some(b)) => a > b,
                                _ => false,
                            };
                        if invalid {
                            outcome.record_skipped();
                            outcome.flag(
                                rails_id,
                                "invalid_amount_bounds",
                                format!(
                                    "Rails categorization_rule {rails_id} (between) has invalid bounds ({raw_amount_val:?}..={raw_amount_max:?}); skipped"
                                ),
                            );
                            continue;
                        }
                        (raw_amount_val.map(Cents), raw_amount_max.map(Cents))
                    }
                };

                let category_account_id = match rule_action {
                    RuleAction::Categorize => {
                        match rails_category_account_id.and_then(|id| account_map.get(&id).copied()) {
                            Some(aid) => Some(aid),
                            None => {
                                outcome.record_skipped();
                                outcome.flag(
                                rails_id,
                                "missing_category_account",
                                format!(
                                    "Rails categorization_rule {rails_id} references unmapped or missing category_account_id={rails_category_account_id:?}; skipped"
                                ),
                            );
                                continue;
                            }
                        }
                    }
                    RuleAction::Ignore => {
                        if rails_category_account_id.is_some() {
                            outcome.flag(
                                rails_id,
                                "cleared_ignore_category_account",
                                format!(
                                    "Rails ignore categorization_rule {rails_id} had category_account_id={rails_category_account_id:?}; cleared"
                                ),
                            );
                        }
                        None
                    }
                };

                let feed_account_id = match rails_feed_account_id {
                    Some(fid) => match feed_account_map.get(&fid).copied() {
                        Some(mapped) => Some(mapped),
                        None => {
                            outcome.record_skipped();
                            outcome.flag(
                                rails_id,
                                "missing_feed_account",
                                format!(
                                    "Rails categorization_rule {rails_id} references unmapped feed_account_id={fid}; skipped"
                                ),
                            );
                            continue;
                        }
                    },
                    None => None,
                };

                let contact_id = match rails_contact_id {
                    Some(cid) => match contact_map.get(&cid).copied() {
                        Some(mapped) => Some(mapped),
                        None => {
                            outcome.flag(
                                rails_id,
                                "missing_contact",
                                format!(
                                    "Rails categorization_rule {rails_id} references unmapped contact_id={cid}; contact_id set to null"
                                ),
                            );
                            None
                        }
                    },
                    None => None,
                };

                let applied_count = if raw_applied_count < 0 {
                    outcome.flag(
                        rails_id,
                        "negative_applied_count",
                        format!(
                            "Rails categorization_rule {rails_id} had negative applied_count={raw_applied_count}; clamped to 0"
                        ),
                    );
                    0
                } else {
                    raw_applied_count
                };

                let existing_id = rule_map.get(&rails_id).copied();
                let imp = ImportRuleRow {
                    name,
                    description_pattern,
                    rule_action,
                    amount_match,
                    amount_value_cents,
                    amount_max_cents,
                    category_account_id,
                    feed_account_id,
                    contact_id,
                    active,
                    auto_apply,
                    applied_count,
                    created_at,
                    updated_at,
                };

                let mut sp = cx.target_tx.begin().await?;
                let res: anyhow::Result<(Uuid, UpsertOutcome)> = async {
                    let (id, upsert) =
                        rules::upsert_rule_for_import_on_conn(&mut sp, cx.company_id, existing_id, &imp).await?;
                    record_id_on_conn(
                        &mut sp,
                        cx.company_id,
                        RAILS_TABLE_CATEGORIZATION_RULES,
                        rails_id,
                        id,
                        cx.now,
                    )
                    .await?;
                    Ok((id, upsert))
                }
                .await;

                match res {
                    Ok((id, upsert)) => {
                        sp.commit().await?;
                        rule_map.insert(rails_id, id);
                        outcome.record_upsert(upsert);
                    }
                    Err(e) => {
                        sp.rollback().await?;
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "insert_failed",
                            format!("failed to import Rails categorization_rule {rails_id}: {e}"),
                        );
                    }
                }
            }

            Ok(outcome)
        })
    }
}

/// Imports immutable `books_rule_versions` rows for `Books::CategorizationRule`
/// while preserving Rails `definition_sha256` digests exactly as recorded.
pub struct CategorizationRuleVersionsImporter;

impl TableImporter for CategorizationRuleVersionsImporter {
    fn table_name(&self) -> &'static str {
        RAILS_TABLE_CATEGORIZATION_RULE_VERSIONS_REPORT
    }

    fn import<'a>(&'a self, cx: &'a mut ImportContext) -> BoxFuture<'a, anyhow::Result<TableOutcome>> {
        Box::pin(async move {
            let mut outcome = TableOutcome::new(RAILS_TABLE_CATEGORIZATION_RULE_VERSIONS_REPORT);

            if !cx.rails_table_exists(RAILS_TABLE_RULE_VERSIONS).await? {
                return Ok(outcome);
            }

            let rows = sqlx::query(
                "SELECT id, rule_id, version_number, definition_sha256, snapshot, evidence,
                        source, created_by_user_id,
                        created_at::timestamptz AS created_at
                 FROM books_rule_versions
                 WHERE owner_type = $1
                   AND owner_id = $2
                   AND rule_type = $3
                 ORDER BY rule_id ASC, version_number ASC, id ASC",
            )
            .bind(cx.rails_owner_type)
            .bind(cx.rails_company_id)
            .bind(RAILS_RULE_TYPE_CATEGORIZATION)
            .fetch_all(&mut *cx.rails_tx)
            .await?;

            if rows.is_empty() {
                return Ok(outcome);
            }

            let user_map = cx.load_id_map(RAILS_TABLE_USERS).await?;
            let account_map = cx.load_id_map(RAILS_TABLE_ACCOUNTS).await?;
            let feed_account_map = cx.load_id_map(RAILS_TABLE_FEED_ACCOUNTS).await?;
            let contact_map = cx.load_id_map(RAILS_TABLE_CONTACTS).await?;
            let rule_map = cx.load_id_map(RAILS_TABLE_CATEGORIZATION_RULES).await?;
            let mut version_map = cx.load_id_map(RAILS_TABLE_RULE_VERSIONS).await?;

            // Track highest version_number per rule_id to set current_rule_version_id.
            let mut latest_by_rule: HashMap<Uuid, (i32, Uuid)> = HashMap::new();

            for row in &rows {
                let rails_id: i64 = row.get("id");
                let rails_rule_id: i64 = row.get("rule_id");
                let version_number: i32 = row.get("version_number");
                let raw_sha: String = row.get("definition_sha256");
                let raw_snapshot: Value = row.get("snapshot");
                let evidence: Value = row.get("evidence");
                let raw_source: String = row.get("source");
                let rails_created_by: Option<i64> = row.get("created_by_user_id");
                let created_at: DateTime<Utc> = row.get("created_at");

                let Some(rule_id) = rule_map.get(&rails_rule_id).copied() else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "missing_categorization_rule",
                        format!(
                            "Rails rule_version {rails_id} references unmapped categorization rule rule_id={rails_rule_id}; skipped"
                        ),
                    );
                    continue;
                };

                if version_number < 1 {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "invalid_version_number",
                        format!("Rails rule_version {rails_id} has invalid version_number {version_number}; skipped"),
                    );
                    continue;
                }

                // Keep Rails definition_sha256 exactly as recorded (normalized lowercase hex).
                let Some(definition_sha256) = normalize_sha256(&raw_sha) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "invalid_definition_sha256",
                        format!("Rails rule_version {rails_id} has invalid definition_sha256 {raw_sha:?}; skipped"),
                    );
                    continue;
                };

                let source = raw_source.trim();
                let source = if source.is_empty() {
                    outcome.flag(
                        rails_id,
                        "blank_source",
                        format!("Rails rule_version {rails_id} had blank source; defaulted to 'rails_import'"),
                    );
                    "rails_import"
                } else {
                    source
                };

                let created_by = match rails_created_by {
                    Some(uid) => match user_map.get(&uid).copied() {
                        Some(pid) => Some(pid),
                        None => {
                            outcome.flag(
                                rails_id,
                                "missing_created_by",
                                format!(
                                    "Rails rule_version {rails_id} references created_by_user_id={uid} \
                                     which was not found in imported users; created_by set to null"
                                ),
                            );
                            None
                        }
                    },
                    None => None,
                };

                let snapshot = remap_rule_snapshot_ids(raw_snapshot, &account_map, &feed_account_map, &contact_map);
                let version_uuid = version_map.get(&rails_id).copied().unwrap_or_else(new_id);

                let mut sp = cx.target_tx.begin().await?;
                let existing = sqlx::query(
                    "SELECT rule_id, version_number, definition_sha256, snapshot, evidence, source, created_by
                     FROM rule_versions
                     WHERE id = $1",
                )
                .bind(version_uuid)
                .fetch_optional(&mut *sp)
                .await?;

                if let Some(ex) = existing {
                    let cur_rule: Uuid = ex.get("rule_id");
                    let cur_num: i32 = ex.get("version_number");
                    let cur_sha: String = ex.get("definition_sha256");
                    let cur_snap: Value = ex.get("snapshot");
                    let cur_ev: Value = ex.get("evidence");
                    let cur_src: String = ex.get("source");
                    let cur_by: Option<Uuid> = ex.get("created_by");

                    if cur_rule != rule_id
                        || cur_num != version_number
                        || cur_sha != definition_sha256
                        || cur_snap != snapshot
                        || cur_ev != evidence
                        || cur_src != source
                        || cur_by != created_by
                    {
                        outcome.flag(
                            rails_id,
                            "version_diverged",
                            format!(
                                "Rails rule_version {rails_id} differs from already-imported version {version_uuid}; \
                                 immutability preserved"
                            ),
                        );
                    }
                    sp.commit().await?;
                    version_map.insert(rails_id, version_uuid);
                    latest_by_rule
                        .entry(rule_id)
                        .and_modify(|e| {
                            if cur_num >= e.0 {
                                *e = (cur_num, version_uuid);
                            }
                        })
                        .or_insert((cur_num, version_uuid));
                    outcome.record_upsert(UpsertOutcome::Unchanged);
                    continue;
                }

                let inserted: anyhow::Result<()> = async {
                    sqlx::query(
                        "INSERT INTO rule_versions (
                             id, company_id, rule_id, version_number,
                             definition_sha256, snapshot, evidence, source, created_by, created_at
                         ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)",
                    )
                    .bind(version_uuid)
                    .bind(cx.company_id)
                    .bind(rule_id)
                    .bind(version_number)
                    .bind(&definition_sha256)
                    .bind(&snapshot)
                    .bind(&evidence)
                    .bind(source)
                    .bind(created_by)
                    .bind(created_at)
                    .execute(&mut *sp)
                    .await?;

                    record_id_on_conn(
                        &mut sp,
                        cx.company_id,
                        RAILS_TABLE_RULE_VERSIONS,
                        rails_id,
                        version_uuid,
                        cx.now,
                    )
                    .await?;
                    Ok(())
                }
                .await;

                match inserted {
                    Ok(()) => {
                        sp.commit().await?;
                        version_map.insert(rails_id, version_uuid);
                        latest_by_rule
                            .entry(rule_id)
                            .and_modify(|e| {
                                if version_number >= e.0 {
                                    *e = (version_number, version_uuid);
                                }
                            })
                            .or_insert((version_number, version_uuid));
                        outcome.record_upsert(UpsertOutcome::Inserted);
                    }
                    Err(e) => {
                        sp.rollback().await?;
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "insert_failed",
                            format!("failed to insert Rails rule_version {rails_id}: {e}"),
                        );
                    }
                }
            }

            // Ensure each imported rule's current_rule_version_id points to its latest imported version.
            for (rule_id, (_, latest_vid)) in latest_by_rule {
                sqlx::query(
                    "UPDATE categorization_rules
                     SET current_rule_version_id = $2
                     WHERE id = $1
                       AND current_rule_version_id IS DISTINCT FROM $2",
                )
                .bind(rule_id)
                .bind(latest_vid)
                .execute(&mut *cx.target_tx)
                .await?;
            }

            Ok(outcome)
        })
    }
}
