//! Imports Rails `books_clearing_settlements` into VisiBooks
//! `clearing_settlements`, recording ID mappings in `import_id_map` under
//! `"books_clearing_settlements"`.
//!
//! - Runs after `imported_transactions` and `payments` (and `vendor_payments`
//!   once #88 lands).
//! - Maps `imported_transaction_id` through `books_imported_transactions` and
//!   `settleable_id` through `books_payments` (or `books_vendor_payments` via
//!   `SEAM(#88)`).
//! - Flags invalid amounts, unknown `settleable_type`, missing references, or
//!   duplicate payment settlements without aborting the batch.

use chrono::{DateTime, Utc};
use sqlx::Row;
use visibooks_domain::Cents;
use visibooks_domain::clearing::PaymentKind;
use visibooks_store::clearing::{self as store_clearing, ImportClearingSettlement, WriteError};

use crate::ImportContext;
use crate::importers::imported_transactions::RAILS_TABLE_IMPORTED_TRANSACTIONS;
use crate::importers::payments::RAILS_TABLE_PAYMENTS;
use crate::importers::{BoxFuture, TableImporter};
use crate::report::TableOutcome;

pub const RAILS_TABLE_CLEARING_SETTLEMENTS: &str = "books_clearing_settlements";
// SEAM(#88): Matches the Rails table name that VendorPaymentsImporter will use.
const RAILS_TABLE_VENDOR_PAYMENTS: &str = "books_vendor_payments";

pub struct ClearingSettlementsImporter;

impl TableImporter for ClearingSettlementsImporter {
    fn table_name(&self) -> &'static str {
        RAILS_TABLE_CLEARING_SETTLEMENTS
    }

    fn import<'a>(&'a self, cx: &'a mut ImportContext) -> BoxFuture<'a, anyhow::Result<TableOutcome>> {
        Box::pin(async move {
            let mut outcome = TableOutcome::new(RAILS_TABLE_CLEARING_SETTLEMENTS);

            if !cx.rails_table_exists(RAILS_TABLE_CLEARING_SETTLEMENTS).await? {
                return Ok(outcome);
            }

            let rows = sqlx::query(
                "SELECT id,
                        imported_transaction_id,
                        settleable_type,
                        settleable_id,
                        amount_cents,
                        created_at::timestamptz AS created_at,
                        updated_at::timestamptz AS updated_at
                 FROM books_clearing_settlements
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

            let txn_map = cx.load_id_map(RAILS_TABLE_IMPORTED_TRANSACTIONS).await?;
            let payment_map = cx.load_id_map(RAILS_TABLE_PAYMENTS).await?;
            let vendor_payment_map = cx.load_id_map(RAILS_TABLE_VENDOR_PAYMENTS).await?;
            let existing_map = cx.load_id_map(RAILS_TABLE_CLEARING_SETTLEMENTS).await?;

            for row in &rows {
                let rails_id: i64 = row.get("id");
                let rails_txn_id: i64 = row.get("imported_transaction_id");
                let settleable_type: String = row.get("settleable_type");
                let rails_settleable_id: i64 = row.get("settleable_id");
                let raw_amount: i64 = row.get("amount_cents");
                let created_at: DateTime<Utc> = row.get("created_at");
                let updated_at: DateTime<Utc> = row.get("updated_at");

                if raw_amount <= 0 {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "invalid_amount",
                        format!(
                            "Rails clearing_settlement {rails_id} has non-positive amount_cents {raw_amount}; skipped"
                        ),
                    );
                    continue;
                }

                let Some(&imported_transaction_id) = txn_map.get(&rails_txn_id) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "imported_transaction_not_imported",
                        format!(
                            "Rails clearing_settlement {rails_id} references imported_transaction {rails_txn_id} which was not imported; skipped"
                        ),
                    );
                    continue;
                };

                let (payment_kind, payment_id, vendor_payment_id) = match settleable_type.as_str() {
                    "Books::Payment" => match payment_map.get(&rails_settleable_id) {
                        Some(&pid) => (PaymentKind::Customer, Some(pid), None),
                        None => {
                            outcome.record_skipped();
                            outcome.flag(
                                rails_id,
                                "payment_not_imported",
                                format!(
                                    "Rails clearing_settlement {rails_id} references Books::Payment {rails_settleable_id} which was not imported; skipped"
                                ),
                            );
                            continue;
                        }
                    },
                    "Books::VendorPayment" => match vendor_payment_map.get(&rails_settleable_id) {
                        Some(&vpid) => (PaymentKind::Vendor, None, Some(vpid)),
                        None => {
                            // SEAM(#88): Once VendorPaymentsImporter lands, mapped
                            // vendor payment rows will import cleanly automatically.
                            outcome.record_skipped();
                            outcome.flag(
                                rails_id,
                                "vendor_payment_not_imported",
                                format!(
                                    "Rails clearing_settlement {rails_id} references Books::VendorPayment {rails_settleable_id} which was not imported; skipped"
                                ),
                            );
                            continue;
                        }
                    },
                    other => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "unknown_settleable_type",
                            format!(
                                "Rails clearing_settlement {rails_id} has unsupported settleable_type {other:?}; skipped"
                            ),
                        );
                        continue;
                    }
                };

                let existing_id = existing_map.get(&rails_id).copied();
                let imp = ImportClearingSettlement {
                    imported_transaction_id,
                    payment_kind,
                    payment_id,
                    vendor_payment_id,
                    amount_cents: Cents(raw_amount),
                    created_at,
                    updated_at,
                };

                match store_clearing::upsert_for_import(&mut cx.target_tx, cx.company_id, existing_id, &imp).await {
                    Ok((new_id, upsert)) => {
                        cx.record_id(RAILS_TABLE_CLEARING_SETTLEMENTS, rails_id, new_id).await?;
                        outcome.record_upsert(upsert);
                    }
                    Err(WriteError::AlreadySettled) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "duplicate_settlement",
                            format!(
                                "Rails clearing_settlement {rails_id} duplicates an already-settled {settleable_type} {rails_settleable_id}; skipped"
                            ),
                        );
                    }
                    Err(WriteError::Db(e)) => return Err(e),
                }
            }

            Ok(outcome)
        })
    }
}
