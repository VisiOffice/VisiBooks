//! Imports Rails `books_connections` and `books_feed_accounts` (team-owned)
//! into VisiBooks `connections` and `feed_accounts`.
//!
//! - Credentials are NEVER read or imported; credentialed providers (`mercury`,
//!   `ramp`, `stripe_balance`) are flagged with `"credentials_not_imported"`
//!   reminding operators to re-enter credentials at cutover.
//! - Retired/unsupported Rails providers (`plaid`, `teller`, `rentvine`) are
//!   skipped with an `"unsupported_provider"` flag, and their child feed
//!   accounts are skipped with `"connection_not_imported"`.
//! - Bad rows are flagged and skipped without aborting the company import.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::Row;
use visibooks_domain::Cents;
use visibooks_domain::connection::{self as domain_conn, ConnectionStatus, FeedAccountKind, Provider};
use visibooks_store::accounts;
use visibooks_store::connections::{self, ImportConnection, ImportFeedAccount, WriteError};

use crate::ImportContext;
use crate::importers::accounts::RAILS_TABLE_ACCOUNTS;
use crate::importers::{BoxFuture, TableImporter};
use crate::report::TableOutcome;

pub const RAILS_TABLE_CONNECTIONS: &str = "books_connections";
pub const RAILS_TABLE_FEED_ACCOUNTS: &str = "books_feed_accounts";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RailsProvider {
    Supported(Provider),
    Unsupported(&'static str),
    Unknown(i32),
}

/// Translates Rails `Books::Connection.providers`:
/// `{ plaid: 0, teller: 1 (retired), stripe: 2, csv: 3, mercury: 4, ramp: 5, stripe_bal_txn: 6, rentvine: 7 }`.
fn translate_provider(raw: i32) -> RailsProvider {
    match raw {
        0 => RailsProvider::Unsupported("plaid"),
        1 => RailsProvider::Unsupported("teller"),
        2 => RailsProvider::Supported(Provider::StripeFc),
        3 => RailsProvider::Supported(Provider::Csv),
        4 => RailsProvider::Supported(Provider::Mercury),
        5 => RailsProvider::Supported(Provider::Ramp),
        6 => RailsProvider::Supported(Provider::StripeBalance),
        7 => RailsProvider::Unsupported("rentvine"),
        other => RailsProvider::Unknown(other),
    }
}

/// Translates Rails `Books::Connection.statuses`:
/// `{ active: 0, disabled: 1, error: 2, pending_data: 3 }`.
fn translate_status(raw: i32) -> Option<ConnectionStatus> {
    Some(match raw {
        0 => ConnectionStatus::Active,
        1 => ConnectionStatus::Disabled,
        2 => ConnectionStatus::Error,
        3 => ConnectionStatus::PendingData,
        _ => return None,
    })
}

/// Translates Rails `Books::FeedAccount.kinds`: `{ bank: 0, credit_card: 1 }`.
fn translate_kind(raw: i32) -> Option<FeedAccountKind> {
    Some(match raw {
        0 => FeedAccountKind::Bank,
        1 => FeedAccountKind::CreditCard,
        _ => return None,
    })
}

fn extract_features(raw: Option<Value>) -> (BTreeMap<String, bool>, Vec<String>) {
    let mut out = BTreeMap::new();
    let mut dropped = Vec::new();
    let Some(Value::Object(map)) = raw else {
        return (out, dropped);
    };
    for (k, v) in map {
        match v.as_bool() {
            Some(b) => {
                out.insert(k, b);
            }
            None => dropped.push(k),
        }
    }
    (out, dropped)
}

pub struct ConnectionsImporter;

impl TableImporter for ConnectionsImporter {
    fn table_name(&self) -> &'static str {
        RAILS_TABLE_CONNECTIONS
    }

    fn import<'a>(&'a self, cx: &'a mut ImportContext) -> BoxFuture<'a, anyhow::Result<TableOutcome>> {
        Box::pin(async move {
            let mut outcome = TableOutcome::new(RAILS_TABLE_CONNECTIONS);

            if !cx.rails_table_exists(RAILS_TABLE_CONNECTIONS).await? {
                return Ok(outcome);
            }

            // Deliberately do NOT select `credentials` from Rails.
            let rows = sqlx::query(
                "SELECT id, name, provider, status, external_ref,
                        last_synced_at::timestamptz AS last_synced_at,
                        last_error, features,
                        created_at::timestamptz AS created_at,
                        updated_at::timestamptz AS updated_at
                 FROM books_connections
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

            let existing_map = cx.load_id_map(RAILS_TABLE_CONNECTIONS).await?;

            for row in &rows {
                let rails_id: i64 = row.get("id");
                let raw_name: String = row.get("name");
                let raw_provider: i32 = row.get("provider");
                let raw_status: i32 = row.get("status");
                let raw_external_ref: Option<String> = row.get("external_ref");
                let last_synced_at: Option<DateTime<Utc>> = row.get("last_synced_at");
                let last_error: Option<String> = row.get("last_error");
                let raw_features: Option<Value> = row.get("features");
                let created_at: DateTime<Utc> = row.get("created_at");
                let updated_at: DateTime<Utc> = row.get("updated_at");

                let provider = match translate_provider(raw_provider) {
                    RailsProvider::Supported(p) => p,
                    RailsProvider::Unsupported(label) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "unsupported_provider",
                            format!("Rails connection {rails_id} uses unsupported provider '{label}'; skipped"),
                        );
                        continue;
                    }
                    RailsProvider::Unknown(v) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "unknown_provider",
                            format!("Rails connection {rails_id} has unknown provider enum {v}; skipped"),
                        );
                        continue;
                    }
                };

                let Some(status) = translate_status(raw_status) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "unknown_status",
                        format!("Rails connection {rails_id} has unknown status enum {raw_status}; skipped"),
                    );
                    continue;
                };

                let name = match domain_conn::normalize_connection_name(provider, Some(&raw_name)) {
                    Ok(n) => n,
                    Err(_) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "invalid_name",
                            format!("Rails connection {rails_id} has invalid or blank name; skipped"),
                        );
                        continue;
                    }
                };

                let external_ref = match domain_conn::normalize_external_ref(raw_external_ref.as_deref()) {
                    Ok(r) => r,
                    Err(_) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "invalid_external_ref",
                            format!("Rails connection {rails_id} has external_ref exceeding 255 chars; skipped"),
                        );
                        continue;
                    }
                };

                let (features, dropped_feature_keys) = extract_features(raw_features);
                if !dropped_feature_keys.is_empty() {
                    outcome.flag(
                        rails_id,
                        "non_boolean_feature",
                        format!(
                            "Rails connection {rails_id} dropped non-boolean feature keys [{}]",
                            dropped_feature_keys.join(", ")
                        ),
                    );
                }

                let existing_id = existing_map.get(&rails_id).copied();
                let imp = ImportConnection {
                    name: &name,
                    provider,
                    status,
                    external_ref: external_ref.as_deref(),
                    last_synced_at,
                    last_error: last_error.as_deref(),
                    features: &features,
                    created_at,
                    updated_at,
                };

                match connections::upsert_connection_for_import(&mut cx.target_tx, cx.company_id, existing_id, &imp)
                    .await
                {
                    Ok((conn, upsert)) => {
                        cx.record_id(RAILS_TABLE_CONNECTIONS, rails_id, conn.id).await?;
                        outcome.record_upsert(upsert);
                        if provider.requires_credentials() {
                            outcome.flag(
                                rails_id,
                                "credentials_not_imported",
                                format!(
                                    "Rails connection {rails_id} ({provider}): credentials not imported; \
                                     re-enter credentials at cutover"
                                ),
                            );
                        }
                    }
                    Err(WriteError::DuplicateExternalRef) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "duplicate_external_ref",
                            format!("Rails connection {rails_id} collides on external_ref; skipped"),
                        );
                    }
                    Err(WriteError::DuplicateCsvConnection) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "duplicate_csv_connection",
                            format!(
                                "Rails connection {rails_id} is a duplicate CSV connection for this company; skipped"
                            ),
                        );
                    }
                    Err(WriteError::Db(e)) => return Err(e),
                    Err(other) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "import_constraint_error",
                            format!("Rails connection {rails_id} failed constraint: {other}; skipped"),
                        );
                    }
                }
            }

            Ok(outcome)
        })
    }
}

pub struct FeedAccountsImporter;

impl TableImporter for FeedAccountsImporter {
    fn table_name(&self) -> &'static str {
        RAILS_TABLE_FEED_ACCOUNTS
    }

    fn import<'a>(&'a self, cx: &'a mut ImportContext) -> BoxFuture<'a, anyhow::Result<TableOutcome>> {
        Box::pin(async move {
            let mut outcome = TableOutcome::new(RAILS_TABLE_FEED_ACCOUNTS);

            if !cx.rails_table_exists(RAILS_TABLE_FEED_ACCOUNTS).await?
                || !cx.rails_table_exists(RAILS_TABLE_CONNECTIONS).await?
            {
                return Ok(outcome);
            }

            let rows = sqlx::query(
                "SELECT fa.id, fa.connection_id, fa.account_id, fa.external_account_id,
                        fa.name, fa.kind, fa.mask, fa.currency, fa.balance_minor,
                        fa.balance_as_of::timestamptz AS balance_as_of,
                        fa.balance_error,
                        fa.reconnected_at::timestamptz AS reconnected_at,
                        fa.created_at::timestamptz AS created_at,
                        fa.updated_at::timestamptz AS updated_at
                 FROM books_feed_accounts fa
                 JOIN books_connections c ON c.id = fa.connection_id
                 WHERE c.owner_type = $1 AND c.owner_id = $2
                 ORDER BY fa.id",
            )
            .bind(cx.rails_owner_type)
            .bind(cx.rails_company_id)
            .fetch_all(&mut *cx.rails_tx)
            .await?;

            if rows.is_empty() {
                return Ok(outcome);
            }

            let conn_map = cx.load_id_map(RAILS_TABLE_CONNECTIONS).await?;
            let account_map = cx.load_id_map(RAILS_TABLE_ACCOUNTS).await?;
            let existing_map = cx.load_id_map(RAILS_TABLE_FEED_ACCOUNTS).await?;

            for row in &rows {
                let rails_id: i64 = row.get("id");
                let rails_conn_id: i64 = row.get("connection_id");
                let rails_account_id: Option<i64> = row.get("account_id");
                let raw_ext_id: String = row.get("external_account_id");
                let raw_name: Option<String> = row.get("name");
                let raw_kind: i32 = row.get("kind");
                let raw_mask: Option<String> = row.get("mask");
                let raw_currency: String = row.get("currency");
                let balance_minor: Option<i64> = row.get("balance_minor");
                let balance_as_of: Option<DateTime<Utc>> = row.get("balance_as_of");
                let balance_error: Option<String> = row.get("balance_error");
                let reconnected_at: Option<DateTime<Utc>> = row.get("reconnected_at");
                let created_at: DateTime<Utc> = row.get("created_at");
                let updated_at: DateTime<Utc> = row.get("updated_at");

                let Some(&connection_id) = conn_map.get(&rails_conn_id) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "connection_not_imported",
                        format!(
                            "Rails feed_account {rails_id} belongs to connection {rails_conn_id} \
                             which was not imported; skipped"
                        ),
                    );
                    continue;
                };

                let Some(kind) = translate_kind(raw_kind) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "unknown_kind",
                        format!("Rails feed_account {rails_id} has unknown kind enum {raw_kind}; skipped"),
                    );
                    continue;
                };

                let currency = match domain_conn::validate_currency(&raw_currency) {
                    Ok(c) => c,
                    Err(_) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "unsupported_currency",
                            format!("Rails feed_account {rails_id} has unsupported currency '{raw_currency}'; skipped"),
                        );
                        continue;
                    }
                };

                let ext_id = raw_ext_id.trim();
                if ext_id.is_empty() || ext_id.chars().count() > 255 {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "invalid_external_account_id",
                        format!("Rails feed_account {rails_id} has invalid external_account_id; skipped"),
                    );
                    continue;
                }

                let name: String = raw_name
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(ext_id)
                    .chars()
                    .take(200)
                    .collect();

                let mask = raw_mask
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|s| s.chars().take(32).collect::<String>());

                let mapped_account_id = match rails_account_id {
                    None => None,
                    Some(ra_id) => match account_map.get(&ra_id).copied() {
                        None => {
                            outcome.flag(
                                rails_id,
                                "missing_account",
                                format!(
                                    "Rails feed_account {rails_id} references account {ra_id} \
                                     which was not imported; imported unmapped"
                                ),
                            );
                            None
                        }
                        Some(gl_id) => match accounts::get_by_id(&mut cx.target_tx, gl_id).await? {
                            None => {
                                outcome.flag(
                                    rails_id,
                                    "missing_account",
                                    format!(
                                        "Rails feed_account {rails_id} mapped GL account {gl_id} not found; \
                                         imported unmapped"
                                    ),
                                );
                                None
                            }
                            Some(gl) => {
                                if let Err(err) = domain_conn::validate_feed_account_mapping(kind, gl.account_type) {
                                    outcome.flag(
                                        rails_id,
                                        "feed_account_type_mismatch",
                                        format!(
                                            "Rails feed_account {rails_id} ({err}); imported unmapped for manual review"
                                        ),
                                    );
                                    None
                                } else {
                                    Some(gl_id)
                                }
                            }
                        },
                    },
                };

                let existing_id = existing_map.get(&rails_id).copied();
                let imp = ImportFeedAccount {
                    connection_id,
                    external_account_id: ext_id,
                    account_id: mapped_account_id,
                    name: &name,
                    kind,
                    mask: mask.as_deref(),
                    currency,
                    balance_cents: balance_minor.map(Cents),
                    balance_as_of,
                    balance_error: balance_error.as_deref(),
                    reconnected_at,
                    created_at,
                    updated_at,
                };

                match connections::upsert_feed_account_for_import(&mut cx.target_tx, cx.company_id, existing_id, &imp)
                    .await
                {
                    Ok((feed, upsert)) => {
                        cx.record_id(RAILS_TABLE_FEED_ACCOUNTS, rails_id, feed.id).await?;
                        outcome.record_upsert(upsert);
                    }
                    Err(
                        WriteError::DuplicateExternalAccountInConnection | WriteError::ExternalAccountAlreadyLinked,
                    ) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "duplicate_external_account_id",
                            format!(
                                "Rails feed_account {rails_id} external_account_id '{ext_id}' is already linked; skipped"
                            ),
                        );
                    }
                    Err(WriteError::Db(e)) => return Err(e),
                    Err(other) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "import_constraint_error",
                            format!("Rails feed_account {rails_id} failed constraint: {other}; skipped"),
                        );
                    }
                }
            }

            Ok(outcome)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_enum_translation_matches_rails() {
        assert_eq!(translate_provider(0), RailsProvider::Unsupported("plaid"));
        assert_eq!(translate_provider(1), RailsProvider::Unsupported("teller"));
        assert_eq!(translate_provider(2), RailsProvider::Supported(Provider::StripeFc));
        assert_eq!(translate_provider(3), RailsProvider::Supported(Provider::Csv));
        assert_eq!(translate_provider(4), RailsProvider::Supported(Provider::Mercury));
        assert_eq!(translate_provider(5), RailsProvider::Supported(Provider::Ramp));
        assert_eq!(translate_provider(6), RailsProvider::Supported(Provider::StripeBalance));
        assert_eq!(translate_provider(7), RailsProvider::Unsupported("rentvine"));
        assert_eq!(translate_provider(99), RailsProvider::Unknown(99));
    }

    #[test]
    fn status_and_kind_translation_match_rails() {
        assert_eq!(translate_status(0), Some(ConnectionStatus::Active));
        assert_eq!(translate_status(1), Some(ConnectionStatus::Disabled));
        assert_eq!(translate_status(2), Some(ConnectionStatus::Error));
        assert_eq!(translate_status(3), Some(ConnectionStatus::PendingData));
        assert_eq!(translate_status(4), None);

        assert_eq!(translate_kind(0), Some(FeedAccountKind::Bank));
        assert_eq!(translate_kind(1), Some(FeedAccountKind::CreditCard));
        assert_eq!(translate_kind(2), None);
    }
}
