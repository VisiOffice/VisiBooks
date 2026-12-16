//! Imports Rails `books_tax_rates` (team-owned rows) into VisiBooks `tax_rates`,
//! recording `(company_id, "books_tax_rates", rails_id) -> tax_rate.id` in
//! `import_id_map`.
//!
//! Runs after `books_accounts` so `collected_account_id` and
//! `reclaimable_account_id` resolve through `import_id_map`.
//!
//! ## Unit conversion
//!
//! Legacy Rails stored `rate_bps` with `1% = 1000` (`8.25% = 8250`), whereas
//! VisiBooks stores truthful basis points (`1% = 100`, `8.25% = 825`). Each row
//! is divided by 10 via [`visibooks_domain::tax_rate::convert_rails_rate_bps`];
//! any value not divisible by 10 is flagged (`indivisible_rate_bps`) and
//! skipped so sub-basis-point rates are never silently rounded.
//!
//! ## Defaults and archive status
//!
//! Rails stored `archived` as a boolean (mapped to `archived_at = updated_at`
//! for deterministic idempotent re-runs) and had no unique constraint on
//! `is_default`. Archived defaults and competing defaults on the same side are
//! imported with `is_default = false` and flagged so downstream references to
//! the rate remain intact.

use chrono::{DateTime, Utc};
use sqlx::Row;
use visibooks_domain::tax_rate::{
    MAX_EXTERNAL_CHARS, MAX_NAME_CHARS, RailsRateConversionError, TaxRateKind, convert_rails_rate_bps,
    normalize_optional_text,
};
use visibooks_store::tax_rates::{self, ImportTaxRate, WriteError};

use crate::ImportContext;
use crate::importers::accounts::RAILS_TABLE_ACCOUNTS;
use crate::importers::{BoxFuture, TableImporter};
use crate::report::TableOutcome;

pub const RAILS_TABLE_TAX_RATES: &str = "books_tax_rates";

pub struct TaxRatesImporter;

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
                    "Rails tax rate {rails_id} has {field} longer than {max_chars} characters; \
                     imported with {field} cleared"
                ),
            );
            None
        }
    }
}

impl TableImporter for TaxRatesImporter {
    fn table_name(&self) -> &'static str {
        RAILS_TABLE_TAX_RATES
    }

    fn import<'a>(&'a self, cx: &'a mut ImportContext) -> BoxFuture<'a, anyhow::Result<TableOutcome>> {
        Box::pin(async move {
            let mut outcome = TableOutcome::new(RAILS_TABLE_TAX_RATES);
            if !cx.rails_table_exists(RAILS_TABLE_TAX_RATES).await? {
                return Ok(outcome);
            }

            let rows = sqlx::query(
                "SELECT id, name, rate_bps, kind, recoverable,
                        collected_account_id, reclaimable_account_id,
                        is_default, archived, external_source, external_id,
                        created_at::timestamptz AS created_at,
                        updated_at::timestamptz AS updated_at
                 FROM books_tax_rates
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

            let existing_map = cx.load_id_map(RAILS_TABLE_TAX_RATES).await?;
            let account_map = cx.load_id_map(RAILS_TABLE_ACCOUNTS).await?;

            for row in rows {
                let rails_id: i64 = row.get("id");
                let raw_name: Option<String> = row.get("name");
                let raw_rate_bps: i32 = row.get("rate_bps");
                let raw_kind: Option<String> = row.get("kind");
                let recoverable: bool = row.get("recoverable");
                let rails_collected_acct_id: Option<i64> = row.get("collected_account_id");
                let rails_reclaimable_acct_id: Option<i64> = row.get("reclaimable_account_id");
                let mut is_default: bool = row.get("is_default");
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
                        format!("Rails tax rate {rails_id} has no name; skipped"),
                    );
                    continue;
                }
                if name_len > MAX_NAME_CHARS {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "invalid_name",
                        format!("Rails tax rate {rails_id} name exceeds {MAX_NAME_CHARS} characters; skipped"),
                    );
                    continue;
                }

                let rate_bps = match convert_rails_rate_bps(raw_rate_bps) {
                    Ok(bps) => bps,
                    Err(RailsRateConversionError::Negative(v)) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "negative_rate_bps",
                            format!("Rails tax rate {rails_id} has negative rate_bps {v}; skipped"),
                        );
                        continue;
                    }
                    Err(RailsRateConversionError::NotDivisibleByTen(v)) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "indivisible_rate_bps",
                            format!(
                                "Rails tax rate {rails_id} has rate_bps {v} (1% = 1000) which is not \
                                 divisible by 10 and cannot be converted losslessly to basis points; skipped"
                            ),
                        );
                        continue;
                    }
                };

                let raw_kind_trimmed = raw_kind.as_deref().unwrap_or("").trim();
                let Some(kind) = TaxRateKind::parse(raw_kind_trimmed) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "unknown_kind",
                        format!("Rails tax rate {rails_id} has unknown kind {raw_kind_trimmed:?}; skipped"),
                    );
                    continue;
                };

                if recoverable && !kind.charged_on_purchases() {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "recoverable_on_sales_only",
                        format!("Rails tax rate {rails_id} has recoverable=true with kind='sales'; skipped"),
                    );
                    continue;
                }

                let collected_account_id = match rails_collected_acct_id {
                    None => None,
                    Some(aid) => match account_map.get(&aid).copied() {
                        Some(uuid) => Some(uuid),
                        None => {
                            outcome.flag(
                                rails_id,
                                "missing_collected_account",
                                format!(
                                    "Rails tax rate {rails_id} references unimported collected_account_id \
                                     {aid}; imported with collected_account_id cleared"
                                ),
                            );
                            None
                        }
                    },
                };

                let reclaimable_account_id = match rails_reclaimable_acct_id {
                    None => None,
                    Some(aid) => match account_map.get(&aid).copied() {
                        Some(uuid) => Some(uuid),
                        None => {
                            if recoverable {
                                outcome.record_skipped();
                                outcome.flag(
                                    rails_id,
                                    "missing_reclaimable_account",
                                    format!(
                                        "Rails tax rate {rails_id} is recoverable but references unimported \
                                         reclaimable_account_id {aid}; skipped"
                                    ),
                                );
                                continue;
                            }
                            outcome.flag(
                                rails_id,
                                "missing_reclaimable_account",
                                format!(
                                    "Rails tax rate {rails_id} references unimported reclaimable_account_id \
                                     {aid}; imported with reclaimable_account_id cleared"
                                ),
                            );
                            None
                        }
                    },
                };

                if recoverable && reclaimable_account_id.is_none() {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "missing_reclaimable_account",
                        format!("Rails tax rate {rails_id} is recoverable but has no reclaimable_account_id; skipped"),
                    );
                    continue;
                }

                let archived_at = archived.then_some(updated_at);
                if archived && is_default {
                    is_default = false;
                    outcome.flag(
                        rails_id,
                        "archived_default_cleared",
                        format!(
                            "Rails tax rate {rails_id} is both archived and is_default=true; \
                             imported archived with is_default cleared"
                        ),
                    );
                }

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

                let existing_id = existing_map.get(&rails_id).copied();
                let mut res = tax_rates::import_upsert_in_savepoint(
                    &mut cx.target_tx,
                    cx.company_id,
                    existing_id,
                    ImportTaxRate {
                        name,
                        rate_bps,
                        kind,
                        recoverable,
                        collected_account_id,
                        reclaimable_account_id,
                        is_default,
                        archived_at,
                        source: source.as_deref(),
                        external_id: external_id.as_deref(),
                        created_at,
                        updated_at,
                    },
                )
                .await;

                if let Err(WriteError::DefaultAlreadySet(side)) = res
                    && is_default
                {
                    outcome.flag(
                        rails_id,
                        "duplicate_default_cleared",
                        format!(
                            "Rails tax rate {rails_id} conflicts with an existing {side} default \
                             tax rate in this company; imported with is_default cleared"
                        ),
                    );
                    res = tax_rates::import_upsert_in_savepoint(
                        &mut cx.target_tx,
                        cx.company_id,
                        existing_id,
                        ImportTaxRate {
                            name,
                            rate_bps,
                            kind,
                            recoverable,
                            collected_account_id,
                            reclaimable_account_id,
                            is_default: false,
                            archived_at,
                            source: source.as_deref(),
                            external_id: external_id.as_deref(),
                            created_at,
                            updated_at,
                        },
                    )
                    .await;
                }

                match res {
                    Ok((rate, upsert)) => {
                        cx.record_id(RAILS_TABLE_TAX_RATES, rails_id, rate.id).await?;
                        outcome.record_upsert(upsert);
                    }
                    Err(WriteError::DuplicateNameRate) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "duplicate_name_rate",
                            format!(
                                "Rails tax rate {rails_id} collides on (name={name:?}, rate_bps={rate_bps}) \
                                 with another tax rate in this company; skipped"
                            ),
                        );
                    }
                    Err(WriteError::DuplicateExternalId) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "duplicate_external_id",
                            format!(
                                "Rails tax rate {rails_id} collides on (source={source:?}, external_id={external_id:?}) \
                                 with another tax rate in this company; skipped"
                            ),
                        );
                    }
                    Err(WriteError::DefaultAlreadySet(side)) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "duplicate_default",
                            format!("Rails tax rate {rails_id} conflicts with existing {side} default; skipped"),
                        );
                    }
                    Err(WriteError::Db(err)) => return Err(err),
                }
            }

            Ok(outcome)
        })
    }
}
