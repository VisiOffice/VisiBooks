//! Bank connections, encrypted credential shapes, and feed account rules.
//! Pure domain logic with no I/O and no clock.

use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::account::{AccountSubType, AccountType};

/// Default name assigned to a company's CSV connection when no name is supplied.
pub const DEFAULT_CSV_CONNECTION_NAME: &str = "CSV Import";

/// Only USD feed accounts are supported for now.
pub const SUPPORTED_CURRENCY: &str = "USD";

/// Supported bank/card feed providers. Legacy `plaid`, `teller` and `rentvine`
/// are deliberately omitted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Provider {
    Csv,
    StripeFc,
    Mercury,
    Ramp,
    StripeBalance,
}

impl Provider {
    pub const ALL: [Provider; 5] = [
        Provider::Csv,
        Provider::StripeFc,
        Provider::Mercury,
        Provider::Ramp,
        Provider::StripeBalance,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Provider::Csv => "csv",
            Provider::StripeFc => "stripe_fc",
            Provider::Mercury => "mercury",
            Provider::Ramp => "ramp",
            Provider::StripeBalance => "stripe_balance",
        }
    }

    pub fn parse(s: &str) -> Option<Provider> {
        Some(match s {
            "csv" => Provider::Csv,
            "stripe_fc" => Provider::StripeFc,
            "mercury" => Provider::Mercury,
            "ramp" => Provider::Ramp,
            "stripe_balance" => Provider::StripeBalance,
            _ => return None,
        })
    }

    /// Whether this provider stores per-connection credentials in
    /// `connection_credentials`.
    pub const fn requires_credentials(self) -> bool {
        matches!(self, Provider::Mercury | Provider::Ramp | Provider::StripeBalance)
    }
}

impl fmt::Display for Provider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Provider {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| format!("unknown provider '{s}'"))
    }
}

/// Lifecycle state of a bank connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConnectionStatus {
    Active,
    Disabled,
    Error,
    PendingData,
}

impl ConnectionStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            ConnectionStatus::Active => "active",
            ConnectionStatus::Disabled => "disabled",
            ConnectionStatus::Error => "error",
            ConnectionStatus::PendingData => "pending_data",
        }
    }

    pub fn parse(s: &str) -> Option<ConnectionStatus> {
        Some(match s {
            "active" => ConnectionStatus::Active,
            "disabled" => ConnectionStatus::Disabled,
            "error" => ConnectionStatus::Error,
            "pending_data" => ConnectionStatus::PendingData,
            _ => return None,
        })
    }
}

impl fmt::Display for ConnectionStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ConnectionStatus {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| format!("unknown connection status '{s}'"))
    }
}

/// Whether a feed account represents a depository bank account or a credit card.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FeedAccountKind {
    Bank,
    CreditCard,
}

impl FeedAccountKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            FeedAccountKind::Bank => "bank",
            FeedAccountKind::CreditCard => "credit_card",
        }
    }

    pub fn parse(s: &str) -> Option<FeedAccountKind> {
        Some(match s {
            "bank" => FeedAccountKind::Bank,
            "credit_card" => FeedAccountKind::CreditCard,
            _ => return None,
        })
    }

    /// Required GL [`AccountType`] for this feed kind.
    pub const fn expected_account_type(self) -> AccountType {
        match self {
            FeedAccountKind::Bank => AccountType::Asset,
            FeedAccountKind::CreditCard => AccountType::Liability,
        }
    }

    /// Infers feed kind for a CSV feed attached to a GL account:
    /// `credit_card` when the GL sub-type is `credit_card`, otherwise `bank`.
    pub const fn for_csv_sub_type(sub_type: Option<AccountSubType>) -> FeedAccountKind {
        match sub_type {
            Some(AccountSubType::CreditCard) => FeedAccountKind::CreditCard,
            _ => FeedAccountKind::Bank,
        }
    }
}

impl fmt::Display for FeedAccountKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for FeedAccountKind {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| format!("unknown feed account kind '{s}'"))
    }
}

// ── Typed provider credentials ────────────────────────────────────────────────

/// Mercury connection credentials. `Debug` is redacted so secrets never leak
/// into logs or panic messages.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MercuryCredentials {
    pub api_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub webhook_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub webhook_secret: Option<String>,
}

impl fmt::Debug for MercuryCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MercuryCredentials")
            .field("api_key", &"[REDACTED]")
            .field("base_url", &self.base_url.as_ref().map(|_| "[SET]"))
            .field("webhook_id", &self.webhook_id.as_ref().map(|_| "[SET]"))
            .field("webhook_secret", &self.webhook_secret.as_ref().map(|_| "[REDACTED]"))
            .finish()
    }
}

/// Ramp connection credentials. `Debug` is redacted.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RampCredentials {
    pub client_id: String,
    pub client_secret: String,
}

impl fmt::Debug for RampCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RampCredentials")
            .field("client_id", &"[REDACTED]")
            .field("client_secret", &"[REDACTED]")
            .finish()
    }
}

/// Stripe balance transactions connection credentials. `Debug` is redacted.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StripeBalanceCredentials {
    pub api_key: String,
}

impl fmt::Debug for StripeBalanceCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StripeBalanceCredentials")
            .field("api_key", &"[REDACTED]")
            .finish()
    }
}

/// Typed per-provider credentials stored encrypted at rest in
/// `connection_credentials`. `Csv` and `StripeFc` hold no connection secrets.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "provider", rename_all = "snake_case")]
pub enum ProviderCredentials {
    Csv,
    StripeFc,
    Mercury(MercuryCredentials),
    Ramp(RampCredentials),
    StripeBalance(StripeBalanceCredentials),
}

impl ProviderCredentials {
    pub const fn provider(&self) -> Provider {
        match self {
            ProviderCredentials::Csv => Provider::Csv,
            ProviderCredentials::StripeFc => Provider::StripeFc,
            ProviderCredentials::Mercury(_) => Provider::Mercury,
            ProviderCredentials::Ramp(_) => Provider::Ramp,
            ProviderCredentials::StripeBalance(_) => Provider::StripeBalance,
        }
    }
}

impl fmt::Debug for ProviderCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ProviderCredentials::Csv => f.write_str("ProviderCredentials::Csv"),
            ProviderCredentials::StripeFc => f.write_str("ProviderCredentials::StripeFc"),
            ProviderCredentials::Mercury(c) => f.debug_tuple("ProviderCredentials::Mercury").field(c).finish(),
            ProviderCredentials::Ramp(c) => f.debug_tuple("ProviderCredentials::Ramp").field(c).finish(),
            ProviderCredentials::StripeBalance(c) => {
                f.debug_tuple("ProviderCredentials::StripeBalance").field(c).finish()
            }
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MercuryCredentialsPatch {
    api_key: Option<String>,
    base_url: Option<String>,
    webhook_id: Option<String>,
    webhook_secret: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RampCredentialsPatch {
    client_id: Option<String>,
    client_secret: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StripeBalanceCredentialsPatch {
    api_key: Option<String>,
}

// ── Errors ────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ConnectionRuleError {
    #[error("connection name must be 1-200 non-blank characters")]
    InvalidName,
    #[error("external_ref must be at most 255 characters")]
    InvalidExternalRef,
    #[error("invalid feature name '{0}'")]
    InvalidFeatureName(String),
    #[error("provider '{0}' does not use stored credentials")]
    CredentialsNotSupported(Provider),
    #[error("credentials are required for provider '{0}'")]
    CredentialsRequired(Provider),
    #[error("invalid credentials for provider '{provider}': {detail}")]
    InvalidCredentials { provider: Provider, detail: String },
    #[error("credential field '{0}' cannot be blank")]
    BlankCredentialField(&'static str),
    #[error("unsupported currency '{0}'; only USD is supported")]
    UnsupportedCurrency(String),
    #[error("{kind} feed account must map to an {expected} GL account, got {actual}")]
    FeedAccountTypeMismatch {
        kind: FeedAccountKind,
        expected: AccountType,
        actual: AccountType,
    },
    #[error(
        "this feed's current GL account has posted journal lines; pass force: true with a reason to re-point or unmap it"
    )]
    FeedAccountHasPostedHistory,
    #[error("a non-empty reason (1-500 characters) is required when forcing a feed remap with posted history")]
    RemapReasonRequired,
}

impl ConnectionRuleError {
    pub const fn code(&self) -> &'static str {
        match self {
            ConnectionRuleError::InvalidName => "invalid_connection_name",
            ConnectionRuleError::InvalidExternalRef => "invalid_external_ref",
            ConnectionRuleError::InvalidFeatureName(_) => "invalid_feature_name",
            ConnectionRuleError::CredentialsNotSupported(_) => "credentials_not_supported",
            ConnectionRuleError::CredentialsRequired(_) => "credentials_required",
            ConnectionRuleError::InvalidCredentials { .. } => "invalid_credentials",
            ConnectionRuleError::BlankCredentialField(_) => "blank_credential_field",
            ConnectionRuleError::UnsupportedCurrency(_) => "unsupported_currency",
            ConnectionRuleError::FeedAccountTypeMismatch { .. } => "feed_account_type_mismatch",
            ConnectionRuleError::FeedAccountHasPostedHistory => "feed_account_has_posted_history",
            ConnectionRuleError::RemapReasonRequired => "remap_reason_required",
        }
    }
}

// ── Pure rules ────────────────────────────────────────────────────────────────

/// Default connection features map: `{"feed": true}`.
pub fn default_features() -> BTreeMap<String, bool> {
    let mut map = BTreeMap::new();
    map.insert("feed".to_owned(), true);
    map
}

/// Validates and normalizes a connection name. For CSV, omitting or leaving
/// `name` blank defaults to [`DEFAULT_CSV_CONNECTION_NAME`].
pub fn normalize_connection_name(provider: Provider, raw: Option<&str>) -> Result<String, ConnectionRuleError> {
    let trimmed = raw.map(str::trim).unwrap_or("");
    if trimmed.is_empty() {
        if provider == Provider::Csv {
            return Ok(DEFAULT_CSV_CONNECTION_NAME.to_owned());
        }
        return Err(ConnectionRuleError::InvalidName);
    }
    if trimmed.chars().count() > 200 {
        return Err(ConnectionRuleError::InvalidName);
    }
    Ok(trimmed.to_owned())
}

/// Normalizes an optional `external_ref`. Blank strings become `None` (stored as
/// SQL `NULL`) so connections without an external reference never collide on
/// the unique index.
pub fn normalize_external_ref(raw: Option<&str>) -> Result<Option<String>, ConnectionRuleError> {
    let Some(s) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    if s.chars().count() > 255 {
        return Err(ConnectionRuleError::InvalidExternalRef);
    }
    Ok(Some(s.to_owned()))
}

/// Validates feature flag names in a features map.
pub fn validate_features(features: &BTreeMap<String, bool>) -> Result<(), ConnectionRuleError> {
    for key in features.keys() {
        if key.is_empty()
            || key.len() > 64
            || !key
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        {
            return Err(ConnectionRuleError::InvalidFeatureName(key.clone()));
        }
    }
    Ok(())
}

/// One feature flag transition recorded in `connection.features_updated`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct FeatureChange {
    pub from: Option<bool>,
    pub to: bool,
}

/// Result of merging a feature flag patch into an existing feature map.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergedFeatures {
    pub features: BTreeMap<String, bool>,
    pub changes: BTreeMap<String, FeatureChange>,
}

/// Merges `patch` into `existing` without dropping unspecified keys. Returns
/// the merged map and only the keys whose values actually changed.
pub fn merge_features(
    existing: &BTreeMap<String, bool>,
    patch: &BTreeMap<String, bool>,
) -> Result<MergedFeatures, ConnectionRuleError> {
    validate_features(patch)?;
    let mut features = existing.clone();
    let mut changes = BTreeMap::new();
    for (k, &v) in patch {
        let prev = existing.get(k).copied();
        if prev != Some(v) {
            changes.insert(k.clone(), FeatureChange { from: prev, to: v });
        }
        features.insert(k.clone(), v);
    }
    Ok(MergedFeatures { features, changes })
}

/// Canonical external account ID for a CSV feed attached to `account_id`.
pub fn csv_external_account_id(account_id: Uuid) -> String {
    format!("csv_{account_id}")
}

/// Validates that `currency` is supported (`"USD"` only for now).
pub fn validate_currency(raw: &str) -> Result<&'static str, ConnectionRuleError> {
    if raw.trim() == SUPPORTED_CURRENCY {
        Ok(SUPPORTED_CURRENCY)
    } else {
        Err(ConnectionRuleError::UnsupportedCurrency(raw.to_owned()))
    }
}

/// Enforces that bank feeds map to asset accounts and credit card feeds map to
/// liability accounts.
pub fn validate_feed_account_mapping(
    kind: FeedAccountKind,
    account_type: AccountType,
) -> Result<(), ConnectionRuleError> {
    let expected = kind.expected_account_type();
    if account_type != expected {
        return Err(ConnectionRuleError::FeedAccountTypeMismatch {
            kind,
            expected,
            actual: account_type,
        });
    }
    Ok(())
}

/// Outcome of validating a feed account remap request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemapDecision {
    /// Target equals current `account_id` — no write needed.
    NoChange,
    /// Mapping change is permitted.
    Allow { forced: bool, reason: Option<String> },
}

/// Enforces the single feed-remap rule across all callers (UI, REST, MCP):
/// re-pointing or unmapping a feed whose current GL account already has posted
/// journal lines is refused unless `force: true` is paired with a non-empty
/// `reason`.
pub fn validate_feed_remap(
    current_account_id: Option<Uuid>,
    target_account_id: Option<Uuid>,
    current_account_has_posted_lines: bool,
    force: bool,
    reason: Option<&str>,
) -> Result<RemapDecision, ConnectionRuleError> {
    if current_account_id == target_account_id {
        return Ok(RemapDecision::NoChange);
    }

    let trimmed_reason = reason.map(str::trim).filter(|s| !s.is_empty());

    if current_account_id.is_some() && current_account_has_posted_lines {
        if !force {
            return Err(ConnectionRuleError::FeedAccountHasPostedHistory);
        }
        let Some(r) = trimmed_reason else {
            return Err(ConnectionRuleError::RemapReasonRequired);
        };
        if r.chars().count() > 500 {
            return Err(ConnectionRuleError::RemapReasonRequired);
        }
        return Ok(RemapDecision::Allow {
            forced: true,
            reason: Some(r.to_owned()),
        });
    }

    if let Some(r) = trimmed_reason
        && r.chars().count() > 500
    {
        return Err(ConnectionRuleError::RemapReasonRequired);
    }

    Ok(RemapDecision::Allow {
        forced: false,
        reason: trimmed_reason.map(str::to_owned),
    })
}

fn trim_required_field(field: &'static str, raw: String) -> Result<String, ConnectionRuleError> {
    let s = raw.trim();
    if s.is_empty() {
        return Err(ConnectionRuleError::BlankCredentialField(field));
    }
    Ok(s.to_owned())
}

fn trim_optional_field(raw: Option<String>) -> Option<String> {
    raw.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty())
}

/// Validates and parses initial credentials for `connection.create`.
pub fn parse_new_credentials(
    provider: Provider,
    raw: Option<Value>,
) -> Result<ProviderCredentials, ConnectionRuleError> {
    match provider {
        Provider::Csv | Provider::StripeFc => {
            if let Some(v) = raw {
                let is_empty_obj = v.as_object().is_some_and(|m| m.is_empty());
                if !v.is_null() && !is_empty_obj {
                    return Err(ConnectionRuleError::CredentialsNotSupported(provider));
                }
            }
            Ok(match provider {
                Provider::Csv => ProviderCredentials::Csv,
                Provider::StripeFc => ProviderCredentials::StripeFc,
                _ => unreachable!(),
            })
        }
        Provider::Mercury => {
            let v = raw.ok_or(ConnectionRuleError::CredentialsRequired(provider))?;
            if !v.is_object() {
                return Err(ConnectionRuleError::CredentialsRequired(provider));
            }
            let parsed: MercuryCredentials =
                serde_json::from_value(v).map_err(|e| ConnectionRuleError::InvalidCredentials {
                    provider,
                    detail: e.to_string(),
                })?;
            Ok(ProviderCredentials::Mercury(MercuryCredentials {
                api_key: trim_required_field("api_key", parsed.api_key)?,
                base_url: trim_optional_field(parsed.base_url),
                webhook_id: trim_optional_field(parsed.webhook_id),
                webhook_secret: trim_optional_field(parsed.webhook_secret),
            }))
        }
        Provider::Ramp => {
            let v = raw.ok_or(ConnectionRuleError::CredentialsRequired(provider))?;
            if !v.is_object() {
                return Err(ConnectionRuleError::CredentialsRequired(provider));
            }
            let parsed: RampCredentials =
                serde_json::from_value(v).map_err(|e| ConnectionRuleError::InvalidCredentials {
                    provider,
                    detail: e.to_string(),
                })?;
            Ok(ProviderCredentials::Ramp(RampCredentials {
                client_id: trim_required_field("client_id", parsed.client_id)?,
                client_secret: trim_required_field("client_secret", parsed.client_secret)?,
            }))
        }
        Provider::StripeBalance => {
            let v = raw.ok_or(ConnectionRuleError::CredentialsRequired(provider))?;
            if !v.is_object() {
                return Err(ConnectionRuleError::CredentialsRequired(provider));
            }
            let parsed: StripeBalanceCredentials =
                serde_json::from_value(v).map_err(|e| ConnectionRuleError::InvalidCredentials {
                    provider,
                    detail: e.to_string(),
                })?;
            Ok(ProviderCredentials::StripeBalance(StripeBalanceCredentials {
                api_key: trim_required_field("api_key", parsed.api_key)?,
            }))
        }
    }
}

/// Merges rotated credential fields onto `existing`, preserving any untouched
/// fields (such as Mercury `webhook_id` / `webhook_secret`). Returns the merged
/// credentials and the sorted list of rotated field NAMES (never values).
pub fn merge_credentials(
    existing: Option<&ProviderCredentials>,
    provider: Provider,
    raw_patch: Value,
) -> Result<(ProviderCredentials, Vec<String>), ConnectionRuleError> {
    if !provider.requires_credentials() {
        return Err(ConnectionRuleError::CredentialsNotSupported(provider));
    }
    if !raw_patch.is_object() {
        return Err(ConnectionRuleError::CredentialsRequired(provider));
    }

    match provider {
        Provider::Mercury => {
            let patch: MercuryCredentialsPatch =
                serde_json::from_value(raw_patch).map_err(|e| ConnectionRuleError::InvalidCredentials {
                    provider,
                    detail: e.to_string(),
                })?;
            let mut fields = Vec::new();
            let base = match existing {
                Some(ProviderCredentials::Mercury(c)) => Some(c),
                Some(_) => {
                    return Err(ConnectionRuleError::InvalidCredentials {
                        provider,
                        detail: "stored credential provider mismatch".into(),
                    });
                }
                None => None,
            };

            let api_key = match patch.api_key {
                Some(v) => {
                    fields.push("api_key".to_owned());
                    trim_required_field("api_key", v)?
                }
                None => base
                    .map(|c| c.api_key.clone())
                    .ok_or(ConnectionRuleError::CredentialsRequired(provider))?,
            };
            let base_url = match patch.base_url {
                Some(v) => {
                    fields.push("base_url".to_owned());
                    Some(trim_required_field("base_url", v)?)
                }
                None => base.and_then(|c| c.base_url.clone()),
            };
            let webhook_id = match patch.webhook_id {
                Some(v) => {
                    fields.push("webhook_id".to_owned());
                    Some(trim_required_field("webhook_id", v)?)
                }
                None => base.and_then(|c| c.webhook_id.clone()),
            };
            let webhook_secret = match patch.webhook_secret {
                Some(v) => {
                    fields.push("webhook_secret".to_owned());
                    Some(trim_required_field("webhook_secret", v)?)
                }
                None => base.and_then(|c| c.webhook_secret.clone()),
            };

            if fields.is_empty() {
                return Err(ConnectionRuleError::CredentialsRequired(provider));
            }
            fields.sort();
            Ok((
                ProviderCredentials::Mercury(MercuryCredentials {
                    api_key,
                    base_url,
                    webhook_id,
                    webhook_secret,
                }),
                fields,
            ))
        }
        Provider::Ramp => {
            let patch: RampCredentialsPatch =
                serde_json::from_value(raw_patch).map_err(|e| ConnectionRuleError::InvalidCredentials {
                    provider,
                    detail: e.to_string(),
                })?;
            let mut fields = Vec::new();
            let base = match existing {
                Some(ProviderCredentials::Ramp(c)) => Some(c),
                Some(_) => {
                    return Err(ConnectionRuleError::InvalidCredentials {
                        provider,
                        detail: "stored credential provider mismatch".into(),
                    });
                }
                None => None,
            };

            let client_id = match patch.client_id {
                Some(v) => {
                    fields.push("client_id".to_owned());
                    trim_required_field("client_id", v)?
                }
                None => base
                    .map(|c| c.client_id.clone())
                    .ok_or(ConnectionRuleError::CredentialsRequired(provider))?,
            };
            let client_secret = match patch.client_secret {
                Some(v) => {
                    fields.push("client_secret".to_owned());
                    trim_required_field("client_secret", v)?
                }
                None => base
                    .map(|c| c.client_secret.clone())
                    .ok_or(ConnectionRuleError::CredentialsRequired(provider))?,
            };

            if fields.is_empty() {
                return Err(ConnectionRuleError::CredentialsRequired(provider));
            }
            fields.sort();
            Ok((
                ProviderCredentials::Ramp(RampCredentials {
                    client_id,
                    client_secret,
                }),
                fields,
            ))
        }
        Provider::StripeBalance => {
            let patch: StripeBalanceCredentialsPatch =
                serde_json::from_value(raw_patch).map_err(|e| ConnectionRuleError::InvalidCredentials {
                    provider,
                    detail: e.to_string(),
                })?;
            let mut fields = Vec::new();
            let api_key = match patch.api_key {
                Some(v) => {
                    fields.push("api_key".to_owned());
                    trim_required_field("api_key", v)?
                }
                None => return Err(ConnectionRuleError::CredentialsRequired(provider)),
            };
            fields.sort();
            Ok((
                ProviderCredentials::StripeBalance(StripeBalanceCredentials { api_key }),
                fields,
            ))
        }
        Provider::Csv | Provider::StripeFc => unreachable!(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use serde_json::json;

    #[test]
    fn provider_status_and_kind_round_trip() {
        for p in Provider::ALL {
            assert_eq!(Provider::parse(p.as_str()), Some(p));
            assert_eq!(p.to_string().parse::<Provider>().unwrap(), p);
        }
        assert!(Provider::parse("plaid").is_none());
        assert!(Provider::parse("teller").is_none());
        assert!(Provider::parse("rentvine").is_none());

        for s in [
            ConnectionStatus::Active,
            ConnectionStatus::Disabled,
            ConnectionStatus::Error,
            ConnectionStatus::PendingData,
        ] {
            assert_eq!(ConnectionStatus::parse(s.as_str()), Some(s));
        }

        for k in [FeedAccountKind::Bank, FeedAccountKind::CreditCard] {
            assert_eq!(FeedAccountKind::parse(k.as_str()), Some(k));
        }
    }

    #[test]
    fn csv_name_defaults_and_other_providers_require_name() {
        assert_eq!(
            normalize_connection_name(Provider::Csv, None).unwrap(),
            DEFAULT_CSV_CONNECTION_NAME
        );
        assert_eq!(
            normalize_connection_name(Provider::Csv, Some("   ")).unwrap(),
            DEFAULT_CSV_CONNECTION_NAME
        );
        assert_eq!(
            normalize_connection_name(Provider::Csv, Some("  Bank CSV  ")).unwrap(),
            "Bank CSV"
        );
        assert_eq!(
            normalize_connection_name(Provider::Mercury, None),
            Err(ConnectionRuleError::InvalidName)
        );
        assert_eq!(
            normalize_connection_name(Provider::Mercury, Some("  ")),
            Err(ConnectionRuleError::InvalidName)
        );
    }

    #[test]
    fn external_ref_blank_becomes_none() {
        assert_eq!(normalize_external_ref(None).unwrap(), None);
        assert_eq!(normalize_external_ref(Some("")).unwrap(), None);
        assert_eq!(normalize_external_ref(Some("   \t\n  ")).unwrap(), None);
        assert_eq!(
            normalize_external_ref(Some("  fcs_123  ")).unwrap(),
            Some("fcs_123".to_owned())
        );
    }

    #[test]
    fn feed_kind_account_type_rules() {
        assert!(validate_feed_account_mapping(FeedAccountKind::Bank, AccountType::Asset).is_ok());
        assert!(validate_feed_account_mapping(FeedAccountKind::CreditCard, AccountType::Liability).is_ok());

        for ty in [
            AccountType::Liability,
            AccountType::Equity,
            AccountType::Revenue,
            AccountType::Expense,
        ] {
            assert_eq!(
                validate_feed_account_mapping(FeedAccountKind::Bank, ty)
                    .unwrap_err()
                    .code(),
                "feed_account_type_mismatch"
            );
        }
        for ty in [
            AccountType::Asset,
            AccountType::Equity,
            AccountType::Revenue,
            AccountType::Expense,
        ] {
            assert_eq!(
                validate_feed_account_mapping(FeedAccountKind::CreditCard, ty)
                    .unwrap_err()
                    .code(),
                "feed_account_type_mismatch"
            );
        }
    }

    #[test]
    fn remap_policy_enforces_force_and_reason_for_posted_history() {
        let a = Uuid::from_u128(1);
        let b = Uuid::from_u128(2);

        // No change
        assert_eq!(
            validate_feed_remap(Some(a), Some(a), true, false, None).unwrap(),
            RemapDecision::NoChange
        );
        // Unmapped -> mapped: always allowed
        assert_eq!(
            validate_feed_remap(None, Some(a), false, false, None).unwrap(),
            RemapDecision::Allow {
                forced: false,
                reason: None
            }
        );
        // No posted history: remap or unmap allowed without force
        assert_eq!(
            validate_feed_remap(Some(a), Some(b), false, false, None).unwrap(),
            RemapDecision::Allow {
                forced: false,
                reason: None
            }
        );
        assert_eq!(
            validate_feed_remap(Some(a), None, false, false, None).unwrap(),
            RemapDecision::Allow {
                forced: false,
                reason: None
            }
        );
        // Posted history without force: refused
        assert_eq!(
            validate_feed_remap(Some(a), Some(b), true, false, Some("moving")).unwrap_err(),
            ConnectionRuleError::FeedAccountHasPostedHistory
        );
        assert_eq!(
            validate_feed_remap(Some(a), None, true, false, None).unwrap_err(),
            ConnectionRuleError::FeedAccountHasPostedHistory
        );
        // Posted history with force but missing/blank reason: refused
        assert_eq!(
            validate_feed_remap(Some(a), Some(b), true, true, None).unwrap_err(),
            ConnectionRuleError::RemapReasonRequired
        );
        assert_eq!(
            validate_feed_remap(Some(a), Some(b), true, true, Some("   ")).unwrap_err(),
            ConnectionRuleError::RemapReasonRequired
        );
        // Posted history with force and reason: allowed
        assert_eq!(
            validate_feed_remap(Some(a), Some(b), true, true, Some("  reconciled new GL  ")).unwrap(),
            RemapDecision::Allow {
                forced: true,
                reason: Some("reconciled new GL".to_owned()),
            }
        );
    }

    #[test]
    fn credential_debug_redacts_all_secrets() {
        let m = ProviderCredentials::Mercury(MercuryCredentials {
            api_key: "fake-mercury-secret-key".into(),
            base_url: Some("https://sandbox.example.test".into()),
            webhook_id: Some("wh_fake_123".into()),
            webhook_secret: Some("fake-webhook-secret".into()),
        });
        let dbg = format!("{m:?}");
        assert!(!dbg.contains("fake-mercury-secret-key"));
        assert!(!dbg.contains("fake-webhook-secret"));
        assert!(!dbg.contains("wh_fake_123"));

        let r = ProviderCredentials::Ramp(RampCredentials {
            client_id: "fake-ramp-id".into(),
            client_secret: "fake-ramp-secret".into(),
        });
        let dbg_r = format!("{r:?}");
        assert!(!dbg_r.contains("fake-ramp-id"));
        assert!(!dbg_r.contains("fake-ramp-secret"));

        let s = ProviderCredentials::StripeBalance(StripeBalanceCredentials {
            api_key: "fake-stripe-key".into(),
        });
        let dbg_s = format!("{s:?}");
        assert!(!dbg_s.contains("fake-stripe-key"));
    }

    #[test]
    fn merge_credentials_preserves_untouched_fields_and_rejects_blanks() {
        let existing = ProviderCredentials::Mercury(MercuryCredentials {
            api_key: "fake-old-token".into(),
            base_url: Some("https://sandbox.example.test".into()),
            webhook_id: Some("wh_fake_123".into()),
            webhook_secret: Some("fake-wh-secret".into()),
        });

        let (merged, fields) = merge_credentials(
            Some(&existing),
            Provider::Mercury,
            json!({ "api_key": "  fake-new-token  " }),
        )
        .unwrap();
        assert_eq!(fields, vec!["api_key"]);
        assert_eq!(
            merged,
            ProviderCredentials::Mercury(MercuryCredentials {
                api_key: "fake-new-token".into(),
                base_url: Some("https://sandbox.example.test".into()),
                webhook_id: Some("wh_fake_123".into()),
                webhook_secret: Some("fake-wh-secret".into()),
            })
        );

        // Blank field rejected rather than blanking the working key.
        assert_eq!(
            merge_credentials(Some(&existing), Provider::Mercury, json!({ "api_key": "   " })).unwrap_err(),
            ConnectionRuleError::BlankCredentialField("api_key")
        );
        // Empty object rejected.
        assert_eq!(
            merge_credentials(Some(&existing), Provider::Mercury, json!({})).unwrap_err(),
            ConnectionRuleError::CredentialsRequired(Provider::Mercury)
        );
        // Unknown field rejected.
        assert_eq!(
            merge_credentials(Some(&existing), Provider::Mercury, json!({ "bogus": "x" }))
                .unwrap_err()
                .code(),
            "invalid_credentials"
        );
        // Non-credentialed providers refused.
        assert_eq!(
            merge_credentials(None, Provider::Csv, json!({ "api_key": "x" })).unwrap_err(),
            ConnectionRuleError::CredentialsNotSupported(Provider::Csv)
        );
    }

    #[test]
    fn merge_features_merges_without_dropping_existing_keys() {
        let existing = default_features();
        let mut patch = BTreeMap::new();
        patch.insert("statements".to_owned(), true);
        let MergedFeatures {
            features: merged,
            changes,
        } = merge_features(&existing, &patch).unwrap();
        assert_eq!(merged.get("feed"), Some(&true));
        assert_eq!(merged.get("statements"), Some(&true));
        assert_eq!(changes.len(), 1);
        assert_eq!(changes.get("statements"), Some(&FeatureChange { from: None, to: true }));

        // Re-applying same patch yields no changes.
        let again = merge_features(&merged, &patch).unwrap();
        assert!(again.changes.is_empty());
    }

    proptest! {
        #[test]
        fn remap_with_posted_history_never_succeeds_without_force_and_reason(
            a_id in any::<u128>(),
            b_id in any::<u128>(),
            force in any::<bool>(),
            reason in prop::option::of("[ \t\n]{0,5}"),
        ) {
            prop_assume!(a_id != b_id);
            let res = validate_feed_remap(
                Some(Uuid::from_u128(a_id)),
                Some(Uuid::from_u128(b_id)),
                true,
                force,
                reason.as_deref(),
            );
            prop_assert!(res.is_err());
        }

        #[test]
        fn feature_merge_preserves_unmentioned_keys(
            init_feed in any::<bool>(),
            init_other in any::<bool>(),
            patch_val in any::<bool>(),
        ) {
            let mut existing = BTreeMap::new();
            existing.insert("feed".to_owned(), init_feed);
            existing.insert("statements".to_owned(), init_other);
            let mut patch = BTreeMap::new();
            patch.insert("feed".to_owned(), patch_val);

            let MergedFeatures { features: merged, .. } = merge_features(&existing, &patch).unwrap();
            prop_assert_eq!(merged.get("feed"), Some(&patch_val));
            prop_assert_eq!(merged.get("statements"), Some(&init_other));
        }
    }
}
