//! Imports Rails `books_settings` for a company into VisiBooks
//! `company_settings` (and `inbox_tokens` when `inbox_token` is plaintext),
//! mapping `agents_paused_by_id` through `import_id_map` and flagging any
//! invalid basis, unresolved user reference, or Rails-encrypted inbox token
//! rather than silently corrupting data or aborting.

use chrono::{DateTime, NaiveDate, Utc};
use serde_json::Value;
use sqlx::Row;
use visibooks_domain::ap_ownership::validate_imported_inbound_address;
use visibooks_domain::settings::AccountingBasis;
use visibooks_domain::stripe_connect::{default_accepted_payment_methods, sanitize_imported_payment_methods};
use visibooks_store::import::UpsertOutcome;
use visibooks_store::settings::{self, ImportSettings, InboxTokenError};
use visibooks_store::stripe_connect as store_stripe_connect;

use crate::ImportContext;
use crate::importers::accounts::RAILS_TABLE_ACCOUNTS;
use crate::importers::people::RAILS_TABLE_USERS;
use crate::importers::{BoxFuture, TableImporter};
use crate::report::TableOutcome;

pub const RAILS_TABLE_BOOKS_SETTINGS: &str = "books_settings";

/// Detects Rails ActiveRecord::Encryption JSON envelopes (`{"p":"...","h":{...}}`).
fn looks_like_active_record_encrypted(raw: &str) -> bool {
    let trimmed = raw.trim();
    if !trimmed.starts_with('{') || !trimmed.ends_with('}') {
        return false;
    }
    let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed) else {
        return false;
    };
    val.as_object()
        .is_some_and(|obj| obj.contains_key("p") && obj.contains_key("h"))
}

fn combine_upsert(settings: UpsertOutcome, token: Option<UpsertOutcome>) -> UpsertOutcome {
    match (settings, token) {
        (UpsertOutcome::Inserted, _) => UpsertOutcome::Inserted,
        (UpsertOutcome::Updated, _) => UpsertOutcome::Updated,
        (UpsertOutcome::Unchanged, Some(UpsertOutcome::Inserted | UpsertOutcome::Updated)) => UpsertOutcome::Updated,
        (UpsertOutcome::Unchanged, _) => UpsertOutcome::Unchanged,
    }
}

pub struct SettingsImporter;

impl TableImporter for SettingsImporter {
    fn table_name(&self) -> &'static str {
        RAILS_TABLE_BOOKS_SETTINGS
    }

    fn import<'a>(&'a self, cx: &'a mut ImportContext) -> BoxFuture<'a, anyhow::Result<TableOutcome>> {
        Box::pin(async move {
            let mut outcome = TableOutcome::new(RAILS_TABLE_BOOKS_SETTINGS);

            if !cx.rails_table_exists(RAILS_TABLE_BOOKS_SETTINGS).await? {
                return Ok(outcome);
            }

            let has_default_gain_loss = cx
                .rails_column_exists(RAILS_TABLE_BOOKS_SETTINGS, "default_gain_loss_account_id")
                .await?;
            let has_payment_clearing = cx
                .rails_column_exists(RAILS_TABLE_BOOKS_SETTINGS, "payment_clearing_account_id")
                .await?;
            let has_auto_send_on_post = cx
                .rails_column_exists(RAILS_TABLE_BOOKS_SETTINGS, "auto_send_on_post")
                .await?;
            let has_processing_fee = cx
                .rails_column_exists(RAILS_TABLE_BOOKS_SETTINGS, "processing_fee_account_id")
                .await?;
            let has_stripe_account_id = cx
                .rails_column_exists(RAILS_TABLE_BOOKS_SETTINGS, "stripe_connect_account_id")
                .await?;
            let has_stripe_onboarded_at = cx
                .rails_column_exists(RAILS_TABLE_BOOKS_SETTINGS, "stripe_connect_onboarded_at")
                .await?;
            let has_online_payments_enabled = cx
                .rails_column_exists(RAILS_TABLE_BOOKS_SETTINGS, "online_payments_enabled")
                .await?;
            let has_accepted_payment_methods = cx
                .rails_column_exists(RAILS_TABLE_BOOKS_SETTINGS, "accepted_payment_methods")
                .await?;
            let has_payvy_inbound_address = cx
                .rails_column_exists(RAILS_TABLE_BOOKS_SETTINGS, "payvy_inbound_address")
                .await?;
            let gain_loss_expr = if has_default_gain_loss {
                "default_gain_loss_account_id"
            } else {
                "NULL::bigint AS default_gain_loss_account_id"
            };
            let clearing_expr = if has_payment_clearing {
                "payment_clearing_account_id"
            } else {
                "NULL::bigint AS payment_clearing_account_id"
            };
            let auto_send_expr = if has_auto_send_on_post {
                "COALESCE(auto_send_on_post, false) AS auto_send_on_post"
            } else {
                "false AS auto_send_on_post"
            };
            let processing_fee_expr = if has_processing_fee {
                "processing_fee_account_id"
            } else {
                "NULL::bigint AS processing_fee_account_id"
            };
            let stripe_account_expr = if has_stripe_account_id {
                "stripe_connect_account_id"
            } else {
                "NULL::text AS stripe_connect_account_id"
            };
            let stripe_onboarded_expr = if has_stripe_onboarded_at {
                "stripe_connect_onboarded_at::timestamptz AS stripe_connect_onboarded_at"
            } else {
                "NULL::timestamptz AS stripe_connect_onboarded_at"
            };
            let online_payments_expr = if has_online_payments_enabled {
                "COALESCE(online_payments_enabled, false) AS online_payments_enabled"
            } else {
                "false AS online_payments_enabled"
            };
            let accepted_methods_expr = if has_accepted_payment_methods {
                "accepted_payment_methods"
            } else {
                "'[\"card\"]'::jsonb AS accepted_payment_methods"
            };
            let payvy_inbound_expr = if has_payvy_inbound_address {
                "payvy_inbound_address"
            } else {
                "NULL::text AS payvy_inbound_address"
            };
            let select_sql = format!(
                "SELECT id,
                        default_basis,
                        books_kept_elsewhere,
                        ai_enabled,
                        ai_categorization_enabled,
                        ai_narratives_enabled,
                        agents_paused_at::timestamptz AS agents_paused_at,
                        agents_paused_by_id,
                        segmentation_enabled,
                        require_full_classification,
                        ledger_start_date,
                        {gain_loss_expr},
                        {clearing_expr},
                        {auto_send_expr},
                        {processing_fee_expr},
                        {stripe_account_expr},
                        {stripe_onboarded_expr},
                        {online_payments_expr},
                        {accepted_methods_expr},
                        {payvy_inbound_expr},
                        inbox_token,
                        created_at::timestamptz AS created_at,
                        updated_at::timestamptz AS updated_at
                 FROM books_settings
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

            let mut iter = rows.into_iter();
            let row = iter.next().expect("checked non-empty");

            for extra in iter {
                let extra_id: i64 = extra.get("id");
                outcome.record_skipped();
                outcome.flag(
                    extra_id,
                    "duplicate_settings_row",
                    format!(
                        "Rails books_settings row {extra_id} is a duplicate for {} {}; skipped",
                        cx.rails_owner_type, cx.rails_company_id
                    ),
                );
            }

            let rails_id: i64 = row.get("id");
            let raw_basis: String = row.get("default_basis");
            let books_kept_elsewhere: bool = row.get("books_kept_elsewhere");
            let ai_enabled: bool = row.get("ai_enabled");
            let ai_categorization_enabled: bool = row.get("ai_categorization_enabled");
            let ai_narratives_enabled: bool = row.get("ai_narratives_enabled");
            let agents_paused_at: Option<DateTime<Utc>> = row.get("agents_paused_at");
            let agents_paused_by_id: Option<i64> = row.get("agents_paused_by_id");
            let segmentation_enabled: bool = row.get("segmentation_enabled");
            let require_full_classification: bool = row.get("require_full_classification");
            let ledger_start_date: Option<NaiveDate> = row.get("ledger_start_date");
            let rails_default_gain_loss_account_id: Option<i64> = row.get("default_gain_loss_account_id");
            let rails_payment_clearing_account_id: Option<i64> = row.get("payment_clearing_account_id");
            let auto_send_on_post: bool = row.get("auto_send_on_post");
            let rails_processing_fee_account_id: Option<i64> = row.get("processing_fee_account_id");
            let raw_stripe_connect_account_id: Option<String> = row.get("stripe_connect_account_id");
            let mut stripe_connect_onboarded_at: Option<DateTime<Utc>> = row.get("stripe_connect_onboarded_at");
            let mut online_payments_enabled: bool = row.get("online_payments_enabled");
            let raw_accepted_payment_methods: Option<Value> = row.get("accepted_payment_methods");
            let raw_payvy_inbound_address: Option<String> = row.get("payvy_inbound_address");
            let raw_inbox_token: Option<String> = row.get("inbox_token");
            let created_at: DateTime<Utc> = row.get("created_at");
            let updated_at: DateTime<Utc> = row.get("updated_at");

            let default_basis = match AccountingBasis::parse(&raw_basis) {
                Some(b) => b,
                None => {
                    outcome.flag(
                        rails_id,
                        "invalid_default_basis_defaulted",
                        format!("Rails default_basis {raw_basis:?} is not 'accrual' or 'cash'; defaulted to 'accrual'"),
                    );
                    AccountingBasis::Accrual
                }
            };

            let agents_paused = agents_paused_at.is_some();
            let agents_paused_by = match (agents_paused_at, agents_paused_by_id) {
                (Some(_), Some(rails_uid)) => match cx.lookup_id(RAILS_TABLE_USERS, rails_uid).await? {
                    Some(person_id) => Some(person_id),
                    None => {
                        outcome.flag(
                            rails_id,
                            "missing_agents_paused_by",
                            format!(
                                "Rails books_settings {rails_id} has agents_paused_by_id={rails_uid} \
                                 which was not found in imported users; kept agents_paused=true with paused_by cleared"
                            ),
                        );
                        None
                    }
                },
                (None, Some(rails_uid)) => {
                    outcome.flag(
                        rails_id,
                        "dangling_agents_paused_by",
                        format!(
                            "Rails books_settings {rails_id} has agents_paused_by_id={rails_uid} \
                             without agents_paused_at; cleared paused_by"
                        ),
                    );
                    None
                }
                _ => None,
            };

            let default_gain_loss_account_id = match rails_default_gain_loss_account_id {
                None => None,
                Some(rails_acct_id) => match cx.lookup_id(RAILS_TABLE_ACCOUNTS, rails_acct_id).await? {
                    Some(account_id) => Some(account_id),
                    None => {
                        outcome.flag(
                            rails_id,
                            "missing_default_gain_loss_account",
                            format!(
                                "Rails books_settings {rails_id} has default_gain_loss_account_id={rails_acct_id} \
                                 which was not found in imported accounts; cleared"
                            ),
                        );
                        None
                    }
                },
            };

            let payment_clearing_account_id = match rails_payment_clearing_account_id {
                None => None,
                Some(rails_acct_id) => match cx.lookup_id(RAILS_TABLE_ACCOUNTS, rails_acct_id).await? {
                    Some(account_id) => Some(account_id),
                    None => {
                        outcome.flag(
                            rails_id,
                            "missing_payment_clearing_account",
                            format!(
                                "Rails books_settings {rails_id} has payment_clearing_account_id={rails_acct_id} \
                                 which was not found in imported accounts; cleared"
                            ),
                        );
                        None
                    }
                },
            };

            let processing_fee_account_id = match rails_processing_fee_account_id {
                None => None,
                Some(rails_acct_id) => match cx.lookup_id(RAILS_TABLE_ACCOUNTS, rails_acct_id).await? {
                    Some(account_id) => Some(account_id),
                    None => {
                        outcome.flag(
                            rails_id,
                            "missing_processing_fee_account",
                            format!(
                                "Rails books_settings {rails_id} has processing_fee_account_id={rails_acct_id} \
                                 which was not found in imported accounts; cleared"
                            ),
                        );
                        None
                    }
                },
            };

            let mut stripe_connect_account_id = raw_stripe_connect_account_id
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty());

            if let Some(ref acct_id) = stripe_connect_account_id
                && let Some(owner_company_id) =
                    store_stripe_connect::company_for_account_id(&mut cx.target_tx, acct_id).await?
                && owner_company_id != cx.company_id
            {
                outcome.flag(
                    rails_id,
                    "duplicate_stripe_connect_account_id",
                    format!(
                        "Rails books_settings {rails_id} has stripe_connect_account_id={acct_id:?} \
                         which is already linked to another company; cleared Stripe Connect settings"
                    ),
                );
                stripe_connect_account_id = None;
                stripe_connect_onboarded_at = None;
                online_payments_enabled = false;
            }

            if stripe_connect_account_id.is_none() {
                if stripe_connect_onboarded_at.is_some() {
                    outcome.flag(
                        rails_id,
                        "dangling_stripe_connect_onboarded_at",
                        format!(
                            "Rails books_settings {rails_id} has stripe_connect_onboarded_at without \
                             stripe_connect_account_id; cleared onboarded_at"
                        ),
                    );
                    stripe_connect_onboarded_at = None;
                }
                if online_payments_enabled {
                    outcome.flag(
                        rails_id,
                        "online_payments_without_stripe_account",
                        format!(
                            "Rails books_settings {rails_id} has online_payments_enabled=true without \
                             stripe_connect_account_id; defaulted online_payments_enabled to false"
                        ),
                    );
                    online_payments_enabled = false;
                }
            }

            let accepted_payment_methods = match raw_accepted_payment_methods {
                Some(Value::Array(items)) => {
                    let mut raw_strs = Vec::with_capacity(items.len());
                    let mut had_non_string = false;
                    for item in items {
                        if let Some(s) = item.as_str() {
                            raw_strs.push(s.to_owned());
                        } else {
                            had_non_string = true;
                        }
                    }
                    let (sanitized, had_invalid) = sanitize_imported_payment_methods(&raw_strs);
                    if had_non_string || had_invalid {
                        outcome.flag(
                            rails_id,
                            "invalid_accepted_payment_methods",
                            format!(
                                "Rails books_settings {rails_id} had invalid or empty accepted_payment_methods; \
                                 normalized to {:?}",
                                sanitized.iter().map(|m| m.as_str()).collect::<Vec<_>>()
                            ),
                        );
                    }
                    sanitized
                }
                None => default_accepted_payment_methods(),
                Some(_) => {
                    outcome.flag(
                        rails_id,
                        "invalid_accepted_payment_methods",
                        format!(
                            "Rails books_settings {rails_id} had non-array accepted_payment_methods; \
                             defaulted to [\"card\"]"
                        ),
                    );
                    default_accepted_payment_methods()
                }
            };

            let payvy_inbound_address = match validate_imported_inbound_address(raw_payvy_inbound_address.as_deref()) {
                Ok(addr) => addr,
                Err(_) => {
                    outcome.flag(
                        rails_id,
                        "invalid_payvy_inbound_address",
                        format!(
                            "Rails books_settings {rails_id} has invalid payvy_inbound_address {:?}; \
                             cleared on import",
                            raw_payvy_inbound_address
                        ),
                    );
                    None
                }
            };

            let imported = ImportSettings {
                default_basis,
                books_kept_elsewhere,
                ai_enabled,
                ai_categorization_enabled,
                ai_narratives_enabled,
                agents_paused,
                agents_paused_by,
                agents_paused_at,
                segmentation_enabled,
                require_full_classification,
                ledger_start_date,
                default_gain_loss_account_id,
                payment_clearing_account_id,
                auto_send_on_post,
                processing_fee_account_id,
                stripe_connect_account_id,
                stripe_connect_onboarded_at,
                online_payments_enabled,
                accepted_payment_methods,
                payvy_inbound_address,
                created_at,
                updated_at,
            };

            let settings_upsert =
                settings::upsert_imported_settings(&mut cx.target_tx, cx.company_id, &imported).await?;
            cx.record_id(RAILS_TABLE_BOOKS_SETTINGS, rails_id, cx.company_id)
                .await?;

            let mut token_upsert = None;
            if let Some(raw_token) = raw_inbox_token.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                if looks_like_active_record_encrypted(raw_token) {
                    outcome.flag(
                        rails_id,
                        "encrypted_inbox_token_not_imported",
                        "Rails inbox_token is encrypted with ActiveRecord::Encryption and cannot be \
                         decrypted here; create a new address with inbox_address.create after import",
                    );
                } else {
                    match settings::upsert_imported_inbox_token(
                        &mut cx.target_tx,
                        cx.company_id,
                        raw_token,
                        created_at,
                        cx.now,
                    )
                    .await
                    {
                        Ok(u) => token_upsert = Some(u),
                        Err(InboxTokenError::DuplicateHash) => {
                            outcome.flag(
                                rails_id,
                                "duplicate_inbox_token",
                                "Rails inbox_token conflicts with a token already assigned to another company; skipped",
                            );
                        }
                        Err(e) => return Err(e.into()),
                    }
                }
            }

            outcome.record_upsert(combine_upsert(settings_upsert, token_upsert));
            Ok(outcome)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_rails_active_record_encryption_payloads() {
        let encrypted = r#"{"p":"abc123","h":{"iv":"xyz","at":"tag"}}"#;
        assert!(looks_like_active_record_encrypted(encrypted));
        assert!(!looks_like_active_record_encrypted("plain-urlsafe-token-123"));
        assert!(!looks_like_active_record_encrypted("{not json}"));
        assert!(!looks_like_active_record_encrypted(r#"{"other": 1}"#));
    }

    #[test]
    fn combines_settings_and_token_upsert_outcomes() {
        assert_eq!(
            combine_upsert(UpsertOutcome::Inserted, Some(UpsertOutcome::Inserted)),
            UpsertOutcome::Inserted
        );
        assert_eq!(
            combine_upsert(UpsertOutcome::Unchanged, Some(UpsertOutcome::Unchanged)),
            UpsertOutcome::Unchanged
        );
        assert_eq!(
            combine_upsert(UpsertOutcome::Unchanged, Some(UpsertOutcome::Updated)),
            UpsertOutcome::Updated
        );
        assert_eq!(
            combine_upsert(UpsertOutcome::Unchanged, Some(UpsertOutcome::Inserted)),
            UpsertOutcome::Updated
        );
        assert_eq!(combine_upsert(UpsertOutcome::Updated, None), UpsertOutcome::Updated);
    }
}
