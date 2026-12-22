//! Imports Rails `books_payvy_receipts` (team-owned rows) into VisiBooks
//! `payvy_receipts`, mapping:
//! - `kind = 'bill'` -> `'bill'`, resolving `resource_id` via `books_bills`
//! - `kind = 'payment'` -> `'vendor_payment'`, resolving `resource_id` via
//!   `books_vendor_payments` (ready for #96)
//! - `bank_account_id` -> resolved via `books_accounts`
//!
//! Records ID mappings in `import_id_map` under `"books_payvy_receipts"`.
//! Invalid or colliding rows are flagged and skipped without aborting the
//! import.

use chrono::{DateTime, Utc};
use sqlx::Row;
use visibooks_domain::payvy::{self as domain_payvy, PayvyReceiptKind};
use visibooks_store::payvy::{self as store_payvy, ImportPayvyReceipt, PayvyStoreError};

use crate::ImportContext;
use crate::importers::accounts::RAILS_TABLE_ACCOUNTS;
use crate::importers::bills::RAILS_TABLE_BILLS;
use crate::importers::vendor_payments::RAILS_TABLE_VENDOR_PAYMENTS;
use crate::importers::{BoxFuture, TableImporter};
use crate::report::TableOutcome;

pub const RAILS_TABLE_PAYVY_RECEIPTS: &str = "books_payvy_receipts";

pub struct PayvyReceiptsImporter;

impl TableImporter for PayvyReceiptsImporter {
    fn table_name(&self) -> &'static str {
        RAILS_TABLE_PAYVY_RECEIPTS
    }

    fn import<'a>(&'a self, cx: &'a mut ImportContext) -> BoxFuture<'a, anyhow::Result<TableOutcome>> {
        Box::pin(async move {
            let mut outcome = TableOutcome::new(RAILS_TABLE_PAYVY_RECEIPTS);
            if !cx.rails_table_exists(RAILS_TABLE_PAYVY_RECEIPTS).await? {
                return Ok(outcome);
            }

            let rows = sqlx::query(
                "SELECT id,
                        kind,
                        external_id,
                        body_hash,
                        resource_id,
                        bank_account_id,
                        created_at::timestamptz AS created_at,
                        updated_at::timestamptz AS updated_at
                 FROM books_payvy_receipts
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

            let existing_map = cx.load_id_map(RAILS_TABLE_PAYVY_RECEIPTS).await?;
            let bill_map = cx.load_id_map(RAILS_TABLE_BILLS).await?;
            let vendor_payment_map = cx.load_id_map(RAILS_TABLE_VENDOR_PAYMENTS).await?;
            let account_map = cx.load_id_map(RAILS_TABLE_ACCOUNTS).await?;

            for row in rows {
                let rails_id: i64 = row.get("id");
                let raw_kind: String = row.get("kind");
                let raw_external_id: String = row.get("external_id");
                let raw_body_hash: String = row.get("body_hash");
                let raw_resource_id: Option<i64> = row.get("resource_id");
                let raw_bank_account_id: Option<i64> = row.get("bank_account_id");
                let created_at: DateTime<Utc> = row.get("created_at");
                let updated_at: DateTime<Utc> = row.get("updated_at");

                let Some(kind) = PayvyReceiptKind::from_rails_kind(raw_kind.trim()) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "unknown_kind",
                        format!("Rails payvy receipt {rails_id} has unsupported kind {raw_kind:?}; skipped"),
                    );
                    continue;
                };

                let external_id = match domain_payvy::validate_external_id(raw_external_id.trim()) {
                    Ok(valid) => valid,
                    Err(_) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "invalid_external_id",
                            format!(
                                "Rails payvy receipt {rails_id} has invalid external_id {raw_external_id:?}; skipped"
                            ),
                        );
                        continue;
                    }
                };

                let Some(body_hash) = domain_payvy::normalize_body_hash(&raw_body_hash) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "invalid_body_hash",
                        format!("Rails payvy receipt {rails_id} has invalid SHA-256 body_hash; skipped"),
                    );
                    continue;
                };

                let resource_id = match raw_resource_id {
                    Some(rid) => {
                        let mapped = match kind {
                            PayvyReceiptKind::Bill => bill_map.get(&rid).copied(),
                            PayvyReceiptKind::VendorPayment => vendor_payment_map.get(&rid).copied(),
                        };
                        let Some(target_id) = mapped else {
                            outcome.record_skipped();
                            outcome.flag(
                                rails_id,
                                "missing_resource",
                                format!(
                                    "Rails payvy receipt {rails_id} ({kind}) references unimported resource_id {rid}; skipped"
                                ),
                            );
                            continue;
                        };
                        Some(target_id)
                    }
                    None => {
                        outcome.flag(
                            rails_id,
                            "null_resource_id",
                            format!("Rails payvy receipt {rails_id} has null resource_id; imported without link"),
                        );
                        None
                    }
                };

                let bank_account_id = match raw_bank_account_id {
                    Some(aid) => match account_map.get(&aid).copied() {
                        Some(target_acct) => Some(target_acct),
                        None => {
                            outcome.flag(
                                rails_id,
                                "missing_bank_account",
                                format!(
                                    "Rails payvy receipt {rails_id} references unimported bank_account_id {aid}; cleared"
                                ),
                            );
                            None
                        }
                    },
                    None => None,
                };

                let existing_id = existing_map.get(&rails_id).copied();
                let imported = ImportPayvyReceipt {
                    kind,
                    external_id,
                    body_hash: &body_hash,
                    resource_id,
                    bank_account_id,
                    created_at,
                    updated_at,
                };

                match store_payvy::upsert_for_import(&mut cx.target_tx, cx.company_id, existing_id, &imported).await {
                    Ok((stored, upsert)) => {
                        cx.record_id(RAILS_TABLE_PAYVY_RECEIPTS, rails_id, stored.id).await?;
                        outcome.record_upsert(upsert);
                    }
                    Err(PayvyStoreError::DuplicateKey) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "duplicate_key",
                            format!(
                                "Rails payvy receipt {rails_id} collides on ({kind}, {external_id:?}); skipped"
                            ),
                        );
                    }
                    Err(PayvyStoreError::DuplicateResource) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "duplicate_resource",
                            format!(
                                "Rails payvy receipt {rails_id} collides on ({kind}, resource_id); skipped"
                            ),
                        );
                    }
                    Err(err) => return Err(anyhow::anyhow!(err)),
                }
            }

            Ok(outcome)
        })
    }
}
