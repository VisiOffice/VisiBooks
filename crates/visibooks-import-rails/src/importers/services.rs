//! Imports Rails `books_services` (team-owned rows) into VisiBooks `services`,
//! recording `(company_id, "books_services", rails_id) -> service.id` in
//! `import_id_map`.
//!
//! Runs after `books_accounts` (so `revenue_account_id` maps cleanly and is
//! verified to be a revenue account) and, once issue #69 lands, after
//! `books_tax_rates` (so `default_tax_rate_id` resolves through
//! `import_id_map`). Runs before `books_invoices` (#70).
//!
//! Bad optional fields (too-long description/source/external_id, negative
//! default unit price, unimported or non-revenue `revenue_account_id`,
//! unimported `default_tax_rate_id`) are flagged and cleared so the service row
//! still imports and preserves its `import_id_map` entry for invoice lines.
//! Rows with missing/overlong names or conflicting names/external_ids are
//! skipped and flagged without aborting the company import.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use sqlx::Row;
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::account::AccountType;
use visibooks_domain::service::{MAX_DESCRIPTION_CHARS, MAX_EXTERNAL_CHARS, MAX_NAME_CHARS, normalize_optional_text};
use visibooks_store::accounts;
use visibooks_store::services::{self, ImportService, WriteError};

use crate::ImportContext;
use crate::importers::accounts::RAILS_TABLE_ACCOUNTS;
use crate::importers::{BoxFuture, TableImporter};
use crate::report::TableOutcome;

pub const RAILS_TABLE_SERVICES: &str = "books_services";
pub const RAILS_TABLE_TAX_RATES: &str = "books_tax_rates";

pub struct ServicesImporter;

fn clean_optional_field(
    rails_id: i64,
    raw: Option<&str>,
    field: &'static str,
    max_chars: usize,
    outcome: &mut TableOutcome,
) -> Option<String> {
    match normalize_optional_text(raw, field, max_chars) {
        Ok(v) => v,
        Err(_) => {
            outcome.flag(
                rails_id,
                "field_too_long",
                format!(
                    "Rails service {rails_id} has {field} longer than {max_chars} characters; \
                     imported with {field} cleared"
                ),
            );
            None
        }
    }
}

impl TableImporter for ServicesImporter {
    fn table_name(&self) -> &'static str {
        RAILS_TABLE_SERVICES
    }

    fn import<'a>(&'a self, cx: &'a mut ImportContext) -> BoxFuture<'a, anyhow::Result<TableOutcome>> {
        Box::pin(async move {
            let mut outcome = TableOutcome::new(RAILS_TABLE_SERVICES);
            if !cx.rails_table_exists(RAILS_TABLE_SERVICES).await? {
                return Ok(outcome);
            }

            let rows = sqlx::query(
                "SELECT id, name, description, default_unit_price_cents,
                        revenue_account_id, default_tax_rate_id, archived,
                        external_source, external_id,
                        created_at::timestamptz AS created_at,
                        updated_at::timestamptz AS updated_at
                 FROM books_services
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

            let existing_map = cx.load_id_map(RAILS_TABLE_SERVICES).await?;
            let account_map = cx.load_id_map(RAILS_TABLE_ACCOUNTS).await?;
            let tax_rate_map = cx.load_id_map(RAILS_TABLE_TAX_RATES).await?;
            let account_types: HashMap<Uuid, AccountType> = accounts::list(&mut cx.target_tx, None, None)
                .await?
                .into_iter()
                .map(|a| (a.id, a.account_type))
                .collect();

            for row in rows {
                let rails_id: i64 = row.get("id");
                let raw_name: Option<String> = row.get("name");
                let raw_description: Option<String> = row.get("description");
                let raw_price: Option<i64> = row.get("default_unit_price_cents");
                let rails_revenue_account_id: Option<i64> = row.get("revenue_account_id");
                let rails_default_tax_rate_id: Option<i64> = row.get("default_tax_rate_id");
                let archived: bool = row.get("archived");
                let raw_source: Option<String> = row.get("external_source");
                let raw_external_id: Option<String> = row.get("external_id");
                let created_at: DateTime<Utc> = row.get("created_at");
                let updated_at: DateTime<Utc> = row.get("updated_at");

                let name = raw_name.as_deref().unwrap_or("").trim();
                let name_len = name.chars().count();
                if name_len == 0 {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "missing_name",
                        format!("Rails service {rails_id} has no name; skipped"),
                    );
                    continue;
                }
                if name_len > MAX_NAME_CHARS {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "invalid_name",
                        format!("Rails service {rails_id} name exceeds {MAX_NAME_CHARS} characters; skipped"),
                    );
                    continue;
                }

                let description = clean_optional_field(
                    rails_id,
                    raw_description.as_deref(),
                    "description",
                    MAX_DESCRIPTION_CHARS,
                    &mut outcome,
                );
                let source = clean_optional_field(
                    rails_id,
                    raw_source.as_deref(),
                    "source",
                    MAX_EXTERNAL_CHARS,
                    &mut outcome,
                );
                let external_id = clean_optional_field(
                    rails_id,
                    raw_external_id.as_deref(),
                    "external_id",
                    MAX_EXTERNAL_CHARS,
                    &mut outcome,
                );

                let default_unit_price_cents = match raw_price {
                    None => None,
                    Some(p) if p >= 0 => Some(Cents(p)),
                    Some(p) => {
                        outcome.flag(
                            rails_id,
                            "negative_default_unit_price",
                            format!(
                                "Rails service {rails_id} has negative default_unit_price_cents {p}; \
                                 imported with default_unit_price_cents cleared"
                            ),
                        );
                        None
                    }
                };

                let revenue_account_id = match rails_revenue_account_id {
                    None => None,
                    Some(aid) => match account_map.get(&aid).copied() {
                        Some(uuid) => match account_types.get(&uuid).copied() {
                            Some(AccountType::Revenue) => Some(uuid),
                            Some(other) => {
                                outcome.flag(
                                    rails_id,
                                    "non_revenue_account",
                                    format!(
                                        "Rails service {rails_id} references non-revenue account {aid} ({other}); \
                                         imported with revenue_account_id cleared"
                                    ),
                                );
                                None
                            }
                            None => {
                                outcome.flag(
                                    rails_id,
                                    "missing_revenue_account",
                                    format!(
                                        "Rails service {rails_id} references missing revenue_account_id {aid}; \
                                         imported with revenue_account_id cleared"
                                    ),
                                );
                                None
                            }
                        },
                        None => {
                            outcome.flag(
                                rails_id,
                                "missing_revenue_account",
                                format!(
                                    "Rails service {rails_id} references unimported revenue_account_id {aid}; \
                                     imported with revenue_account_id cleared"
                                ),
                            );
                            None
                        }
                    },
                };

                let default_tax_rate_id = match rails_default_tax_rate_id {
                    None => None,
                    Some(tid) => match tax_rate_map.get(&tid).copied() {
                        Some(uuid) => Some(uuid),
                        None => {
                            outcome.flag(
                                rails_id,
                                "missing_default_tax_rate",
                                format!(
                                    "Rails service {rails_id} references unimported default_tax_rate_id {tid}; \
                                     imported with default_tax_rate_id cleared"
                                ),
                            );
                            None
                        }
                    },
                };

                // Rails stores `archived` as a boolean without an `archived_at`
                // timestamp; use `updated_at` so re-imports are deterministic
                // and idempotent.
                let archived_at = archived.then_some(updated_at);

                let existing_id = existing_map.get(&rails_id).copied();
                let res = services::import_upsert_in_savepoint(
                    &mut cx.target_tx,
                    cx.company_id,
                    existing_id,
                    ImportService {
                        name,
                        description: description.as_deref(),
                        default_unit_price_cents,
                        revenue_account_id,
                        default_tax_rate_id,
                        source: source.as_deref(),
                        external_id: external_id.as_deref(),
                        archived_at,
                        created_at,
                        updated_at,
                    },
                )
                .await;

                match res {
                    Ok((service, upsert)) => {
                        cx.record_id(RAILS_TABLE_SERVICES, rails_id, service.id).await?;
                        outcome.record_upsert(upsert);
                    }
                    Err(WriteError::DuplicateName) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "duplicate_name",
                            format!(
                                "Rails service {rails_id} collides case-insensitively on name {name:?} \
                                 with another service in this company; skipped"
                            ),
                        );
                    }
                    Err(WriteError::DuplicateExternalId) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "duplicate_external_id",
                            format!(
                                "Rails service {rails_id} collides on (source={source:?}, external_id={external_id:?}) \
                                 with another service in this company; skipped"
                            ),
                        );
                    }
                    Err(WriteError::NotRevenueAccount) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "non_revenue_account",
                            format!(
                                "Rails service {rails_id} referenced a non-revenue account rejected by the database; \
                                 skipped"
                            ),
                        );
                    }
                    Err(WriteError::UnknownTaxRate) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "missing_default_tax_rate",
                            format!("Rails service {rails_id} referenced a tax rate rejected by the database; skipped"),
                        );
                    }
                    Err(WriteError::Db(err)) => return Err(err),
                }
            }

            Ok(outcome)
        })
    }
}
