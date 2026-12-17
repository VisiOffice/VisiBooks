//! Imports Rails `books_invoice_sequences` (team-owned rows) into VisiBooks
//! `invoice_sequences`, preserving `prefix`, `next_number`, and credit-note
//! `cn_next_number`, and recording the ID mapping in `import_id_map` under
//! `"books_invoice_sequences"`.

use chrono::{DateTime, Utc};
use sqlx::Row;
use visibooks_domain::invoice::{DEFAULT_CREDIT_NOTE_PREFIX, DEFAULT_INVOICE_PREFIX, MAX_SEQUENCE_PREFIX_CHARS};
use visibooks_store::invoices::{self as store_invoices, ImportInvoiceSequence};

use crate::ImportContext;
use crate::importers::{BoxFuture, TableImporter};
use crate::report::TableOutcome;

pub const RAILS_TABLE_INVOICE_SEQUENCES: &str = "books_invoice_sequences";

pub struct InvoiceSequencesImporter;

impl TableImporter for InvoiceSequencesImporter {
    fn table_name(&self) -> &'static str {
        RAILS_TABLE_INVOICE_SEQUENCES
    }

    fn import<'a>(&'a self, cx: &'a mut ImportContext) -> BoxFuture<'a, anyhow::Result<TableOutcome>> {
        Box::pin(async move {
            let mut outcome = TableOutcome::new(RAILS_TABLE_INVOICE_SEQUENCES);
            if !cx.rails_table_exists(RAILS_TABLE_INVOICE_SEQUENCES).await? {
                return Ok(outcome);
            }

            let rows = sqlx::query(
                "SELECT id,
                        prefix,
                        next_number,
                        cn_next_number,
                        created_at::timestamptz AS created_at,
                        updated_at::timestamptz AS updated_at
                 FROM books_invoice_sequences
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

            let mut iter = rows.into_iter();
            let row = iter.next().expect("checked non-empty");

            for extra in iter {
                let extra_id: i64 = extra.get("id");
                outcome.record_skipped();
                outcome.flag(
                    extra_id,
                    "duplicate_sequence_row",
                    format!(
                        "Rails books_invoice_sequences row {extra_id} is a duplicate for {} {}; skipped",
                        cx.rails_owner_type, cx.rails_company_id
                    ),
                );
            }

            let rails_id: i64 = row.get("id");
            let raw_prefix: Option<String> = row.get("prefix");
            let raw_next_number: i32 = row.get("next_number");
            let raw_cn_next_number: i32 = row.get("cn_next_number");
            let created_at: DateTime<Utc> = row.get("created_at");
            let updated_at: DateTime<Utc> = row.get("updated_at");

            let prefix = match raw_prefix.as_deref().map(str::trim) {
                Some(p) if !p.is_empty() && p.chars().count() <= MAX_SEQUENCE_PREFIX_CHARS => p.to_owned(),
                _ => {
                    outcome.flag(
                        rails_id,
                        "invalid_prefix_defaulted",
                        format!(
                            "Rails books_invoice_sequences {rails_id} has invalid prefix {raw_prefix:?}; \
                             defaulted to {DEFAULT_INVOICE_PREFIX:?}"
                        ),
                    );
                    DEFAULT_INVOICE_PREFIX.to_owned()
                }
            };

            let next_number = if raw_next_number > 0 {
                raw_next_number
            } else {
                outcome.flag(
                    rails_id,
                    "invalid_next_number_defaulted",
                    format!(
                        "Rails books_invoice_sequences {rails_id} has next_number={raw_next_number} <= 0; \
                         defaulted to 1"
                    ),
                );
                1
            };

            let cn_next_number = if raw_cn_next_number > 0 {
                raw_cn_next_number
            } else {
                outcome.flag(
                    rails_id,
                    "invalid_cn_next_number_defaulted",
                    format!(
                        "Rails books_invoice_sequences {rails_id} has cn_next_number={raw_cn_next_number} <= 0; \
                         defaulted to 1"
                    ),
                );
                1
            };

            let imported = ImportInvoiceSequence {
                prefix: &prefix,
                next_number,
                cn_prefix: DEFAULT_CREDIT_NOTE_PREFIX,
                cn_next_number,
                created_at,
                updated_at,
            };

            let upsert = store_invoices::upsert_imported_sequence(&mut cx.target_tx, cx.company_id, &imported).await?;
            cx.record_id(RAILS_TABLE_INVOICE_SEQUENCES, rails_id, cx.company_id)
                .await?;
            outcome.record_upsert(upsert);

            Ok(outcome)
        })
    }
}
