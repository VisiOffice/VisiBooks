//! Imports Rails `books_contacts` (team-owned rows) into VisiBooks `contacts`,
//! recording `(company_id, "books_contacts", rails_id) -> contact.id` in
//! `import_id_map`.
//!
//! Runs after `books_accounts` (so `default_expense_account_id` maps cleanly)
//! and before `books_journal_entries` and recurring entries so their
//! `contact_id` lookups resolve to real `contacts(id)` rows.
//!
//! Deliberately drops Rails `vendor_settings` and insurance fields (out of
//! scope / not carried over). Carries `ap_owner` (`visibooks` default or
//! `payvy`) for vendor/both contacts; invalid values or `payvy` on a
//! customer-only contact are flagged and defaulted to `visibooks` without
//! aborting the company import.

use chrono::{DateTime, Utc};
use serde_json::{Map, Value};
use sqlx::Row;
use visibooks_domain::ap_ownership::ApOwner;
use visibooks_domain::contact::{
    ContactType, MAX_EMAIL_CHARS, MAX_EXTERNAL_CHARS, MAX_NAME_CHARS, MAX_PHONE_CHARS, MAX_TAX_ID_CHARS,
    normalize_email_recipients, normalize_optional_text,
};
use visibooks_store::contacts::{self, ImportContact, WriteError};

use crate::ImportContext;
use crate::importers::accounts::RAILS_TABLE_ACCOUNTS;
use crate::importers::{BoxFuture, TableImporter};
use crate::report::TableOutcome;

pub const RAILS_TABLE_CONTACTS: &str = "books_contacts";

pub struct ContactsImporter;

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
                    "Rails contact {rails_id} has {field} longer than {max_chars} characters; \
                     imported with {field} cleared"
                ),
            );
            None
        }
    }
}

impl TableImporter for ContactsImporter {
    fn table_name(&self) -> &'static str {
        RAILS_TABLE_CONTACTS
    }

    fn import<'a>(&'a self, cx: &'a mut ImportContext) -> BoxFuture<'a, anyhow::Result<TableOutcome>> {
        Box::pin(async move {
            let mut outcome = TableOutcome::new(RAILS_TABLE_CONTACTS);
            if !cx.rails_table_exists(RAILS_TABLE_CONTACTS).await? {
                return Ok(outcome);
            }

            let has_ap_owner = cx.rails_column_exists(RAILS_TABLE_CONTACTS, "ap_owner").await?;
            let ap_owner_expr = if has_ap_owner {
                "COALESCE(ap_owner, 'visibooks') AS ap_owner"
            } else {
                "'visibooks'::text AS ap_owner"
            };
            let select_sql = format!(
                "SELECT id, name, contact_type, email, email_recipients, phone,
                        billing_address, tax_id, is_1099_eligible,
                        default_expense_account_id, external_source, external_id,
                        archived_at::timestamptz AS archived_at,
                        created_at::timestamptz AS created_at,
                        updated_at::timestamptz AS updated_at,
                        {ap_owner_expr}
                 FROM books_contacts
                 WHERE owner_type = $1 AND owner_id = $2
                 ORDER BY id"
            );

            let rows = sqlx::query(sqlx::AssertSqlSafe(select_sql))
                .bind(cx.rails_owner_type)
                .bind(cx.rails_company_id)
                .fetch_all(&mut *cx.rails_tx)
                .await?;

            if rows.is_empty() {
                return Ok(outcome);
            }

            let existing_map = cx.load_id_map(RAILS_TABLE_CONTACTS).await?;
            let account_map = cx.load_id_map(RAILS_TABLE_ACCOUNTS).await?;

            for row in rows {
                let rails_id: i64 = row.get("id");
                let raw_name: Option<String> = row.get("name");
                let raw_contact_type: i32 = row.get("contact_type");
                let raw_email: Option<String> = row.get("email");
                let raw_recipients: Option<Vec<String>> = row.get("email_recipients");
                let raw_phone: Option<String> = row.get("phone");
                let raw_billing_address: Option<Value> = row.get("billing_address");
                let raw_tax_id: Option<String> = row.get("tax_id");
                let is_1099_eligible: bool = row.get("is_1099_eligible");
                let rails_default_acct_id: Option<i64> = row.get("default_expense_account_id");
                let raw_source: Option<String> = row.get("external_source");
                let raw_external_id: Option<String> = row.get("external_id");
                let archived_at: Option<DateTime<Utc>> = row.get("archived_at");
                let created_at: DateTime<Utc> = row.get("created_at");
                let updated_at: DateTime<Utc> = row.get("updated_at");
                let raw_ap_owner: String = row.get("ap_owner");

                let name = raw_name.as_deref().unwrap_or("").trim();
                let name_len = name.chars().count();
                if name_len == 0 {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "missing_name",
                        format!("Rails contact {rails_id} has no name; skipped"),
                    );
                    continue;
                }
                if name_len > MAX_NAME_CHARS {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "invalid_name",
                        format!("Rails contact {rails_id} name exceeds {MAX_NAME_CHARS} characters; skipped"),
                    );
                    continue;
                }

                let Some(contact_type) = ContactType::from_rails_enum(raw_contact_type) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "unknown_contact_type",
                        format!("Rails contact {rails_id} has unknown contact_type value {raw_contact_type}; skipped"),
                    );
                    continue;
                };

                let email =
                    clean_optional_field(rails_id, raw_email.as_deref(), "email", MAX_EMAIL_CHARS, &mut outcome);
                let phone =
                    clean_optional_field(rails_id, raw_phone.as_deref(), "phone", MAX_PHONE_CHARS, &mut outcome);
                let tax_id = clean_optional_field(
                    rails_id,
                    raw_tax_id.as_deref(),
                    "tax_id",
                    MAX_TAX_ID_CHARS,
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

                let raw_recips = raw_recipients.unwrap_or_default();
                let email_recipients = match normalize_email_recipients(&raw_recips) {
                    Ok(v) => v,
                    Err(_) => {
                        outcome.flag(
                            rails_id,
                            "invalid_email_recipients",
                            format!(
                                "Rails contact {rails_id} has an email_recipient exceeding {MAX_EMAIL_CHARS} \
                                 characters; imported with email_recipients cleared"
                            ),
                        );
                        Vec::new()
                    }
                };

                let billing_address = match raw_billing_address {
                    None | Some(Value::Null) => Value::Object(Map::new()),
                    Some(v @ Value::Object(_)) => v,
                    Some(_) => {
                        outcome.flag(
                            rails_id,
                            "invalid_billing_address",
                            format!(
                                "Rails contact {rails_id} has a non-object billing_address; \
                                 imported with empty object"
                            ),
                        );
                        Value::Object(Map::new())
                    }
                };

                let default_expense_account_id = match rails_default_acct_id {
                    None => None,
                    Some(aid) => match account_map.get(&aid).copied() {
                        Some(uuid) => Some(uuid),
                        None => {
                            outcome.flag(
                                rails_id,
                                "missing_default_expense_account",
                                format!(
                                    "Rails contact {rails_id} references unimported default_expense_account_id \
                                     {aid}; imported with default_expense_account_id cleared"
                                ),
                            );
                            None
                        }
                    },
                };

                let ap_owner = match ApOwner::parse(raw_ap_owner.trim()) {
                    Some(ApOwner::Payvy) if !contact_type.is_vendor() => {
                        outcome.flag(
                            rails_id,
                            "customer_payvy_ap_owner_defaulted",
                            format!(
                                "Rails contact {rails_id} is a customer-only contact with ap_owner='payvy'; \
                                 defaulted to 'visibooks'"
                            ),
                        );
                        ApOwner::Visibooks
                    }
                    Some(owner) => owner,
                    None => {
                        outcome.flag(
                            rails_id,
                            "invalid_ap_owner_defaulted",
                            format!(
                                "Rails contact {rails_id} has unknown ap_owner {raw_ap_owner:?}; \
                                 defaulted to 'visibooks'"
                            ),
                        );
                        ApOwner::Visibooks
                    }
                };

                let existing_id = existing_map.get(&rails_id).copied();
                let res = contacts::import_upsert_in_savepoint(
                    &mut cx.target_tx,
                    cx.company_id,
                    existing_id,
                    ImportContact {
                        name,
                        contact_type,
                        email: email.as_deref(),
                        email_recipients: &email_recipients,
                        phone: phone.as_deref(),
                        billing_address: &billing_address,
                        tax_id: tax_id.as_deref(),
                        is_1099_eligible,
                        default_expense_account_id,
                        source: source.as_deref(),
                        external_id: external_id.as_deref(),
                        archived_at,
                        created_at,
                        updated_at,
                        ap_owner,
                    },
                )
                .await;

                match res {
                    Ok((contact, upsert)) => {
                        cx.record_id(RAILS_TABLE_CONTACTS, rails_id, contact.id).await?;
                        outcome.record_upsert(upsert);
                    }
                    Err(WriteError::DuplicateExternalId) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "duplicate_external_id",
                            format!(
                                "Rails contact {rails_id} collides on (source={source:?}, external_id={external_id:?}) \
                                 with another contact in this company; skipped"
                            ),
                        );
                    }
                    Err(WriteError::Db(err)) => return Err(err),
                }
            }

            Ok(outcome)
        })
    }
}
