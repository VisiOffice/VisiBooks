//! Imports Rails `books_merchant_mappings` (team-owned rows) into VisiBooks
//! `merchant_mappings`, recording `(company_id, "books_merchant_mappings",
//! rails_id) -> merchant_mapping.id` in `import_id_map`.
//!
//! Runs after `users`, `books_accounts`, and `books_contacts` so `contact_id`,
//! `default_account_id`, `created_by_user_id`, and `last_override_user_id`
//! resolve through `import_id_map`. Invalid or conflicting rows are flagged
//! and skipped without aborting the company import.

use chrono::{DateTime, Utc};
use sqlx::Row;
use visibooks_domain::merchant_mapping::MAX_MERCHANT_NAME_CHARS;
use visibooks_store::events::ActorKind;
use visibooks_store::merchant_mappings::{self, ImportMerchantMapping, WriteError};

use crate::ImportContext;
use crate::importers::accounts::RAILS_TABLE_ACCOUNTS;
use crate::importers::contacts::RAILS_TABLE_CONTACTS;
use crate::importers::people::RAILS_TABLE_USERS;
use crate::importers::{BoxFuture, TableImporter};
use crate::report::TableOutcome;

pub const RAILS_TABLE_MERCHANT_MAPPINGS: &str = "books_merchant_mappings";

pub struct MerchantMappingsImporter;

impl TableImporter for MerchantMappingsImporter {
    fn table_name(&self) -> &'static str {
        RAILS_TABLE_MERCHANT_MAPPINGS
    }

    fn import<'a>(&'a self, cx: &'a mut ImportContext) -> BoxFuture<'a, anyhow::Result<TableOutcome>> {
        Box::pin(async move {
            let mut outcome = TableOutcome::new(RAILS_TABLE_MERCHANT_MAPPINGS);
            if !cx.rails_table_exists(RAILS_TABLE_MERCHANT_MAPPINGS).await? {
                return Ok(outcome);
            }

            let rows = sqlx::query(
                "SELECT id, normalized_merchant_name, contact_id, default_account_id,
                        use_count, override_count,
                        confidence_score::double precision AS confidence_score,
                        last_used_at::timestamptz AS last_used_at,
                        last_override_at::timestamptz AS last_override_at,
                        last_auto_applied_at::timestamptz AS last_auto_applied_at,
                        created_by_user_id, last_override_user_id,
                        created_at::timestamptz AS created_at,
                        updated_at::timestamptz AS updated_at
                 FROM books_merchant_mappings
                 WHERE owner_type = $1 AND owner_id = $2
                 ORDER BY id",
            )
            .bind(cx.rails_owner_type)
            .bind(cx.rails_company_id)
            .fetch_all(&mut *cx.rails_tx)
            .await?;

            if rows.is_empty() {
                return Ok(outcome);
            }

            let existing_map = cx.load_id_map(RAILS_TABLE_MERCHANT_MAPPINGS).await?;
            let contact_map = cx.load_id_map(RAILS_TABLE_CONTACTS).await?;
            let account_map = cx.load_id_map(RAILS_TABLE_ACCOUNTS).await?;
            let users_map = cx.load_id_map(RAILS_TABLE_USERS).await?;

            for row in rows {
                let rails_id: i64 = row.get("id");
                let raw_name: Option<String> = row.get("normalized_merchant_name");
                let rails_contact_id: Option<i64> = row.get("contact_id");
                let rails_default_acct_id: Option<i64> = row.get("default_account_id");
                let use_count: i32 = row.get("use_count");
                let override_count: i32 = row.get("override_count");
                let confidence_score: f64 = row.get("confidence_score");
                let last_used_at: Option<DateTime<Utc>> = row.get("last_used_at");
                let last_override_at: Option<DateTime<Utc>> = row.get("last_override_at");
                let last_auto_applied_at: Option<DateTime<Utc>> = row.get("last_auto_applied_at");
                let rails_created_by_user_id: Option<i64> = row.get("created_by_user_id");
                let rails_last_override_user_id: Option<i64> = row.get("last_override_user_id");
                let created_at: DateTime<Utc> = row.get("created_at");
                let updated_at: DateTime<Utc> = row.get("updated_at");

                let name = raw_name.as_deref().unwrap_or("").trim();
                let name_len = name.chars().count();
                if name_len == 0 {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "missing_merchant_name",
                        format!("Rails merchant mapping {rails_id} has a blank normalized_merchant_name; skipped"),
                    );
                    continue;
                }
                if name_len > MAX_MERCHANT_NAME_CHARS {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "invalid_merchant_name",
                        format!(
                            "Rails merchant mapping {rails_id} normalized_merchant_name exceeds \
                             {MAX_MERCHANT_NAME_CHARS} characters; skipped"
                        ),
                    );
                    continue;
                }

                if use_count < 0 {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "negative_use_count",
                        format!("Rails merchant mapping {rails_id} has negative use_count {use_count}; skipped"),
                    );
                    continue;
                }

                if override_count < 0 {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "negative_override_count",
                        format!(
                            "Rails merchant mapping {rails_id} has negative override_count {override_count}; skipped"
                        ),
                    );
                    continue;
                }

                if !confidence_score.is_finite() || !(0.0..=1.0).contains(&confidence_score) {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "invalid_confidence_score",
                        format!(
                            "Rails merchant mapping {rails_id} has out-of-range confidence_score \
                             {confidence_score}; skipped"
                        ),
                    );
                    continue;
                }

                let contact_id = match rails_contact_id {
                    None => None,
                    Some(cid) => match contact_map.get(&cid).copied() {
                        Some(uuid) => Some(uuid),
                        None => {
                            outcome.flag(
                                rails_id,
                                "missing_contact",
                                format!(
                                    "Rails merchant mapping {rails_id} references unimported contact_id \
                                     {cid}; imported with contact_id cleared"
                                ),
                            );
                            None
                        }
                    },
                };

                let default_account_id = match rails_default_acct_id {
                    None => None,
                    Some(aid) => match account_map.get(&aid).copied() {
                        Some(uuid) => Some(uuid),
                        None => {
                            outcome.flag(
                                rails_id,
                                "missing_default_account",
                                format!(
                                    "Rails merchant mapping {rails_id} references unimported default_account_id \
                                     {aid}; imported with default_account_id cleared"
                                ),
                            );
                            None
                        }
                    },
                };

                let (created_by_kind, created_by_id) = match rails_created_by_user_id {
                    None => (None, None),
                    Some(uid) => match users_map.get(&uid).copied() {
                        Some(pid) => (Some(ActorKind::Person), Some(pid)),
                        None => {
                            outcome.flag(
                                rails_id,
                                "unmapped_actor",
                                format!(
                                    "Rails merchant mapping {rails_id} created_by_user_id {uid} not in \
                                     import_id_map; cleared"
                                ),
                            );
                            (None, None)
                        }
                    },
                };

                let (last_override_by_kind, last_override_by_id) = match rails_last_override_user_id {
                    None => (None, None),
                    Some(uid) => match users_map.get(&uid).copied() {
                        Some(pid) => (Some(ActorKind::Person), Some(pid)),
                        None => {
                            outcome.flag(
                                rails_id,
                                "unmapped_actor",
                                format!(
                                    "Rails merchant mapping {rails_id} last_override_user_id {uid} not in \
                                     import_id_map; cleared"
                                ),
                            );
                            (None, None)
                        }
                    },
                };

                let existing_id = existing_map.get(&rails_id).copied();
                let res = merchant_mappings::import_upsert_in_savepoint(
                    &mut cx.target_tx,
                    cx.company_id,
                    existing_id,
                    ImportMerchantMapping {
                        normalized_merchant_name: name,
                        contact_id,
                        default_account_id,
                        use_count,
                        override_count,
                        confidence_score,
                        last_used_at,
                        last_override_at,
                        last_auto_applied_at,
                        created_by_kind,
                        created_by_id,
                        last_used_by_kind: None,
                        last_used_by_id: None,
                        last_override_by_kind,
                        last_override_by_id,
                        created_at,
                        updated_at,
                    },
                )
                .await;

                match res {
                    Ok((mapping, upsert)) => {
                        cx.record_id(RAILS_TABLE_MERCHANT_MAPPINGS, rails_id, mapping.id)
                            .await?;
                        outcome.record_upsert(upsert);
                    }
                    Err(WriteError::DuplicateNormalizedName) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "duplicate_merchant_name",
                            format!(
                                "Rails merchant mapping {rails_id} duplicates normalized_merchant_name \
                                 {name:?}; skipped"
                            ),
                        );
                    }
                    Err(WriteError::ForeignKeyViolation(constraint)) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "foreign_key_violation",
                            format!("Rails merchant mapping {rails_id} violated FK {constraint}; skipped"),
                        );
                    }
                    Err(WriteError::Db(err)) => return Err(err),
                }
            }

            Ok(outcome)
        })
    }
}
