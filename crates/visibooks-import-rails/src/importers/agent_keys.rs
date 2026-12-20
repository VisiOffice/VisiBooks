//! Imports Rails `api_keys` and `api_key_entity_grants` into VisiBooks
//! `agent_keys` — one per-company key for every `(api_key, team)` pair that
//! reaches the company (either through an `api_key_entity_grants` row or via
//! `books_owner_type = 'Team' AND books_owner_id = team.id`).
//!
//! Because Rails only stores the SHA-256 digest of the legacy `vk_*` secret,
//! the raw key cannot be recovered or carried over:
//! - Every imported key receives a deterministic non-authenticatable hash
//!   scoped to `(company_id, rails_api_key_id)` so portfolio keys spanning
//!   multiple companies never collide on `key_hash` and no Bearer token can
//!   ever authenticate against an imported row.
//! - Keys that were not already revoked in Rails are imported revoked
//!   (`revoked_at = cx.now`, preserved across idempotent reruns) and flagged in
//!   the import report as `reissue_needed` ("re-issue needed").
//! - Keys that were already revoked in Rails keep their original `revoked_at`
//!   so historical references such as `agent_proposals.proposed_by` remain
//!   intact without triggering a re-issue warning.
//!
//! Rails scope mapping (importer only; VisiBooks uses command permissions
//! `read`, `prepare`, `post`, never `control` or `admin`):
//! - Agent-scoped keys (carrying any `agent:*` scope, per Rails
//!   `ApiKey#agent_scoped?`):
//!   - `agent:read` -> `read`
//!   - `agent:context`, `agent:categorize`, `agent:import`, `agent:allocate`,
//!     `agent:configure` -> `prepare`
//!   - `agent:journal` -> `prepare`, `post`
//!   - `agent:settle` -> `post`
//!   - `admin` -> `read`, `prepare`, `post` (flagged `admin_scope_downgraded`)
//!   - legacy `read`/`write`/`publish`/`reports` alongside `agent:*` are
//!     ignored (matching Rails `ApiKey#allows_agent?`)
//! - Legacy-scoped keys (no `agent:*` scopes):
//!   - `read`, `reports` -> `read`
//!   - `write`, `publish` -> `prepare` (conservative; flagged
//!     `legacy_write_scope_narrowed`)
//!   - `admin` -> `read`, `prepare`, `post` (flagged `admin_scope_downgraded`)
//! - Unknown scopes are ignored and flagged `unknown_scope`.

use chrono::{DateTime, Utc};
use serde_json::Value;
use sha2::{Digest, Sha256};
use sqlx::{Acquire, Row};
use uuid::Uuid;
use visibooks_domain::permissions::Permission;
use visibooks_store::import::{self, UpsertOutcome};
use visibooks_store::new_id;

use crate::ImportContext;
use crate::importers::people::RAILS_TABLE_USERS;
use crate::importers::{BoxFuture, TableImporter};
use crate::report::TableOutcome;

pub const RAILS_TABLE_API_KEYS: &str = "api_keys";
const RAILS_TABLE_ENTITY_GRANTS: &str = "api_key_entity_grants";
const MAX_KEY_NAME_LEN: usize = 120;

pub struct AgentKeysImporter;

#[derive(Debug, PartialEq, Eq)]
pub struct TranslatedScopes {
    pub scopes: Vec<Permission>,
    pub flags: Vec<(&'static str, String)>,
}

/// Maps Rails `api_keys.scopes` to VisiBooks agent permissions (`read`,
/// `prepare`, `post`) in canonical order, returning flags for narrowed,
/// unknown, or empty scopes.
pub fn translate_rails_scopes(raw: &[String]) -> TranslatedScopes {
    let agent_scoped = raw.iter().any(|s| s.trim().starts_with("agent:"));
    let mut read = false;
    let mut prepare = false;
    let mut post = false;
    let mut admin_downgraded = false;
    let mut legacy_write_narrowed = false;
    let mut unknown = Vec::new();

    for entry in raw {
        let scope = entry.trim();
        if scope.is_empty() {
            continue;
        }
        if agent_scoped {
            match scope {
                "agent:read" => read = true,
                "agent:context" | "agent:categorize" | "agent:import" | "agent:allocate" | "agent:configure" => {
                    prepare = true;
                }
                "agent:journal" => {
                    prepare = true;
                    post = true;
                }
                "agent:settle" => post = true,
                "admin" => {
                    read = true;
                    prepare = true;
                    post = true;
                    admin_downgraded = true;
                }
                // In Rails, once a key carries any `agent:*` scope, legacy
                // non-admin scopes do not grant agent verbs.
                "read" | "write" | "publish" | "reports" => {}
                other => unknown.push(other.to_owned()),
            }
        } else {
            match scope {
                "read" | "reports" => read = true,
                "write" | "publish" => {
                    prepare = true;
                    legacy_write_narrowed = true;
                }
                "admin" => {
                    read = true;
                    prepare = true;
                    post = true;
                    admin_downgraded = true;
                }
                other => unknown.push(other.to_owned()),
            }
        }
    }

    let mut scopes = Vec::with_capacity(3);
    if read {
        scopes.push(Permission::Read);
    }
    if prepare {
        scopes.push(Permission::Prepare);
    }
    if post {
        scopes.push(Permission::Post);
    }

    let mut flags = Vec::new();
    if admin_downgraded {
        flags.push((
            "admin_scope_downgraded",
            "Rails 'admin' scope cannot be granted to VisiBooks agent keys; mapped to [read, prepare, post]".into(),
        ));
    }
    if legacy_write_narrowed {
        flags.push((
            "legacy_write_scope_narrowed",
            "Rails legacy 'write'/'publish' scope was narrowed to 'prepare' (legacy blanket write is not carried over)"
                .into(),
        ));
    }
    if !unknown.is_empty() {
        flags.push((
            "unknown_scope",
            format!("ignored unrecognized Rails scopes [{}]", unknown.join(", ")),
        ));
    }
    if scopes.is_empty() {
        flags.push((
            "empty_scopes",
            "Rails key mapped to no VisiBooks permissions; imported revoked with empty scopes".into(),
        ));
    }

    TranslatedScopes { scopes, flags }
}

fn grant_policy_read_only(policy: Option<&Value>) -> bool {
    policy
        .and_then(Value::as_object)
        .and_then(|m| m.get("write"))
        .and_then(Value::as_str)
        == Some("read_only")
}

fn normalize_key_name(raw: &str, rails_id: i64) -> (String, Option<(&'static str, String)>) {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return (
            format!("Imported key #{rails_id}"),
            Some((
                "name_normalized",
                format!("Rails api_key {rails_id} had a blank name; imported as 'Imported key #{rails_id}'"),
            )),
        );
    }
    if trimmed.chars().count() > MAX_KEY_NAME_LEN {
        let truncated: String = trimmed.chars().take(MAX_KEY_NAME_LEN).collect();
        return (
            truncated,
            Some((
                "name_normalized",
                format!("Rails api_key {rails_id} name exceeded {MAX_KEY_NAME_LEN} characters and was truncated"),
            )),
        );
    }
    (trimmed.to_owned(), None)
}

fn parse_scopes_json(raw: Option<&Value>) -> Result<Vec<String>, String> {
    let Some(val) = raw else {
        return Ok(Vec::new());
    };
    let Some(arr) = val.as_array() else {
        return Err(format!("scopes jsonb is not an array: {val}"));
    };
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let Some(s) = item.as_str() else {
            return Err(format!("scopes jsonb contains non-string element: {item}"));
        };
        out.push(s.to_owned());
    }
    Ok(out)
}

/// Deterministic, non-authenticatable SHA-256 digest for an imported key.
/// Never starts with `vbk_`, so no Bearer token can match it, and unique per
/// `(company_id, rails_api_key_id)` so Rails portfolio keys spanning multiple
/// companies never collide on `agent_keys.key_hash`.
fn imported_key_hash(company_id: Uuid, rails_api_key_id: i64) -> Vec<u8> {
    Sha256::digest(format!("rails-import:agent-key:{company_id}:{rails_api_key_id}").as_bytes()).to_vec()
}

impl TableImporter for AgentKeysImporter {
    fn table_name(&self) -> &'static str {
        RAILS_TABLE_API_KEYS
    }

    fn import<'a>(&'a self, cx: &'a mut ImportContext) -> BoxFuture<'a, anyhow::Result<TableOutcome>> {
        Box::pin(async move {
            let mut outcome = TableOutcome::new(RAILS_TABLE_API_KEYS);

            if !cx.rails_table_exists(RAILS_TABLE_API_KEYS).await? {
                return Ok(outcome);
            }

            let has_grants = cx.rails_table_exists(RAILS_TABLE_ENTITY_GRANTS).await?;
            let rows = if has_grants {
                sqlx::query(
                    "SELECT k.id, k.user_id, k.name, k.scopes,
                            k.expires_at::timestamptz AS expires_at,
                            k.paused_at::timestamptz AS paused_at,
                            k.paused_by_id,
                            k.revoked_at::timestamptz AS revoked_at,
                            k.revoked_by_id,
                            k.last_used_at::timestamptz AS last_used_at,
                            k.created_at::timestamptz AS created_at,
                            k.updated_at::timestamptz AS updated_at,
                            g.policy AS grant_policy
                     FROM api_keys k
                     LEFT JOIN api_key_entity_grants g
                       ON g.api_key_id = k.id AND g.team_id = $1
                     WHERE g.id IS NOT NULL
                        OR (k.books_owner_type = $2 AND k.books_owner_id = $1)
                     ORDER BY k.id",
                )
                .bind(cx.rails_company_id)
                .bind(cx.rails_owner_type)
                .fetch_all(&mut *cx.rails_tx)
                .await?
            } else {
                sqlx::query(
                    "SELECT k.id, k.user_id, k.name, k.scopes,
                            k.expires_at::timestamptz AS expires_at,
                            k.paused_at::timestamptz AS paused_at,
                            k.paused_by_id,
                            k.revoked_at::timestamptz AS revoked_at,
                            k.revoked_by_id,
                            k.last_used_at::timestamptz AS last_used_at,
                            k.created_at::timestamptz AS created_at,
                            k.updated_at::timestamptz AS updated_at,
                            NULL::jsonb AS grant_policy
                     FROM api_keys k
                     WHERE k.books_owner_type = $2 AND k.books_owner_id = $1
                     ORDER BY k.id",
                )
                .bind(cx.rails_company_id)
                .bind(cx.rails_owner_type)
                .fetch_all(&mut *cx.rails_tx)
                .await?
            };

            if rows.is_empty() {
                return Ok(outcome);
            }

            // On hosted imports targeting a suite organisation, agent keys are
            // never carried across from Rails; owners create fresh keys after
            // import.
            if cx.hosted_org.is_some() {
                for row in &rows {
                    let rails_id: i64 = row.get("id");
                    let raw_name: String = row.get("name");
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "agent_key_not_imported",
                        format!(
                            "Rails api_key {rails_id} ('{}') was not imported: agent keys are not carried across on hosted imports",
                            raw_name.trim()
                        ),
                    );
                }
                return Ok(outcome);
            }

            let mut users_map = cx.load_id_map(RAILS_TABLE_USERS).await?;
            let existing_map = cx.load_id_map(RAILS_TABLE_API_KEYS).await?;

            for row in &rows {
                let rails_id: i64 = row.get("id");
                let rails_user_id: i64 = row.get("user_id");
                let raw_name: String = row.get("name");
                let raw_scopes_json: Option<Value> = row.get("scopes");
                let expires_at: Option<DateTime<Utc>> = row.get("expires_at");
                let paused_at: Option<DateTime<Utc>> = row.get("paused_at");
                let paused_by_id: Option<i64> = row.get("paused_by_id");
                let rails_revoked_at: Option<DateTime<Utc>> = row.get("revoked_at");
                let revoked_by_id: Option<i64> = row.get("revoked_by_id");
                let last_used_at: Option<DateTime<Utc>> = row.get("last_used_at");
                let created_at: DateTime<Utc> = row.get("created_at");
                let updated_at: DateTime<Utc> = row.get("updated_at");
                let grant_policy: Option<Value> = row.get("grant_policy");

                let raw_scopes = match parse_scopes_json(raw_scopes_json.as_ref()) {
                    Ok(s) => s,
                    Err(msg) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "invalid_scopes",
                            format!("Rails api_key {rails_id}: {msg}; skipped"),
                        );
                        continue;
                    }
                };

                // Resolve creator person_id; if the user is no longer a direct
                // company member, look them up in Rails `users` and ensure a
                // `people` row exists without granting company access.
                let mut row_flags: Vec<(&'static str, String)> = Vec::new();
                let created_by = if let Some(pid) = users_map.get(&rails_user_id).copied() {
                    pid
                } else {
                    let user_row = sqlx::query(
                        "SELECT email, name, created_at::timestamptz AS created_at
                         FROM users WHERE id = $1",
                    )
                    .bind(rails_user_id)
                    .fetch_optional(&mut *cx.rails_tx)
                    .await?;
                    let Some(u) = user_row else {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "missing_user",
                            format!(
                                "Rails api_key {rails_id} references user {rails_user_id} which does not exist; skipped"
                            ),
                        );
                        continue;
                    };
                    let email: String = u.get("email");
                    let uname: Option<String> = u.get("name");
                    let u_created: DateTime<Utc> = u.get("created_at");
                    let subject = rails_user_id.to_string();
                    let (person, _) = import::upsert_person(
                        &mut cx.target_tx,
                        &cx.issuer,
                        &subject,
                        email.trim(),
                        uname.as_deref().unwrap_or("").trim(),
                        u_created,
                    )
                    .await?;
                    cx.record_id(RAILS_TABLE_USERS, rails_user_id, person.id).await?;
                    users_map.insert(rails_user_id, person.id);
                    row_flags.push((
                        "creator_not_company_member",
                        format!(
                            "Rails api_key {rails_id} creator user {rails_user_id} was not a direct company member; \
                             imported person record without granting company access"
                        ),
                    ));
                    person.id
                };

                let (name, name_flag) = normalize_key_name(&raw_name, rails_id);
                if let Some(f) = name_flag {
                    row_flags.push(f);
                }

                let translated = translate_rails_scopes(&raw_scopes);
                let scope_strs: Vec<String> = translated.scopes.iter().map(|p| p.as_str().to_owned()).collect();
                row_flags.extend(translated.flags);

                let read_only = grant_policy_read_only(grant_policy.as_ref());
                let paused_by = paused_by_id.and_then(|uid| users_map.get(&uid).copied());
                let revoked_by = revoked_by_id.and_then(|uid| users_map.get(&uid).copied());
                let needs_reissue = rails_revoked_at.is_none();

                let existing_uuid = existing_map.get(&rails_id).copied();
                let mut sp = cx.target_tx.begin().await?;
                let res: anyhow::Result<UpsertOutcome> = async {
                    if let Some(id) = existing_uuid {
                        let current = sqlx::query(
                            "SELECT name, scopes, read_only, expires_at, paused_at, paused_by,
                                    last_used_at, revoked_at, revoked_by
                             FROM agent_keys
                             WHERE id = $1 AND company_id = $2",
                        )
                        .bind(id)
                        .bind(cx.company_id)
                        .fetch_optional(&mut *sp)
                        .await?;

                        if let Some(cur) = current {
                            let cur_name: String = cur.get("name");
                            let cur_scopes: Vec<String> = cur.get("scopes");
                            let cur_read_only: bool = cur.get("read_only");
                            let cur_expires_at: Option<DateTime<Utc>> = cur.get("expires_at");
                            let cur_paused_at: Option<DateTime<Utc>> = cur.get("paused_at");
                            let cur_paused_by: Option<Uuid> = cur.get("paused_by");
                            let cur_last_used_at: Option<DateTime<Utc>> = cur.get("last_used_at");
                            let cur_revoked_at: Option<DateTime<Utc>> = cur.get("revoked_at");
                            let cur_revoked_by: Option<Uuid> = cur.get("revoked_by");

                            // Keep the previously assigned import-time revocation timestamp on
                            // reruns when the Rails key is still unrevoked, so reruns are idempotent.
                            let target_revoked_at = rails_revoked_at.or(cur_revoked_at).or(Some(cx.now));

                            if cur_name == name
                                && cur_scopes == scope_strs
                                && cur_read_only == read_only
                                && cur_expires_at == expires_at
                                && cur_paused_at == paused_at
                                && cur_paused_by == paused_by
                                && cur_last_used_at == last_used_at
                                && cur_revoked_at == target_revoked_at
                                && cur_revoked_by == revoked_by
                            {
                                return Ok(UpsertOutcome::Unchanged);
                            }

                            sqlx::query(
                                "UPDATE agent_keys
                                 SET name = $3, scopes = $4, read_only = $5, expires_at = $6,
                                     paused_at = $7, paused_by = $8, last_used_at = $9,
                                     revoked_at = $10, revoked_by = $11, updated_at = $12
                                 WHERE id = $1 AND company_id = $2",
                            )
                            .bind(id)
                            .bind(cx.company_id)
                            .bind(&name)
                            .bind(&scope_strs)
                            .bind(read_only)
                            .bind(expires_at)
                            .bind(paused_at)
                            .bind(paused_by)
                            .bind(last_used_at)
                            .bind(target_revoked_at)
                            .bind(revoked_by)
                            .bind(updated_at)
                            .execute(&mut *sp)
                            .await?;

                            return Ok(UpsertOutcome::Updated);
                        }
                    }

                    let id = existing_uuid.unwrap_or_else(new_id);
                    let key_hash = imported_key_hash(cx.company_id, rails_id);
                    let target_revoked_at = rails_revoked_at.or(Some(cx.now));

                    sqlx::query(
                        "INSERT INTO agent_keys (
                             id, company_id, name, key_hash, scopes, read_only, expires_at,
                             paused_at, paused_by, last_used_at, created_by, created_at,
                             updated_at, revoked_at, revoked_by
                         ) VALUES (
                             $1, $2, $3, $4, $5, $6, $7,
                             $8, $9, $10, $11, $12,
                             $13, $14, $15
                         )",
                    )
                    .bind(id)
                    .bind(cx.company_id)
                    .bind(&name)
                    .bind(&key_hash)
                    .bind(&scope_strs)
                    .bind(read_only)
                    .bind(expires_at)
                    .bind(paused_at)
                    .bind(paused_by)
                    .bind(last_used_at)
                    .bind(created_by)
                    .bind(created_at)
                    .bind(updated_at)
                    .bind(target_revoked_at)
                    .bind(revoked_by)
                    .execute(&mut *sp)
                    .await?;

                    sqlx::query(
                        "INSERT INTO import_id_map (company_id, rails_table, rails_id, new_id, imported_at)
                         VALUES ($1, $2, $3, $4, $5)
                         ON CONFLICT (company_id, rails_table, rails_id) DO NOTHING",
                    )
                    .bind(cx.company_id)
                    .bind(RAILS_TABLE_API_KEYS)
                    .bind(rails_id)
                    .bind(id)
                    .bind(cx.now)
                    .execute(&mut *sp)
                    .await?;

                    Ok(UpsertOutcome::Inserted)
                }
                .await;

                match res {
                    Ok(upsert) => {
                        sp.commit().await?;
                        outcome.record_upsert(upsert);
                        for (code, msg) in row_flags {
                            outcome.flag(rails_id, code, msg);
                        }
                        if needs_reissue {
                            let scope_list = if scope_strs.is_empty() {
                                "none".to_owned()
                            } else {
                                scope_strs.join(", ")
                            };
                            let expiry_desc = expires_at.map(|t| t.to_rfc3339()).unwrap_or_else(|| "none".to_owned());
                            let state_note = if paused_at.is_some() {
                                " (was paused in Rails)"
                            } else {
                                ""
                            };
                            outcome.flag(
                                rails_id,
                                "reissue_needed",
                                format!(
                                    "Rails api_key {rails_id} ('{name}') imported revoked — re-issue needed{state_note} \
                                     (scopes=[{scope_list}], read_only={read_only}, expires_at={expiry_desc})"
                                ),
                            );
                        }
                    }
                    Err(e) => {
                        sp.rollback().await?;
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "upsert_failed",
                            format!("failed to import Rails api_key {rails_id}: {e}"),
                        );
                    }
                }
            }

            Ok(outcome)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|v| (*v).to_owned()).collect()
    }

    #[test]
    fn maps_agent_scoped_keys() {
        let ro = translate_rails_scopes(&s(&["agent:read"]));
        assert_eq!(ro.scopes, vec![Permission::Read]);
        assert!(ro.flags.is_empty());

        let prep = translate_rails_scopes(&s(&[
            "agent:read",
            "agent:context",
            "agent:categorize",
            "agent:allocate",
        ]));
        assert_eq!(prep.scopes, vec![Permission::Read, Permission::Prepare]);
        assert!(prep.flags.is_empty());

        let journal = translate_rails_scopes(&s(&["agent:read", "agent:journal"]));
        assert_eq!(
            journal.scopes,
            vec![Permission::Read, Permission::Prepare, Permission::Post]
        );
        assert!(journal.flags.is_empty());

        let settle = translate_rails_scopes(&s(&["agent:settle"]));
        assert_eq!(settle.scopes, vec![Permission::Post]);
        assert!(settle.flags.is_empty());

        // Legacy non-admin scopes are ignored when any agent:* scope is present.
        let mixed = translate_rails_scopes(&s(&["write", "agent:read"]));
        assert_eq!(mixed.scopes, vec![Permission::Read]);
        assert!(mixed.flags.is_empty());
    }

    #[test]
    fn maps_legacy_scoped_keys_conservatively() {
        let r = translate_rails_scopes(&s(&["read", "reports"]));
        assert_eq!(r.scopes, vec![Permission::Read]);
        assert!(r.flags.is_empty());

        let rw = translate_rails_scopes(&s(&["read", "write"]));
        assert_eq!(rw.scopes, vec![Permission::Read, Permission::Prepare]);
        assert_eq!(rw.flags.len(), 1);
        assert_eq!(rw.flags[0].0, "legacy_write_scope_narrowed");

        let admin = translate_rails_scopes(&s(&["admin"]));
        assert_eq!(
            admin.scopes,
            vec![Permission::Read, Permission::Prepare, Permission::Post]
        );
        assert_eq!(admin.flags.len(), 1);
        assert_eq!(admin.flags[0].0, "admin_scope_downgraded");
    }

    #[test]
    fn flags_unknown_and_empty_scopes() {
        let unk = translate_rails_scopes(&s(&["agent:read", "agent:bogus"]));
        assert_eq!(unk.scopes, vec![Permission::Read]);
        assert_eq!(unk.flags.len(), 1);
        assert_eq!(unk.flags[0].0, "unknown_scope");

        let empty = translate_rails_scopes(&[]);
        assert!(empty.scopes.is_empty());
        assert_eq!(empty.flags.len(), 1);
        assert_eq!(empty.flags[0].0, "empty_scopes");
    }
}
