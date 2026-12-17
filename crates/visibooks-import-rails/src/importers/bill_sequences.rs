//! Imports Rails `books_bill_sequences` (team-owned rows) into VisiBooks
//! `bill_sequences`, preserving `prefix`, `next_number`, and debit-note
//! `dn_next_number`, and recording the ID mapping in `import_id_map` under
//! `"books_bill_sequences"`.

use chrono::{DateTime, Utc};
use sqlx::Row;
use visibooks_domain::bill::{DEFAULT_BILL_PREFIX, DEFAULT_DEBIT_NOTE_PREFIX, MAX_SEQUENCE_PREFIX_CHARS};
use visibooks_store::bills::{self as store_bills, ImportBillSequence};

use crate::ImportContext;
use crate::importers::{BoxFuture, TableImporter};
use crate::report::TableOutcome;

pub const RAILS_TABLE_BILL_SEQUENCES: &str = "books_bill_sequences";

pub struct BillSequencesImporter;

impl TableImporter for BillSequencesImporter {
    fn table_name(&self) -> &'static str {
        RAILS_TABLE_BILL_SEQUENCES
    }

    fn import<'a>(&'a self, cx: &'a mut ImportContext) -> BoxFuture<'a, anyhow::Result<TableOutcome>> {
        Box::pin(async move {
            let mut outcome = TableOutcome::new(RAILS_TABLE_BILL_SEQUENCES);
            if !cx.rails_table_exists(RAILS_TABLE_BILL_SEQUENCES).await? {
                return Ok(outcome);
            }

            let rows = sqlx::query(
                "SELECT id,
                        prefix,
                        next_number,
                        dn_next_number,
                        created_at::timestamptz AS created_at,
                        updated_at::timestamptz AS updated_at
                 FROM books_bill_sequences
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
                        "Rails books_bill_sequences row {extra_id} is a duplicate for {} {}; skipped",
                        cx.rails_owner_type, cx.rails_company_id
                    ),
                );
            }

            let rails_id: i64 = row.get("id");
            let raw_prefix: Option<String> = row.get("prefix");
            let raw_next_number: i32 = row.get("next_number");
            let raw_dn_next_number: i32 = row.get("dn_next_number");
            let created_at: DateTime<Utc> = row.get("created_at");
            let updated_at: DateTime<Utc> = row.get("updated_at");

            let prefix = match raw_prefix.as_deref().map(str::trim) {
                Some(p) if !p.is_empty() && p.chars().count() <= MAX_SEQUENCE_PREFIX_CHARS => p.to_owned(),
                _ => {
                    outcome.flag(
                        rails_id,
                        "invalid_prefix_defaulted",
                        format!(
                            "Rails books_bill_sequences {rails_id} has invalid prefix {raw_prefix:?}; \
                             defaulted to {DEFAULT_BILL_PREFIX:?}"
                        ),
                    );
                    DEFAULT_BILL_PREFIX.to_owned()
                }
            };

            let next_number = if raw_next_number > 0 {
                raw_next_number
            } else {
                outcome.flag(
                    rails_id,
                    "invalid_next_number_defaulted",
                    format!(
                        "Rails books_bill_sequences {rails_id} has next_number={raw_next_number} <= 0; \
                         defaulted to 1"
                    ),
                );
                1
            };

            let dn_next_number = if raw_dn_next_number > 0 {
                raw_dn_next_number
            } else {
                outcome.flag(
                    rails_id,
                    "invalid_dn_next_number_defaulted",
                    format!(
                        "Rails books_bill_sequences {rails_id} has dn_next_number={raw_dn_next_number} <= 0; \
                         defaulted to 1"
                    ),
                );
                1
            };

            let imported = ImportBillSequence {
                prefix: &prefix,
                next_number,
                dn_prefix: DEFAULT_DEBIT_NOTE_PREFIX,
                dn_next_number,
                created_at,
                updated_at,
            };

            let upsert = store_bills::upsert_imported_sequence(&mut cx.target_tx, cx.company_id, &imported).await?;
            cx.record_id(RAILS_TABLE_BILL_SEQUENCES, rails_id, cx.company_id)
                .await?;
            outcome.record_upsert(upsert);

            Ok(outcome)
        })
    }
}
