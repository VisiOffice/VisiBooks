//! Imports learned vendor sender addresses from Rails
//! `books_contacts.vendor_settings->'sender_addresses'` into VisiBooks
//! `contact_sender_addresses` (#101).
//!
//! Runs after `books_contacts` so every contact id resolves through
//! `import_id_map`. Idempotent and safe to rerun. Malformed entries or entries
//! on customer-only contacts are flagged and skipped without aborting the
//! company import.

use std::collections::HashSet;

use serde_json::Value;
use sqlx::Row;
use visibooks_domain::contact::ContactType;
use visibooks_domain::sender_resolution::normalize_sender_address;
use visibooks_store::sender_resolution;

use crate::ImportContext;
use crate::importers::contacts::RAILS_TABLE_CONTACTS;
use crate::importers::{BoxFuture, TableImporter};
use crate::report::TableOutcome;

pub const RAILS_TABLE_SENDER_ADDRESSES: &str = "books_contact_sender_addresses";

pub struct ContactSenderAddressesImporter;

impl TableImporter for ContactSenderAddressesImporter {
    fn table_name(&self) -> &'static str {
        RAILS_TABLE_SENDER_ADDRESSES
    }

    fn import<'a>(&'a self, cx: &'a mut ImportContext) -> BoxFuture<'a, anyhow::Result<TableOutcome>> {
        Box::pin(async move {
            let mut outcome = TableOutcome::new(RAILS_TABLE_SENDER_ADDRESSES);
            if !cx.rails_table_exists(RAILS_TABLE_CONTACTS).await? {
                return Ok(outcome);
            }
            if !cx.rails_column_exists(RAILS_TABLE_CONTACTS, "vendor_settings").await? {
                return Ok(outcome);
            }

            let rows = sqlx::query(
                "SELECT id, contact_type, vendor_settings
                 FROM books_contacts
                 WHERE owner_type = $1
                   AND owner_id = $2
                   AND vendor_settings IS NOT NULL
                   AND vendor_settings ? 'sender_addresses'
                 ORDER BY id",
            )
            .bind(cx.rails_owner_type)
            .bind(cx.rails_company_id)
            .fetch_all(&mut *cx.rails_tx)
            .await?;

            if rows.is_empty() {
                return Ok(outcome);
            }

            let contact_map = cx.load_id_map(RAILS_TABLE_CONTACTS).await?;

            for row in rows {
                let rails_id: i64 = row.get("id");
                let raw_contact_type: i32 = row.get("contact_type");
                let vendor_settings: Value = row.get("vendor_settings");

                let Some(raw_list) = vendor_settings.get("sender_addresses") else {
                    continue;
                };
                if raw_list.is_null() {
                    continue;
                }
                let Some(entries) = raw_list.as_array() else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "invalid_sender_addresses",
                        format!("Rails contact {rails_id} has non-array vendor_settings.sender_addresses; skipped"),
                    );
                    continue;
                };
                if entries.is_empty() {
                    continue;
                }

                let Some(&contact_id) = contact_map.get(&rails_id) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "missing_contact",
                        format!(
                            "Rails contact {rails_id} was not imported; skipped {} learned sender address(es)",
                            entries.len()
                        ),
                    );
                    continue;
                };

                let contact_type = ContactType::from_rails_enum(raw_contact_type);
                if !contact_type.is_some_and(ContactType::is_vendor) {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "customer_sender_addresses_skipped",
                        format!(
                            "Rails contact {rails_id} is not a vendor/both contact; skipped {} learned sender address(es)",
                            entries.len()
                        ),
                    );
                    continue;
                }

                let mut seen_for_contact = HashSet::new();
                for entry in entries {
                    let Some(raw_addr) = entry.as_str() else {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "invalid_sender_address",
                            format!(
                                "Rails contact {rails_id} has non-string entry in vendor_settings.sender_addresses; skipped"
                            ),
                        );
                        continue;
                    };

                    let Some(normalized) = normalize_sender_address(raw_addr) else {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "invalid_sender_address",
                            format!("Rails contact {rails_id} has invalid sender address {raw_addr:?}; skipped"),
                        );
                        continue;
                    };

                    if !seen_for_contact.insert(normalized.clone()) {
                        continue;
                    }

                    let upsert = sender_resolution::import_upsert_learned_address(
                        &mut cx.target_tx,
                        cx.company_id,
                        contact_id,
                        &normalized,
                        cx.now,
                    )
                    .await?;
                    outcome.record_upsert(upsert);
                }
            }

            Ok(outcome)
        })
    }
}
