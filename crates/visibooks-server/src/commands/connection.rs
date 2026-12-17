use std::collections::{BTreeMap, HashMap, HashSet};

use chrono::NaiveDate;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;
use visibooks_domain::account::{self as domain_account, AccountSubType, AccountType};
use visibooks_domain::connection::{
    self as domain_conn, ConnectionRuleError, ConnectionStatus, FeedAccountKind, Provider, RemapDecision,
};
use visibooks_domain::feed_health as domain_feed_health;
use visibooks_store::accounts::{self, NewAccount};
use visibooks_store::connections::{self, Connection, FeedAccount, NewConnection, NewFeedAccount, WriteError};
use visibooks_store::feed_health as store_feed_health;

use super::{CommandError, Cx, parse};
use crate::provider::ProviderError;

pub async fn run(cx: &mut Cx<'_>, name: &str, input: Value) -> Result<Value, CommandError> {
    match name {
        "connection.list" => list(cx, parse(input)?).await,
        "connection.get" => get(cx, parse(input)?).await,
        "connection.create" => create(cx, parse(input)?).await,
        "connection.update_features" => update_features(cx, parse(input)?).await,
        "connection.rotate_credentials" => rotate_credentials(cx, parse(input)?).await,
        "connection.delete" => delete(cx, parse(input)?).await,
        "feed_account.map" => map_feed_account(cx, parse(input)?).await,
        "feed_account.stale" => stale_feed_accounts(cx, parse(input)?).await,
        _ => Err(CommandError::Unknown(name.to_owned())),
    }
}

fn rule_err(e: ConnectionRuleError) -> CommandError {
    CommandError::refused(e.code(), e.to_string())
}

fn write_err(e: WriteError) -> CommandError {
    match e {
        WriteError::DuplicateExternalRef => CommandError::refused(
            "duplicate_external_ref",
            "a connection with this external_ref already exists",
        ),
        WriteError::DuplicateCsvConnection => {
            CommandError::refused("duplicate_csv_connection", "company already has a CSV connection")
        }
        WriteError::DuplicateExternalAccountInConnection | WriteError::ExternalAccountAlreadyLinked => {
            CommandError::refused(
                "external_account_already_linked",
                "this provider account is already linked to another feed",
            )
        }
        WriteError::AccountNotInCompany => {
            CommandError::refused("account_not_found", "GL account must belong to this company")
        }
        WriteError::AccountTypeMismatch => CommandError::refused(
            "feed_account_type_mismatch",
            "GL account type does not match feed account kind",
        ),
        WriteError::Db(err) => CommandError::Internal(err),
    }
}

fn provider_err(e: ProviderError) -> CommandError {
    match e {
        ProviderError::NotAvailable(p) => CommandError::refused(
            "provider_not_available",
            format!("provider '{}' is not available yet", p),
        ),
        ProviderError::Rejected(detail) => CommandError::refused(
            "provider_credentials_rejected",
            format!("provider rejected credentials: {detail}"),
        ),
        ProviderError::Internal(err) => CommandError::Internal(err),
    }
}

#[derive(Serialize)]
struct ConnectionView {
    #[serde(flatten)]
    connection: Connection,
    feed_accounts_count: usize,
    account_ids: Vec<Uuid>,
    feed_accounts: Vec<FeedAccount>,
}

fn build_view(connection: Connection, feed_accounts: Vec<FeedAccount>) -> ConnectionView {
    let mut seen = HashSet::new();
    let mut account_ids = Vec::new();
    for fa in &feed_accounts {
        if let Some(aid) = fa.account_id
            && seen.insert(aid)
        {
            account_ids.push(aid);
        }
    }
    let feed_accounts_count = feed_accounts.len();
    ConnectionView {
        connection,
        feed_accounts_count,
        account_ids,
        feed_accounts,
    }
}

// ── connection.list ───────────────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListInput {
    provider: Option<Provider>,
    status: Option<ConnectionStatus>,
}

async fn list(cx: &mut Cx<'_>, input: ListInput) -> Result<Value, CommandError> {
    let conns = connections::list_connections(&mut cx.tx, input.provider, input.status).await?;
    let ids: Vec<Uuid> = conns.iter().map(|c| c.id).collect();
    let mut feeds_by_conn = connections::list_feed_accounts_for_connections(&mut cx.tx, &ids).await?;
    let views: Vec<ConnectionView> = conns
        .into_iter()
        .map(|c| {
            let feeds = feeds_by_conn.remove(&c.id).unwrap_or_default();
            build_view(c, feeds)
        })
        .collect();
    Ok(json!({ "connections": views }))
}

// ── connection.get ────────────────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GetInput {
    id: Uuid,
}

async fn get(cx: &mut Cx<'_>, input: GetInput) -> Result<Value, CommandError> {
    let conn = connections::get_connection(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("connection"))?;
    let feeds = connections::list_feed_accounts_for_connection(&mut cx.tx, conn.id).await?;
    Ok(json!({ "connection": build_view(conn, feeds) }))
}

// ── connection.create ─────────────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ExternalAccountInput {
    external_account_id: String,
    name: Option<String>,
    #[allow(dead_code)]
    kind: Option<FeedAccountKind>,
    #[allow(dead_code)]
    mask: Option<String>,
    account_id: Option<Uuid>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateInput {
    provider: Provider,
    name: Option<String>,
    external_ref: Option<String>,
    features: Option<BTreeMap<String, bool>>,
    credentials: Option<Value>,
    #[serde(default)]
    account_ids: Vec<Uuid>,
    #[serde(default)]
    external_accounts: Vec<ExternalAccountInput>,
}

async fn create(cx: &mut Cx<'_>, mut input: CreateInput) -> Result<Value, CommandError> {
    let features = match input.features.take() {
        Some(f) => {
            domain_conn::validate_features(&f).map_err(rule_err)?;
            f
        }
        None => domain_conn::default_features(),
    };
    let name = domain_conn::normalize_connection_name(input.provider, input.name.as_deref()).map_err(rule_err)?;
    let external_ref = domain_conn::normalize_external_ref(input.external_ref.as_deref()).map_err(rule_err)?;

    if input.provider == Provider::Csv {
        return create_csv(cx, &name, external_ref.as_deref(), &features, input).await;
    }

    if !input.account_ids.is_empty() {
        return Err(CommandError::Invalid(
            "account_ids is only used for csv connections; pass external_accounts for external providers".into(),
        ));
    }

    // Look up the provider adapter before persisting anything: external
    // providers return `provider_not_available` until their issue (#41-#44) lands.
    let adapter = cx.providers.get(input.provider).map_err(provider_err)?;

    let creds = domain_conn::parse_new_credentials(input.provider, input.credentials).map_err(rule_err)?;

    if input.provider.requires_credentials() {
        adapter.verify_credentials(&creds).await.map_err(provider_err)?;
    }

    // Resolve chosen external accounts from the provider so kind, mask, and
    // currency come from the provider rather than trusting client metadata.
    let provider_accounts_map: HashMap<String, crate::provider::ProviderAccount> = if input.external_accounts.is_empty()
    {
        HashMap::new()
    } else {
        let creds_ref = input.provider.requires_credentials().then_some(&creds);
        let listed = adapter.list_accounts(creds_ref).await.map_err(provider_err)?;
        listed.into_iter().map(|a| (a.external_account_id.clone(), a)).collect()
    };

    // Pre-validate every requested external account and any supplied GL account
    // BEFORE creating the connection so cross-company or invalid GL accounts fail
    // cleanly without touching the database.
    struct ResolvedFeed {
        external_account_id: String,
        name: String,
        kind: FeedAccountKind,
        mask: Option<String>,
        currency: &'static str,
        account_id: Option<Uuid>,
    }

    let mut seen_external_ids = HashSet::new();
    let mut resolved_feeds = Vec::with_capacity(input.external_accounts.len());
    for ext in &input.external_accounts {
        let ext_id = ext.external_account_id.trim();
        if ext_id.is_empty() || ext_id.chars().count() > 255 {
            return Err(CommandError::Invalid(
                "external_account_id must be 1-255 non-blank characters".into(),
            ));
        }
        if !seen_external_ids.insert(ext_id.to_owned()) {
            return Err(CommandError::refused(
                "external_account_already_linked",
                "duplicate external_account_id in request",
            ));
        }
        let provider_acct = provider_accounts_map.get(ext_id).ok_or_else(|| {
            CommandError::refused(
                "provider_account_not_found",
                format!("external account '{ext_id}' is not active at the provider"),
            )
        })?;
        let currency = domain_conn::validate_currency(&provider_acct.currency).map_err(rule_err)?;
        let feed_name = ext
            .name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(provider_acct.name.trim());
        if feed_name.is_empty() || feed_name.chars().count() > 200 {
            return Err(CommandError::Invalid(
                "feed account name must be 1-200 characters".into(),
            ));
        }
        if let Some(gl_id) = ext.account_id {
            let gl = accounts::get_by_id(&mut cx.tx, gl_id).await?.ok_or_else(|| {
                CommandError::refused("account_not_found", "the ledger account must belong to this company")
            })?;
            domain_conn::validate_feed_account_mapping(provider_acct.kind, gl.account_type).map_err(rule_err)?;
        }
        resolved_feeds.push(ResolvedFeed {
            external_account_id: ext_id.to_owned(),
            name: feed_name.to_owned(),
            kind: provider_acct.kind,
            mask: provider_acct.mask.clone(),
            currency,
            account_id: ext.account_id,
        });
    }

    let conn = connections::create_connection(
        &mut cx.tx,
        cx.company_id,
        &NewConnection {
            name: &name,
            provider: input.provider,
            status: ConnectionStatus::Active,
            external_ref: external_ref.as_deref(),
            features: &features,
        },
        cx.now,
    )
    .await
    .map_err(write_err)?;

    if input.provider.requires_credentials() {
        let ciphertext = cx
            .credential_cipher
            .encrypt(cx.company_id, conn.id, &creds)
            .map_err(CommandError::Internal)?;
        connections::upsert_credentials_ciphertext(&mut cx.tx, cx.company_id, conn.id, &ciphertext, cx.now).await?;
    }

    let mut created_accounts = Vec::new();
    let mut created_feeds = Vec::new();
    for rf in resolved_feeds {
        let gl_account_id = match rf.account_id {
            Some(id) => id,
            None => {
                let (acct_type, sub_type) = match rf.kind {
                    FeedAccountKind::CreditCard => (AccountType::Liability, AccountSubType::CreditCard),
                    FeedAccountKind::Bank => {
                        let sub = if input.provider == Provider::StripeBalance {
                            AccountSubType::Bank
                        } else {
                            AccountSubType::Cash
                        };
                        (AccountType::Asset, sub)
                    }
                };
                let existing_numbers = accounts::list_numbers(&mut cx.tx).await?;
                let number =
                    domain_account::next_available_number(acct_type, existing_numbers.iter().map(String::as_str))
                        .map_err(|e| CommandError::refused(e.code(), e.to_string()))?;
                let minted = accounts::create(
                    &mut cx.tx,
                    cx.company_id,
                    NewAccount {
                        number: &number,
                        name: &rf.name,
                        account_type: acct_type,
                        sub_type: Some(sub_type),
                        normal_balance: acct_type.default_normal_balance(),
                        cash_flow_category: None,
                        is_1099_reportable: false,
                        parent_id: None,
                        counterparty_company_id: None,
                        faces_owner: false,
                    },
                    cx.now,
                )
                .await
                .map_err(|e| CommandError::Internal(anyhow::anyhow!("failed to auto-create GL account: {e}")))?;
                cx.emit(
                    "account.created",
                    Some(minted.id),
                    json!({
                        "account_id": minted.id,
                        "number": minted.number,
                        "name": minted.name,
                        "account_type": minted.account_type,
                        "sub_type": minted.sub_type,
                    }),
                )
                .await?;
                let id = minted.id;
                created_accounts.push(minted);
                id
            }
        };

        let feed = connections::create_feed_account(
            &mut cx.tx,
            cx.company_id,
            &NewFeedAccount {
                connection_id: conn.id,
                external_account_id: &rf.external_account_id,
                account_id: Some(gl_account_id),
                name: &rf.name,
                kind: rf.kind,
                mask: rf.mask.as_deref(),
                currency: rf.currency,
            },
            cx.now,
        )
        .await
        .map_err(write_err)?;
        created_feeds.push(feed);
    }

    let feed_ids: Vec<Uuid> = created_feeds.iter().map(|f| f.id).collect();
    // Never include credentials in events.
    cx.emit(
        "connection.created",
        Some(conn.id),
        json!({
            "connection_id": conn.id,
            "provider": conn.provider,
            "name": conn.name,
            "feed_account_ids": feed_ids,
        }),
    )
    .await?;

    Ok(json!({
        "connection": build_view(conn, created_feeds),
        "created_accounts": created_accounts,
    }))
}

async fn create_csv(
    cx: &mut Cx<'_>,
    name: &str,
    external_ref: Option<&str>,
    features: &BTreeMap<String, bool>,
    input: CreateInput,
) -> Result<Value, CommandError> {
    domain_conn::parse_new_credentials(Provider::Csv, input.credentials).map_err(rule_err)?;
    if !input.external_accounts.is_empty() {
        return Err(CommandError::Invalid(
            "csv connections use account_ids, not external_accounts".into(),
        ));
    }

    // Deduplicate requested GL accounts preserving order and validate them all
    // before writing anything.
    let mut seen = HashSet::new();
    let mut chosen_accounts = Vec::new();
    for gl_id in input.account_ids {
        if !seen.insert(gl_id) {
            continue;
        }
        let gl = accounts::get_by_id(&mut cx.tx, gl_id).await?.ok_or_else(|| {
            CommandError::refused("account_not_found", "the ledger account must belong to this company")
        })?;
        let kind = FeedAccountKind::for_csv_sub_type(gl.sub_type);
        domain_conn::validate_feed_account_mapping(kind, gl.account_type).map_err(rule_err)?;
        chosen_accounts.push((gl, kind));
    }

    let (conn, created_connection) = match connections::find_csv_connection(&mut cx.tx).await? {
        Some(existing) => (existing, false),
        None => {
            let created = connections::create_connection(
                &mut cx.tx,
                cx.company_id,
                &NewConnection {
                    name,
                    provider: Provider::Csv,
                    status: ConnectionStatus::Active,
                    external_ref,
                    features,
                },
                cx.now,
            )
            .await
            .map_err(write_err)?;
            (created, true)
        }
    };

    let mut added_feed_ids = Vec::new();
    for (gl, kind) in chosen_accounts {
        let ext_id = domain_conn::csv_external_account_id(gl.id);
        if connections::find_feed_account_by_external_id(&mut cx.tx, conn.id, &ext_id)
            .await?
            .is_some()
        {
            continue;
        }
        let feed = connections::create_feed_account(
            &mut cx.tx,
            cx.company_id,
            &NewFeedAccount {
                connection_id: conn.id,
                external_account_id: &ext_id,
                account_id: Some(gl.id),
                name: &gl.name,
                kind,
                mask: None,
                currency: domain_conn::SUPPORTED_CURRENCY,
            },
            cx.now,
        )
        .await
        .map_err(write_err)?;
        added_feed_ids.push(feed.id);
    }

    if !created_connection && added_feed_ids.is_empty() {
        return Err(CommandError::NoChange("connection.create"));
    }

    if created_connection {
        cx.emit(
            "connection.created",
            Some(conn.id),
            json!({
                "connection_id": conn.id,
                "provider": conn.provider,
                "name": conn.name,
                "feed_account_ids": added_feed_ids,
            }),
        )
        .await?;
    } else {
        cx.emit(
            "connection.feed_accounts_added",
            Some(conn.id),
            json!({
                "connection_id": conn.id,
                "provider": conn.provider,
                "feed_account_ids": added_feed_ids,
            }),
        )
        .await?;
    }

    let feeds = connections::list_feed_accounts_for_connection(&mut cx.tx, conn.id).await?;
    Ok(json!({
        "connection": build_view(conn, feeds),
        "created_accounts": [],
    }))
}

// ── connection.update_features ────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateFeaturesInput {
    id: Uuid,
    features: BTreeMap<String, bool>,
}

async fn update_features(cx: &mut Cx<'_>, input: UpdateFeaturesInput) -> Result<Value, CommandError> {
    if input.features.is_empty() {
        return Err(CommandError::Invalid("features must contain at least one entry".into()));
    }
    let before = connections::get_connection(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("connection"))?;

    let merged = domain_conn::merge_features(&before.features, &input.features).map_err(rule_err)?;
    if merged.changes.is_empty() {
        return Err(CommandError::NoChange("connection.update_features"));
    }

    let updated = connections::update_features(&mut cx.tx, before.id, &merged.features, cx.now)
        .await?
        .ok_or(CommandError::NotFound("connection"))?;

    cx.emit(
        "connection.features_updated",
        Some(updated.id),
        json!({
            "connection_id": updated.id,
            "changes": merged.changes,
        }),
    )
    .await?;

    let feeds = connections::list_feed_accounts_for_connection(&mut cx.tx, updated.id).await?;
    Ok(json!({ "connection": build_view(updated, feeds) }))
}

// ── connection.rotate_credentials ─────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RotateCredentialsInput {
    id: Uuid,
    credentials: Value,
}

async fn rotate_credentials(cx: &mut Cx<'_>, input: RotateCredentialsInput) -> Result<Value, CommandError> {
    let conn = connections::get_connection(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("connection"))?;

    if !conn.provider.requires_credentials() {
        return Err(rule_err(ConnectionRuleError::CredentialsNotSupported(conn.provider)));
    }

    let existing = match connections::get_credentials_ciphertext(&mut cx.tx, conn.id).await? {
        Some(blob) => Some(
            cx.credential_cipher
                .decrypt(cx.company_id, conn.id, &blob)
                .map_err(CommandError::Internal)?,
        ),
        None => None,
    };

    let (merged, rotated_fields) =
        domain_conn::merge_credentials(existing.as_ref(), conn.provider, input.credentials).map_err(rule_err)?;

    let adapter = cx.providers.get(conn.provider).map_err(provider_err)?;
    adapter.verify_credentials(&merged).await.map_err(provider_err)?;

    let ciphertext = cx
        .credential_cipher
        .encrypt(cx.company_id, conn.id, &merged)
        .map_err(CommandError::Internal)?;
    connections::upsert_credentials_ciphertext(&mut cx.tx, cx.company_id, conn.id, &ciphertext, cx.now).await?;

    let updated = connections::mark_active(&mut cx.tx, conn.id, cx.now)
        .await?
        .ok_or(CommandError::NotFound("connection"))?;

    // Audit records rotated field NAMES only — never secret values.
    cx.emit(
        "connection.credentials_rotated",
        Some(updated.id),
        json!({
            "connection_id": updated.id,
            "provider": updated.provider,
            "fields": rotated_fields,
            "verified": true,
        }),
    )
    .await?;

    let feeds = connections::list_feed_accounts_for_connection(&mut cx.tx, updated.id).await?;
    Ok(json!({
        "connection": build_view(updated, feeds),
        "verified": true,
        "rotated_fields": rotated_fields,
    }))
}

// ── connection.delete ─────────────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DeleteInput {
    id: Uuid,
}

async fn delete(cx: &mut Cx<'_>, input: DeleteInput) -> Result<Value, CommandError> {
    let conn = connections::get_connection(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("connection"))?;

    if connections::has_imported_transactions(&mut cx.tx, conn.id).await? {
        return Err(CommandError::refused(
            "connection_has_transactions",
            "cannot delete a connection that has imported transactions",
        ));
    }

    connections::delete_connection(&mut cx.tx, conn.id).await?;
    cx.emit(
        "connection.deleted",
        Some(conn.id),
        json!({
            "connection_id": conn.id,
            "provider": conn.provider,
            "name": conn.name,
        }),
    )
    .await?;

    Ok(json!({ "deleted": true, "id": conn.id }))
}

// ── feed_account.map ──────────────────────────────────────────────────────────

fn deserialize_patch<'de, T, D>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    T: Deserialize<'de>,
    D: Deserializer<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MapFeedAccountInput {
    id: Uuid,
    #[serde(default, deserialize_with = "deserialize_patch")]
    account_id: Option<Option<Uuid>>,
    #[serde(default)]
    force: bool,
    reason: Option<String>,
}

async fn map_feed_account(cx: &mut Cx<'_>, input: MapFeedAccountInput) -> Result<Value, CommandError> {
    let target_account_id = input
        .account_id
        .ok_or_else(|| CommandError::Invalid("account_id is required (pass a UUID or null to unmap)".into()))?;

    let feed = connections::get_feed_account(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("feed_account"))?;

    let has_posted_lines = match feed.account_id {
        Some(current_gl_id) => connections::account_has_posted_lines(&mut cx.tx, current_gl_id).await?,
        None => false,
    };

    let (forced, reason) = match domain_conn::validate_feed_remap(
        feed.account_id,
        target_account_id,
        has_posted_lines,
        input.force,
        input.reason.as_deref(),
    )
    .map_err(rule_err)?
    {
        RemapDecision::NoChange => return Err(CommandError::NoChange("feed_account.map")),
        RemapDecision::Allow { forced, reason } => (forced, reason),
    };

    if let Some(gl_id) = target_account_id {
        let gl = accounts::get_by_id(&mut cx.tx, gl_id).await?.ok_or_else(|| {
            CommandError::refused("account_not_found", "the ledger account must belong to this company")
        })?;
        domain_conn::validate_feed_account_mapping(feed.kind, gl.account_type).map_err(rule_err)?;
    }

    let updated = connections::map_feed_account(&mut cx.tx, feed.id, target_account_id, cx.now)
        .await
        .map_err(write_err)?
        .ok_or(CommandError::NotFound("feed_account"))?;

    cx.emit(
        "feed_account.mapped",
        Some(updated.id),
        json!({
            "feed_account_id": updated.id,
            "connection_id": updated.connection_id,
            "from_account_id": feed.account_id,
            "to_account_id": updated.account_id,
            "forced": forced,
            "reason": reason,
        }),
    )
    .await?;

    Ok(json!({ "feed_account": updated }))
}

// ── feed_account.stale ────────────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StaleFeedAccountsInput {
    as_of: Option<NaiveDate>,
}

async fn stale_feed_accounts(cx: &mut Cx<'_>, input: StaleFeedAccountsInput) -> Result<Value, CommandError> {
    let today = input.as_of.unwrap_or_else(|| cx.now.date_naive());
    let (candidates, last_by_feed, pending_rows) = store_feed_health::load_stale_feeds_inputs(&mut cx.tx).await?;
    let report = domain_feed_health::evaluate_stale_feeds(&candidates, &last_by_feed, &pending_rows, today);

    Ok(json!({
        "as_of": report.as_of,
        "company_active": report.company_active,
        "stale_feeds": report.stale_feeds,
        "meta": {
            "generated_at": cx.now,
            "stale_after_days": domain_feed_health::STALE_FEED_AFTER_DAYS,
            "active_within_days": domain_feed_health::STALE_COMPANY_ACTIVE_WITHIN_DAYS,
        },
    }))
}
