//! Stripe Connect payout transport abstraction (issue #59).
//!
//! Three implementations are provided:
//! - [`UnconfiguredStripePayouts`]: default when Stripe Connect is not
//!   configured; reports no connected account so post-import skips the step
//!   without making any network calls.
//! - [`HttpStripePayouts`]: real Stripe REST API implementation behind
//!   configuration (`--stripe-secret-key-env`, `--stripe-api-base-url`, and
//!   optional fallback `--stripe-connect-account-id-env`). Both the secret key
//!   and optional fallback connected account ID are loaded via secret-env
//!   indirection and redacted from [`fmt::Debug`] and logs. Per-company
//!   connected account IDs stored via Stripe Connect onboarding (#77) take
//!   precedence over the optional server-wide fallback.
//! - [`FakeStripePayouts`]: pure in-memory fake for tests (no network calls).

use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Mutex;
use std::time::Duration;

use chrono::{DateTime, NaiveDate};
use reqwest::header::{ACCEPT, AUTHORIZATION, HeaderValue};
use serde::Deserialize;
use serde_json::Value;
use url::Url;
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::stripe_payout::{StripeBalanceTransaction, StripePayout};

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Default Stripe API base URL.
pub const DEFAULT_STRIPE_API_BASE_URL: &str = "https://api.stripe.com";

const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const PAGE_LIMIT: usize = 100;
const MAX_PAGES: usize = 100;

/// Errors returned by a [`StripePayouts`] implementation.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum StripePayoutsError {
    #[error("invalid Stripe payouts configuration: {0}")]
    Config(String),
    #[error("Stripe API request failed: {0}")]
    Transport(String),
    #[error("Stripe API returned HTTP {status}: {message}")]
    HttpStatus { status: u16, message: String },
    #[error("invalid Stripe API response: {0}")]
    InvalidResponse(String),
}

/// Transport trait for reading Stripe Connect paid payouts and their balance
/// transactions.
pub trait StripePayouts: Send + Sync {
    /// Whether this client is configured to contact Stripe (or a test fake).
    /// Returns `false` for [`UnconfiguredStripePayouts`].
    fn is_configured(&self) -> bool;

    /// Returns a fallback Stripe Connect account ID (`acct_...`) when
    /// `company_settings.stripe_connect_account_id` is unset.
    ///
    /// Per-company connected accounts persisted by Stripe Connect onboarding
    /// (#77) always take precedence. Single-tenant hosts that have not
    /// onboarded via Stripe Connect may supply a server-wide fallback via
    /// `--stripe-connect-account-id-env`.
    fn connected_account_for(&self, company_id: Uuid) -> Option<String>;

    /// Lists paid payouts on `connected_account_id` arriving within `[from, to]`
    /// (inclusive UTC calendar dates).
    fn list_paid_payouts<'a>(
        &'a self,
        connected_account_id: &'a str,
        from: NaiveDate,
        to: NaiveDate,
    ) -> BoxFuture<'a, Result<Vec<StripePayout>, StripePayoutsError>>;

    /// Lists every balance transaction belonging to `payout_id` on
    /// `connected_account_id` (following Stripe pagination).
    fn list_balance_transactions<'a>(
        &'a self,
        connected_account_id: &'a str,
        payout_id: &'a str,
    ) -> BoxFuture<'a, Result<Vec<StripeBalanceTransaction>, StripePayoutsError>>;
}

/// Default [`StripePayouts`] when Stripe Connect is not configured.
#[derive(Debug, Clone, Copy, Default)]
pub struct UnconfiguredStripePayouts;

impl StripePayouts for UnconfiguredStripePayouts {
    fn is_configured(&self) -> bool {
        false
    }

    fn connected_account_for(&self, _company_id: Uuid) -> Option<String> {
        None
    }

    fn list_paid_payouts<'a>(
        &'a self,
        _connected_account_id: &'a str,
        _from: NaiveDate,
        _to: NaiveDate,
    ) -> BoxFuture<'a, Result<Vec<StripePayout>, StripePayoutsError>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn list_balance_transactions<'a>(
        &'a self,
        _connected_account_id: &'a str,
        _payout_id: &'a str,
    ) -> BoxFuture<'a, Result<Vec<StripeBalanceTransaction>, StripePayoutsError>> {
        Box::pin(async { Ok(Vec::new()) })
    }
}

/// Configuration for [`HttpStripePayouts`].
///
/// `secret_key` and the optional fallback `connected_account_id` are loaded via
/// secret-env indirection and redacted from [`fmt::Debug`].
///
/// When `connected_account_id` is `None` (the default), payout settlement uses
/// each company's own `company_settings.stripe_connect_account_id` from
/// Postgres. When `Some`, it acts only as a fallback for companies that have
/// not onboarded via Stripe Connect.
#[derive(Clone)]
pub struct StripeHttpConfig {
    pub api_base_url: String,
    pub secret_key: String,
    pub connected_account_id: Option<String>,
}

impl fmt::Debug for StripeHttpConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StripeHttpConfig")
            .field("api_base_url", &self.api_base_url)
            .field("secret_key", &"[REDACTED]")
            .field(
                "connected_account_id",
                &self.connected_account_id.as_ref().map(|_| "[REDACTED]"),
            )
            .finish()
    }
}

/// Real HTTP [`StripePayouts`] client speaking Stripe's v1 REST API.
#[derive(Clone)]
pub struct HttpStripePayouts {
    base_url: String,
    secret_key: String,
    /// Optional server-wide fallback connected account ID when a company has
    /// not onboarded its own Stripe Connect account.
    connected_account_id: Option<String>,
    http: reqwest::Client,
}

impl fmt::Debug for HttpStripePayouts {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HttpStripePayouts")
            .field("base_url", &self.base_url)
            .field("secret_key", &"[REDACTED]")
            .field(
                "connected_account_id",
                &self.connected_account_id.as_ref().map(|_| "[REDACTED]"),
            )
            .finish()
    }
}

impl HttpStripePayouts {
    pub fn new(config: StripeHttpConfig) -> Result<Self, StripePayoutsError> {
        let raw_base = config.api_base_url.trim().trim_end_matches('/').to_owned();
        let parsed = Url::parse(&raw_base)
            .map_err(|e| StripePayoutsError::Config(format!("invalid Stripe API base URL: {e}")))?;
        if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
            return Err(StripePayoutsError::Config(
                "Stripe API base URL must use http or https with a host".into(),
            ));
        }
        if !parsed.username().is_empty() || parsed.password().is_some() || parsed.fragment().is_some() {
            return Err(StripePayoutsError::Config(
                "Stripe API base URL must not include credentials or a fragment".into(),
            ));
        }
        let secret_key = config.secret_key.trim().to_owned();
        if secret_key.is_empty() {
            return Err(StripePayoutsError::Config("Stripe secret key must not be empty".into()));
        }
        let connected_account_id = match config.connected_account_id {
            Some(raw) => {
                let trimmed = raw.trim().to_owned();
                if trimmed.is_empty() {
                    return Err(StripePayoutsError::Config(
                        "Stripe connected account ID must not be empty".into(),
                    ));
                }
                HeaderValue::from_str(&trimmed).map_err(|_| {
                    StripePayoutsError::Config("Stripe connected account ID contains invalid header characters".into())
                })?;
                Some(trimmed)
            }
            None => None,
        };
        HeaderValue::from_str(&format!("Bearer {secret_key}"))
            .map_err(|_| StripePayoutsError::Config("Stripe secret key contains invalid header characters".into()))?;

        let http = reqwest::Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| StripePayoutsError::Config(format!("failed to build HTTP client: {e}")))?;

        Ok(Self {
            base_url: raw_base,
            secret_key,
            connected_account_id,
            http,
        })
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    fn payouts_url(
        &self,
        from: NaiveDate,
        to: NaiveDate,
        starting_after: Option<&str>,
    ) -> Result<Url, StripePayoutsError> {
        let mut url = Url::parse(&format!("{}/v1/payouts", self.base_url))
            .map_err(|e| StripePayoutsError::Config(format!("failed to build payouts URL: {e}")))?;
        let gte = from
            .and_hms_opt(0, 0, 0)
            .expect("valid start of day")
            .and_utc()
            .timestamp();
        let lte = to
            .and_hms_opt(23, 59, 59)
            .expect("valid end of day")
            .and_utc()
            .timestamp();
        {
            let mut pairs = url.query_pairs_mut();
            pairs.append_pair("status", "paid");
            pairs.append_pair("limit", &PAGE_LIMIT.to_string());
            pairs.append_pair("arrival_date[gte]", &gte.to_string());
            pairs.append_pair("arrival_date[lte]", &lte.to_string());
            if let Some(cursor) = starting_after {
                pairs.append_pair("starting_after", cursor);
            }
        }
        Ok(url)
    }

    fn balance_transactions_url(
        &self,
        payout_id: &str,
        starting_after: Option<&str>,
    ) -> Result<Url, StripePayoutsError> {
        let mut url = Url::parse(&format!("{}/v1/balance_transactions", self.base_url))
            .map_err(|e| StripePayoutsError::Config(format!("failed to build balance_transactions URL: {e}")))?;
        {
            let mut pairs = url.query_pairs_mut();
            pairs.append_pair("payout", payout_id);
            pairs.append_pair("limit", &PAGE_LIMIT.to_string());
            pairs.append_pair("expand[]", "data.source");
            if let Some(cursor) = starting_after {
                pairs.append_pair("starting_after", cursor);
            }
        }
        Ok(url)
    }

    async fn get_json<T: for<'de> Deserialize<'de>>(
        &self,
        url: Url,
        connected_account_id: &str,
    ) -> Result<T, StripePayoutsError> {
        let resp = self
            .http
            .get(url)
            .header(AUTHORIZATION, format!("Bearer {}", self.secret_key))
            .header("Stripe-Account", connected_account_id)
            .header(ACCEPT, "application/json")
            .send()
            .await
            .map_err(|e| StripePayoutsError::Transport(e.without_url().to_string()))?;

        let status = resp.status();
        let body = resp
            .text()
            .await
            .map_err(|e| StripePayoutsError::Transport(e.without_url().to_string()))?;

        if !status.is_success() {
            let message = parse_stripe_error_message(&body).unwrap_or_else(|| "unexpected error response".to_owned());
            return Err(StripePayoutsError::HttpStatus {
                status: status.as_u16(),
                message,
            });
        }

        serde_json::from_str::<T>(&body).map_err(|e| StripePayoutsError::InvalidResponse(e.to_string()))
    }
}

impl StripePayouts for HttpStripePayouts {
    fn is_configured(&self) -> bool {
        true
    }

    fn connected_account_for(&self, _company_id: Uuid) -> Option<String> {
        self.connected_account_id.clone()
    }

    fn list_paid_payouts<'a>(
        &'a self,
        connected_account_id: &'a str,
        from: NaiveDate,
        to: NaiveDate,
    ) -> BoxFuture<'a, Result<Vec<StripePayout>, StripePayoutsError>> {
        Box::pin(async move {
            let mut out = Vec::new();
            let mut cursor: Option<String> = None;

            for _ in 0..MAX_PAGES {
                let url = self.payouts_url(from, to, cursor.as_deref())?;
                let page: StripeListPage<StripePayoutDto> = self.get_json(url, connected_account_id).await?;
                let last_id = page.data.last().map(|p| p.id.clone());

                for dto in page.data {
                    if dto.status.as_deref().is_some_and(|s| s != "paid") {
                        continue;
                    }
                    let payout = dto.into_domain()?;
                    if payout.arrival_date >= from && payout.arrival_date <= to {
                        out.push(payout);
                    }
                }

                if !page.has_more {
                    return Ok(out);
                }
                let Some(next) = last_id else {
                    return Err(StripePayoutsError::InvalidResponse(
                        "Stripe payouts page returned has_more=true with empty data".into(),
                    ));
                };
                cursor = Some(next);
            }

            Err(StripePayoutsError::InvalidResponse(format!(
                "Stripe payouts pagination exceeded {MAX_PAGES} pages"
            )))
        })
    }

    fn list_balance_transactions<'a>(
        &'a self,
        connected_account_id: &'a str,
        payout_id: &'a str,
    ) -> BoxFuture<'a, Result<Vec<StripeBalanceTransaction>, StripePayoutsError>> {
        Box::pin(async move {
            let mut out = Vec::new();
            let mut cursor: Option<String> = None;

            for _ in 0..MAX_PAGES {
                let url = self.balance_transactions_url(payout_id, cursor.as_deref())?;
                let page: StripeListPage<StripeBalanceTransactionDto> =
                    self.get_json(url, connected_account_id).await?;
                let last_id = page.data.last().map(|bt| bt.id.clone());

                for dto in page.data {
                    out.push(dto.into_domain());
                }

                if !page.has_more {
                    return Ok(out);
                }
                let Some(next) = last_id else {
                    return Err(StripePayoutsError::InvalidResponse(
                        "Stripe balance_transactions page returned has_more=true with empty data".into(),
                    ));
                };
                cursor = Some(next);
            }

            Err(StripePayoutsError::InvalidResponse(format!(
                "Stripe balance_transactions pagination exceeded {MAX_PAGES} pages"
            )))
        })
    }
}

#[derive(Debug, Deserialize)]
struct StripeListPage<T> {
    data: Vec<T>,
    #[serde(default)]
    has_more: bool,
}

#[derive(Debug, Deserialize)]
struct StripePayoutDto {
    id: String,
    amount: i64,
    arrival_date: i64,
    #[serde(default = "default_usd")]
    currency: String,
    status: Option<String>,
}

fn default_usd() -> String {
    "usd".to_owned()
}

impl StripePayoutDto {
    fn into_domain(self) -> Result<StripePayout, StripePayoutsError> {
        let arrival_date = DateTime::from_timestamp(self.arrival_date, 0)
            .ok_or_else(|| {
                StripePayoutsError::InvalidResponse(format!(
                    "payout {} has invalid arrival_date timestamp {}",
                    self.id, self.arrival_date
                ))
            })?
            .date_naive();
        Ok(StripePayout {
            id: self.id,
            amount_cents: Cents(self.amount),
            arrival_date,
            currency: self.currency.to_ascii_lowercase(),
        })
    }
}

#[derive(Debug, Deserialize)]
struct StripeBalanceTransactionDto {
    id: String,
    #[serde(rename = "type")]
    kind: String,
    amount: i64,
    fee: i64,
    net: i64,
    #[serde(default)]
    source: Value,
}

impl StripeBalanceTransactionDto {
    fn into_domain(self) -> StripeBalanceTransaction {
        let payment_intent_id = extract_payment_intent(&self.source);
        StripeBalanceTransaction {
            id: self.id,
            kind: self.kind,
            amount_cents: Cents(self.amount),
            fee_cents: Cents(self.fee),
            net_cents: Cents(self.net),
            payment_intent_id,
        }
    }
}

/// Extracts `source.payment_intent` whether Stripe returns it as a string
/// (`"pi_..."`) or an expanded object (`{ "id": "pi_..." }`).
fn extract_payment_intent(source: &Value) -> Option<String> {
    let pi = source.as_object()?.get("payment_intent")?;
    match pi {
        Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_owned()),
        Value::Object(obj) => obj
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
        _ => None,
    }
}

fn parse_stripe_error_message(body: &str) -> Option<String> {
    let val: Value = serde_json::from_str(body).ok()?;
    val.get("error")?
        .get("message")?
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.chars().take(300).collect())
}

// ── In-memory fake for tests ──────────────────────────────────────────────────

#[derive(Debug, Default)]
struct FakeStripePayoutsState {
    company_accounts: HashMap<Uuid, String>,
    payouts_by_account: HashMap<String, Vec<StripePayout>>,
    balance_txns_by_payout: HashMap<(String, String), Vec<StripeBalanceTransaction>>,
    fail_list_payouts: Option<String>,
    fail_balance_txns: HashMap<String, String>,
    list_payouts_calls: usize,
    list_balance_txns_calls: usize,
}

/// Pure in-memory fake [`StripePayouts`] for integration and unit tests.
/// Makes zero network calls.
#[derive(Debug, Default)]
pub struct FakeStripePayouts {
    state: Mutex<FakeStripePayoutsState>,
}

impl FakeStripePayouts {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_company_account(&self, company_id: Uuid, connected_account_id: impl Into<String>) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .company_accounts
            .insert(company_id, connected_account_id.into());
    }

    pub fn clear_company_account(&self, company_id: Uuid) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .company_accounts
            .remove(&company_id);
    }

    pub fn add_payout(
        &self,
        connected_account_id: impl Into<String>,
        payout: StripePayout,
        balance_transactions: Vec<StripeBalanceTransaction>,
    ) {
        let acct = connected_account_id.into();
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let payout_id = payout.id.clone();
        st.payouts_by_account.entry(acct.clone()).or_default().push(payout);
        st.balance_txns_by_payout
            .insert((acct, payout_id), balance_transactions);
    }

    pub fn clear_payouts(&self) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.payouts_by_account.clear();
        st.balance_txns_by_payout.clear();
    }

    pub fn fail_list_payouts(&self, message: impl Into<String>) {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).fail_list_payouts = Some(message.into());
    }

    pub fn clear_list_payouts_failure(&self) {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).fail_list_payouts = None;
    }

    pub fn fail_balance_transactions(&self, payout_id: impl Into<String>, message: impl Into<String>) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .fail_balance_txns
            .insert(payout_id.into(), message.into());
    }

    pub fn list_payouts_calls(&self) -> usize {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).list_payouts_calls
    }

    pub fn list_balance_transactions_calls(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .list_balance_txns_calls
    }
}

impl StripePayouts for FakeStripePayouts {
    fn is_configured(&self) -> bool {
        true
    }

    fn connected_account_for(&self, company_id: Uuid) -> Option<String> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .company_accounts
            .get(&company_id)
            .cloned()
    }

    fn list_paid_payouts<'a>(
        &'a self,
        connected_account_id: &'a str,
        from: NaiveDate,
        to: NaiveDate,
    ) -> BoxFuture<'a, Result<Vec<StripePayout>, StripePayoutsError>> {
        Box::pin(async move {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.list_payouts_calls += 1;
            if let Some(ref msg) = st.fail_list_payouts {
                return Err(StripePayoutsError::Transport(msg.clone()));
            }
            let payouts = st
                .payouts_by_account
                .get(connected_account_id)
                .map(|list| {
                    list.iter()
                        .filter(|p| p.arrival_date >= from && p.arrival_date <= to)
                        .cloned()
                        .collect()
                })
                .unwrap_or_default();
            Ok(payouts)
        })
    }

    fn list_balance_transactions<'a>(
        &'a self,
        connected_account_id: &'a str,
        payout_id: &'a str,
    ) -> BoxFuture<'a, Result<Vec<StripeBalanceTransaction>, StripePayoutsError>> {
        Box::pin(async move {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.list_balance_txns_calls += 1;
            if let Some(msg) = st.fail_balance_txns.get(payout_id) {
                return Err(StripePayoutsError::Transport(msg.clone()));
            }
            let txns = st
                .balance_txns_by_payout
                .get(&(connected_account_id.to_owned(), payout_id.to_owned()))
                .cloned()
                .unwrap_or_default();
            Ok(txns)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(y: i32, m: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, day).unwrap()
    }

    #[test]
    fn http_config_validates_and_redacts_secrets_and_account_id() {
        let secret = "sk_test_super_secret_never_log";
        let acct = "acct_test_secret_connect_account";
        let cfg = StripeHttpConfig {
            api_base_url: "https://api.stripe.com/".into(),
            secret_key: secret.into(),
            connected_account_id: Some(acct.into()),
        };
        let cfg_dbg = format!("{cfg:?}");
        assert!(!cfg_dbg.contains(secret));
        assert!(!cfg_dbg.contains(acct));
        assert!(cfg_dbg.contains("[REDACTED]"));

        let client = HttpStripePayouts::new(cfg).unwrap();
        let client_dbg = format!("{client:?}");
        assert!(!client_dbg.contains(secret));
        assert!(!client_dbg.contains(acct));
        assert_eq!(client.base_url(), "https://api.stripe.com");
        assert!(client.is_configured());
        assert_eq!(client.connected_account_for(Uuid::now_v7()).as_deref(), Some(acct));

        // Works without a server-wide fallback connected account ID (per-company mode).
        let per_company = HttpStripePayouts::new(StripeHttpConfig {
            api_base_url: "https://api.stripe.com".into(),
            secret_key: secret.into(),
            connected_account_id: None,
        })
        .unwrap();
        assert!(per_company.is_configured());
        assert_eq!(per_company.connected_account_for(Uuid::now_v7()), None);

        // Rejects empty secret, empty fallback account, bad URL scheme, credentials in URL.
        for bad in [
            StripeHttpConfig {
                api_base_url: "https://api.stripe.com".into(),
                secret_key: "".into(),
                connected_account_id: Some(acct.into()),
            },
            StripeHttpConfig {
                api_base_url: "https://api.stripe.com".into(),
                secret_key: secret.into(),
                connected_account_id: Some("   ".into()),
            },
            StripeHttpConfig {
                api_base_url: "ftp://api.stripe.com".into(),
                secret_key: secret.into(),
                connected_account_id: Some(acct.into()),
            },
            StripeHttpConfig {
                api_base_url: "https://user:pass@api.stripe.com".into(),
                secret_key: secret.into(),
                connected_account_id: Some(acct.into()),
            },
        ] {
            assert!(HttpStripePayouts::new(bad).is_err());
        }
    }

    #[test]
    fn http_client_builds_expected_stripe_urls_and_parses_dtos() {
        let client = HttpStripePayouts::new(StripeHttpConfig {
            api_base_url: DEFAULT_STRIPE_API_BASE_URL.into(),
            secret_key: "sk_test_fake_example".into(),
            connected_account_id: Some("acct_example".into()),
        })
        .unwrap();

        let payouts_url = client
            .payouts_url(d(2026, 10, 2), d(2026, 10, 12), Some("po_prev"))
            .unwrap();
        assert_eq!(payouts_url.path(), "/v1/payouts");
        let qs: HashMap<String, String> = payouts_url.query_pairs().into_owned().collect();
        assert_eq!(qs.get("status").map(String::as_str), Some("paid"));
        assert_eq!(qs.get("limit").map(String::as_str), Some("100"));
        assert_eq!(qs.get("starting_after").map(String::as_str), Some("po_prev"));
        assert!(qs.contains_key("arrival_date[gte]"));
        assert!(qs.contains_key("arrival_date[lte]"));

        let bt_url = client.balance_transactions_url("po_alpha", None).unwrap();
        assert_eq!(bt_url.path(), "/v1/balance_transactions");
        let bt_qs: HashMap<String, String> = bt_url.query_pairs().into_owned().collect();
        assert_eq!(bt_qs.get("payout").map(String::as_str), Some("po_alpha"));
        assert_eq!(bt_qs.get("expand[]").map(String::as_str), Some("data.source"));

        // Parse payout DTO.
        let page: StripeListPage<StripePayoutDto> = serde_json::from_str(
            r#"{
                "data": [{
                    "id": "po_alpha",
                    "amount": 473450,
                    "arrival_date": 1791331200,
                    "currency": "USD",
                    "status": "paid"
                }],
                "has_more": false
            }"#,
        )
        .unwrap();
        let payout = page.data.into_iter().next().unwrap().into_domain().unwrap();
        assert_eq!(payout.id, "po_alpha");
        assert_eq!(payout.amount_cents, Cents(473_450));
        assert_eq!(payout.arrival_date, d(2026, 10, 7));
        assert_eq!(payout.currency, "usd");

        // Parse balance transactions with string payment_intent, expanded object
        // payment_intent, and string/null source.
        let bt_page: StripeListPage<StripeBalanceTransactionDto> = serde_json::from_str(
            r#"{
                "data": [
                    { "id": "txn_po", "type": "payout", "amount": -473450, "fee": 0, "net": -473450, "source": "po_alpha" },
                    { "id": "txn_1", "type": "payment", "amount": 474100, "fee": 500, "net": 473600, "source": { "id": "ch_1", "payment_intent": "pi_string" } },
                    { "id": "txn_2", "type": "charge", "amount": 10000, "fee": 300, "net": 9700, "source": { "id": "ch_2", "payment_intent": { "id": "pi_expanded" } } },
                    { "id": "txn_fee", "type": "stripe_fee", "amount": -150, "fee": 0, "net": -150, "source": null }
                ],
                "has_more": false
            }"#,
        )
        .unwrap();
        let txns: Vec<StripeBalanceTransaction> = bt_page.data.into_iter().map(|d| d.into_domain()).collect();
        assert_eq!(txns[0].payment_intent_id, None);
        assert_eq!(txns[1].payment_intent_id.as_deref(), Some("pi_string"));
        assert_eq!(txns[2].payment_intent_id.as_deref(), Some("pi_expanded"));
        assert_eq!(txns[3].payment_intent_id, None);

        assert_eq!(
            parse_stripe_error_message(r#"{"error":{"message":"No such payout"}}"#).as_deref(),
            Some("No such payout")
        );
    }

    #[tokio::test]
    async fn fake_stripe_payouts_filters_by_window_and_tracks_calls() {
        let fake = FakeStripePayouts::new();
        let company = Uuid::now_v7();
        assert_eq!(fake.connected_account_for(company), None);

        fake.set_company_account(company, "acct_test");
        assert_eq!(fake.connected_account_for(company).as_deref(), Some("acct_test"));

        fake.add_payout(
            "acct_test",
            StripePayout {
                id: "po_in".into(),
                amount_cents: Cents(10_000),
                arrival_date: d(2026, 10, 7),
                currency: "usd".into(),
            },
            Vec::new(),
        );
        fake.add_payout(
            "acct_test",
            StripePayout {
                id: "po_out".into(),
                amount_cents: Cents(20_000),
                arrival_date: d(2026, 10, 25),
                currency: "usd".into(),
            },
            Vec::new(),
        );

        let list = fake
            .list_paid_payouts("acct_test", d(2026, 10, 2), d(2026, 10, 12))
            .await
            .unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].id, "po_in");
        assert_eq!(fake.list_payouts_calls(), 1);
    }
}
