//! Stripe Connect onboarding transport abstraction and inbound webhook handler
//! (issue #77).
//!
//! Three client implementations are provided:
//! - [`UnconfiguredStripeConnect`]: default when Stripe Connect is not
//!   configured; refuses onboarding API calls and skips remote OAuth
//!   deauthorization without making network calls.
//! - [`HttpStripeConnect`]: real Stripe REST API client behind configuration
//!   (`--stripe-secret-key-env`, `--stripe-api-base-url`,
//!   `--stripe-connect-base-url`, `--stripe-connect-client-id-env`). Secrets
//!   are loaded via env indirection and redacted from [`fmt::Debug`] and logs.
//! - [`FakeStripeConnect`]: pure in-memory fake for tests (zero network calls).
//!
//! Disconnecting never calls `DELETE /v1/accounts/{id}` so disconnecting a
//! company from VisiBooks never destroys the customer's Stripe account.

use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use axum::Json;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, Utc};
use reqwest::header::{ACCEPT, AUTHORIZATION, HeaderValue};
use serde::Deserialize;
use serde_json::{Value, json};
use url::Url;
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::stripe_connect::{parse_stripe_webhook_event, verify_stripe_webhook_signature};
use visibooks_store::events::{self, ActorKind, NewEvent};
use visibooks_store::stripe_connect as store_connect;

use crate::AppState;
use crate::stripe_payouts::DEFAULT_STRIPE_API_BASE_URL;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Default Stripe Connect OAuth base URL (used for `/oauth/deauthorize`).
pub const DEFAULT_STRIPE_CONNECT_BASE_URL: &str = "https://connect.stripe.com";

/// Inbound Stripe Connect webhook endpoint path.
pub const STRIPE_CONNECT_WEBHOOK_PATH: &str = "/webhooks/stripe_connect";

/// Maximum accepted Stripe Connect webhook request body size (256 KiB).
pub const MAX_STRIPE_WEBHOOK_BODY_BYTES: usize = 256 * 1024;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// Stripe connected account summary returned by `create_account` and
/// `retrieve_account`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectedAccount {
    pub id: String,
    pub charges_enabled: bool,
    pub details_submitted: bool,
    pub payouts_enabled: bool,
}

/// Stripe Account Link returned by `create_account_link`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountLink {
    pub url: String,
    pub expires_at: Option<DateTime<Utc>>,
}

/// Request parameters for creating a Stripe Checkout Session on a connected
/// account (`POST /v1/checkout/sessions` with `Stripe-Account`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateCheckoutSessionRequest {
    pub account_id: String,
    pub currency: String,
    pub line_item_name: String,
    pub unit_amount_cents: Cents,
    pub payment_method_types: Vec<String>,
    pub request_three_d_secure: String,
    pub application_fee_amount_cents: Cents,
    pub invoice_id: Uuid,
    pub company_id: Uuid,
    pub customer_email: Option<String>,
    pub success_url: String,
    pub cancel_url: String,
}

/// Stripe Checkout Session returned by `create_checkout_session`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckoutSession {
    pub id: String,
    pub url: String,
}

/// Balance transaction fee breakdown attached to a settled Stripe charge.
/// Every amount is integer cents straight from Stripe (never computed by us).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StripePaymentBalanceTransaction {
    pub id: String,
    pub amount_cents: Cents,
    pub fee_cents: Cents,
    pub net_cents: Cents,
}

/// Stripe PaymentIntent retrieved from a connected account with
/// `expand[]=latest_charge.balance_transaction`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StripePaymentIntent {
    pub id: String,
    pub amount_cents: Cents,
    pub payment_method_types: Vec<String>,
    /// Actual payment method type on `latest_charge.payment_method_details.type`
    /// when available (e.g. `"card"` or `"us_bank_account"`).
    pub charge_payment_method_type: Option<String>,
    /// Expanded balance transaction from `latest_charge.balance_transaction`,
    /// when already created by Stripe.
    pub balance_transaction: Option<StripePaymentBalanceTransaction>,
    /// Unexpanded balance transaction ID (`txn_...`) when Stripe returned a
    /// string reference instead of an expanded object.
    pub balance_transaction_id: Option<String>,
}

/// Result of attempting to deauthorize a connected account at Stripe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeauthorizeOutcome {
    /// Successfully revoked our platform OAuth connection at Stripe without
    /// deleting the customer's Stripe account.
    Deauthorized,
    /// Skipped remote call (e.g., no OAuth client ID configured or transport
    /// unconfigured); local settings are still cleared.
    Skipped,
}

/// Errors returned by a [`StripeConnect`] implementation.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum StripeConnectError {
    #[error("Stripe Connect is not configured")]
    NotConfigured,
    #[error("invalid Stripe Connect configuration: {0}")]
    Config(String),
    #[error("Stripe API request failed: {0}")]
    Transport(String),
    #[error("Stripe API returned HTTP {status}: {message}")]
    HttpStatus { status: u16, message: String },
    #[error("invalid Stripe API response: {0}")]
    InvalidResponse(String),
}

/// Transport trait for Stripe Connect Standard onboarding and OAuth
/// deauthorization.
pub trait StripeConnect: Send + Sync {
    /// Creates a new Standard connected account (`POST /v1/accounts`, `type=standard`).
    fn create_account(&self) -> BoxFuture<'_, Result<ConnectedAccount, StripeConnectError>>;

    /// Creates an onboarding Account Link (`POST /v1/account_links`,
    /// `type=account_onboarding`) returning to `return_url` / `refresh_url`.
    fn create_account_link<'a>(
        &'a self,
        account_id: &'a str,
        return_url: &'a str,
        refresh_url: &'a str,
    ) -> BoxFuture<'a, Result<AccountLink, StripeConnectError>>;

    /// Retrieves a connected account (`GET /v1/accounts/{account_id}`).
    fn retrieve_account<'a>(
        &'a self,
        account_id: &'a str,
    ) -> BoxFuture<'a, Result<ConnectedAccount, StripeConnectError>>;

    /// Deauthorizes our platform from the connected account (`POST /oauth/deauthorize`)
    /// without deleting the customer's Stripe account.
    fn deauthorize<'a>(&'a self, account_id: &'a str) -> BoxFuture<'a, Result<DeauthorizeOutcome, StripeConnectError>>;

    /// Creates a Checkout Session (`POST /v1/checkout/sessions`) on the
    /// company's connected account (`Stripe-Account` header).
    fn create_checkout_session<'a>(
        &'a self,
        req: &'a CreateCheckoutSessionRequest,
    ) -> BoxFuture<'a, Result<CheckoutSession, StripeConnectError>>;

    /// Retrieves a PaymentIntent (`GET /v1/payment_intents/{id}` with
    /// `expand[]=latest_charge.balance_transaction`) on the connected account.
    fn retrieve_payment_intent<'a>(
        &'a self,
        account_id: &'a str,
        payment_intent_id: &'a str,
    ) -> BoxFuture<'a, Result<StripePaymentIntent, StripeConnectError>>;

    /// Retrieves a single balance transaction (`GET /v1/balance_transactions/{id}`)
    /// on the connected account to read Stripe's exact fee in integer cents.
    fn retrieve_balance_transaction<'a>(
        &'a self,
        account_id: &'a str,
        balance_transaction_id: &'a str,
    ) -> BoxFuture<'a, Result<StripePaymentBalanceTransaction, StripeConnectError>>;
}

/// Default [`StripeConnect`] when Stripe Connect is not configured.
#[derive(Debug, Clone, Copy, Default)]
pub struct UnconfiguredStripeConnect;

impl StripeConnect for UnconfiguredStripeConnect {
    fn create_account(&self) -> BoxFuture<'_, Result<ConnectedAccount, StripeConnectError>> {
        Box::pin(async { Err(StripeConnectError::NotConfigured) })
    }

    fn create_account_link<'a>(
        &'a self,
        _account_id: &'a str,
        _return_url: &'a str,
        _refresh_url: &'a str,
    ) -> BoxFuture<'a, Result<AccountLink, StripeConnectError>> {
        Box::pin(async { Err(StripeConnectError::NotConfigured) })
    }

    fn retrieve_account<'a>(
        &'a self,
        _account_id: &'a str,
    ) -> BoxFuture<'a, Result<ConnectedAccount, StripeConnectError>> {
        Box::pin(async { Err(StripeConnectError::NotConfigured) })
    }

    fn deauthorize<'a>(
        &'a self,
        _account_id: &'a str,
    ) -> BoxFuture<'a, Result<DeauthorizeOutcome, StripeConnectError>> {
        Box::pin(async { Ok(DeauthorizeOutcome::Skipped) })
    }

    fn create_checkout_session<'a>(
        &'a self,
        _req: &'a CreateCheckoutSessionRequest,
    ) -> BoxFuture<'a, Result<CheckoutSession, StripeConnectError>> {
        Box::pin(async { Err(StripeConnectError::NotConfigured) })
    }

    fn retrieve_payment_intent<'a>(
        &'a self,
        _account_id: &'a str,
        _payment_intent_id: &'a str,
    ) -> BoxFuture<'a, Result<StripePaymentIntent, StripeConnectError>> {
        Box::pin(async { Err(StripeConnectError::NotConfigured) })
    }

    fn retrieve_balance_transaction<'a>(
        &'a self,
        _account_id: &'a str,
        _balance_transaction_id: &'a str,
    ) -> BoxFuture<'a, Result<StripePaymentBalanceTransaction, StripeConnectError>> {
        Box::pin(async { Err(StripeConnectError::NotConfigured) })
    }
}

/// Validates a configured URL (`http` or `https` with a host, no credentials or
/// fragment).
pub fn validate_stripe_url(raw: &str, label: &str) -> Result<String, StripeConnectError> {
    let trimmed = raw.trim().trim_end_matches('/').to_owned();
    let parsed = Url::parse(&trimmed).map_err(|e| StripeConnectError::Config(format!("invalid {label}: {e}")))?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return Err(StripeConnectError::Config(format!(
            "{label} must use http or https with a host"
        )));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() || parsed.fragment().is_some() {
        return Err(StripeConnectError::Config(format!(
            "{label} must not include credentials or a fragment"
        )));
    }
    Ok(trimmed)
}

/// Validates a Stripe Connect onboarding return URL (preserves its exact path
/// without stripping trailing slashes unless empty).
pub fn validate_return_url(raw: &str) -> Result<String, StripeConnectError> {
    let trimmed = raw.trim().to_owned();
    let parsed = Url::parse(&trimmed)
        .map_err(|e| StripeConnectError::Config(format!("invalid Stripe Connect return URL: {e}")))?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return Err(StripeConnectError::Config(
            "Stripe Connect return URL must use http or https with a host".into(),
        ));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() || parsed.fragment().is_some() {
        return Err(StripeConnectError::Config(
            "Stripe Connect return URL must not include credentials or a fragment".into(),
        ));
    }
    Ok(trimmed)
}

fn validate_account_id_segment(account_id: &str) -> Result<&str, StripeConnectError> {
    let trimmed = account_id.trim();
    if trimmed.is_empty()
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err(StripeConnectError::Config(
            "Stripe connected account ID contains invalid characters".into(),
        ));
    }
    Ok(trimmed)
}

/// Configuration for [`HttpStripeConnect`]. Secrets are redacted from
/// [`fmt::Debug`].
#[derive(Clone)]
pub struct StripeConnectHttpConfig {
    pub api_base_url: String,
    pub connect_base_url: String,
    pub secret_key: String,
    /// Optional Stripe Connect OAuth client ID (`ca_...`) used by
    /// `POST /oauth/deauthorize` on disconnect.
    pub client_id: Option<String>,
}

impl Default for StripeConnectHttpConfig {
    fn default() -> Self {
        Self {
            api_base_url: DEFAULT_STRIPE_API_BASE_URL.to_owned(),
            connect_base_url: DEFAULT_STRIPE_CONNECT_BASE_URL.to_owned(),
            secret_key: String::new(),
            client_id: None,
        }
    }
}

impl fmt::Debug for StripeConnectHttpConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StripeConnectHttpConfig")
            .field("api_base_url", &self.api_base_url)
            .field("connect_base_url", &self.connect_base_url)
            .field("secret_key", &"[REDACTED]")
            .field("client_id", &self.client_id.as_ref().map(|_| "[REDACTED]"))
            .finish()
    }
}

/// Real HTTP [`StripeConnect`] client speaking Stripe's v1 REST API and
/// Connect OAuth deauthorize endpoint.
#[derive(Clone)]
pub struct HttpStripeConnect {
    api_base_url: String,
    connect_base_url: String,
    secret_key: String,
    client_id: Option<String>,
    http: reqwest::Client,
}

impl fmt::Debug for HttpStripeConnect {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HttpStripeConnect")
            .field("api_base_url", &self.api_base_url)
            .field("connect_base_url", &self.connect_base_url)
            .field("secret_key", &"[REDACTED]")
            .field("client_id", &self.client_id.as_ref().map(|_| "[REDACTED]"))
            .finish()
    }
}

impl HttpStripeConnect {
    pub fn new(config: StripeConnectHttpConfig) -> Result<Self, StripeConnectError> {
        let api_base_url = validate_stripe_url(&config.api_base_url, "Stripe API base URL")?;
        let connect_base_url = validate_stripe_url(&config.connect_base_url, "Stripe Connect base URL")?;
        let secret_key = config.secret_key.trim().to_owned();
        if secret_key.is_empty() {
            return Err(StripeConnectError::Config("Stripe secret key must not be empty".into()));
        }
        HeaderValue::from_str(&format!("Bearer {secret_key}"))
            .map_err(|_| StripeConnectError::Config("Stripe secret key contains invalid header characters".into()))?;
        let client_id = config.client_id.map(|c| c.trim().to_owned()).filter(|c| !c.is_empty());

        let http = reqwest::Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| StripeConnectError::Config(format!("failed to build HTTP client: {e}")))?;

        Ok(Self {
            api_base_url,
            connect_base_url,
            secret_key,
            client_id,
            http,
        })
    }

    pub fn api_base_url(&self) -> &str {
        &self.api_base_url
    }

    pub fn connect_base_url(&self) -> &str {
        &self.connect_base_url
    }

    pub fn has_client_id(&self) -> bool {
        self.client_id.is_some()
    }

    fn accounts_url(&self) -> Result<Url, StripeConnectError> {
        Url::parse(&format!("{}/v1/accounts", self.api_base_url))
            .map_err(|e| StripeConnectError::Config(format!("failed to build accounts URL: {e}")))
    }

    fn account_url(&self, account_id: &str) -> Result<Url, StripeConnectError> {
        let clean = validate_account_id_segment(account_id)?;
        Url::parse(&format!("{}/v1/accounts/{clean}", self.api_base_url))
            .map_err(|e| StripeConnectError::Config(format!("failed to build account URL: {e}")))
    }

    fn account_links_url(&self) -> Result<Url, StripeConnectError> {
        Url::parse(&format!("{}/v1/account_links", self.api_base_url))
            .map_err(|e| StripeConnectError::Config(format!("failed to build account_links URL: {e}")))
    }

    fn deauthorize_url(&self) -> Result<Url, StripeConnectError> {
        Url::parse(&format!("{}/oauth/deauthorize", self.connect_base_url))
            .map_err(|e| StripeConnectError::Config(format!("failed to build deauthorize URL: {e}")))
    }

    fn checkout_sessions_url(&self) -> Result<Url, StripeConnectError> {
        Url::parse(&format!("{}/v1/checkout/sessions", self.api_base_url))
            .map_err(|e| StripeConnectError::Config(format!("failed to build checkout_sessions URL: {e}")))
    }

    fn payment_intent_url(&self, payment_intent_id: &str) -> Result<Url, StripeConnectError> {
        let clean = validate_account_id_segment(payment_intent_id)?;
        let mut url = Url::parse(&format!("{}/v1/payment_intents/{clean}", self.api_base_url))
            .map_err(|e| StripeConnectError::Config(format!("failed to build payment_intent URL: {e}")))?;
        url.query_pairs_mut()
            .append_pair("expand[]", "latest_charge.balance_transaction");
        Ok(url)
    }

    fn balance_transaction_url(&self, balance_transaction_id: &str) -> Result<Url, StripeConnectError> {
        let clean = validate_account_id_segment(balance_transaction_id)?;
        Url::parse(&format!("{}/v1/balance_transactions/{clean}", self.api_base_url))
            .map_err(|e| StripeConnectError::Config(format!("failed to build balance_transaction URL: {e}")))
    }

    async fn post_form_json<T: for<'de> Deserialize<'de>>(
        &self,
        url: Url,
        form: &[(&str, &str)],
    ) -> Result<T, StripeConnectError> {
        let pairs: Vec<(String, String)> = form.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect();
        self.post_form_json_for_account(url, &pairs, None).await
    }

    async fn post_form_json_for_account<T: for<'de> Deserialize<'de>>(
        &self,
        url: Url,
        form: &[(String, String)],
        stripe_account: Option<&str>,
    ) -> Result<T, StripeConnectError> {
        let mut req = self
            .http
            .post(url)
            .header(AUTHORIZATION, format!("Bearer {}", self.secret_key))
            .header(ACCEPT, "application/json");
        if let Some(acct) = stripe_account {
            let clean = validate_account_id_segment(acct)?;
            req = req.header("Stripe-Account", clean);
        }
        let resp = req
            .form(form)
            .send()
            .await
            .map_err(|e| StripeConnectError::Transport(e.without_url().to_string()))?;

        let status = resp.status();
        let body = resp
            .text()
            .await
            .map_err(|e| StripeConnectError::Transport(e.without_url().to_string()))?;

        if !status.is_success() {
            let message = parse_stripe_error_message(&body).unwrap_or_else(|| "unexpected error response".to_owned());
            return Err(StripeConnectError::HttpStatus {
                status: status.as_u16(),
                message,
            });
        }

        serde_json::from_str::<T>(&body).map_err(|e| StripeConnectError::InvalidResponse(e.to_string()))
    }

    async fn get_json<T: for<'de> Deserialize<'de>>(&self, url: Url) -> Result<T, StripeConnectError> {
        self.get_json_for_account(url, None).await
    }

    async fn get_json_for_account<T: for<'de> Deserialize<'de>>(
        &self,
        url: Url,
        stripe_account: Option<&str>,
    ) -> Result<T, StripeConnectError> {
        let mut req = self
            .http
            .get(url)
            .header(AUTHORIZATION, format!("Bearer {}", self.secret_key))
            .header(ACCEPT, "application/json");
        if let Some(acct) = stripe_account {
            let clean = validate_account_id_segment(acct)?;
            req = req.header("Stripe-Account", clean);
        }
        let resp = req
            .send()
            .await
            .map_err(|e| StripeConnectError::Transport(e.without_url().to_string()))?;

        let status = resp.status();
        let body = resp
            .text()
            .await
            .map_err(|e| StripeConnectError::Transport(e.without_url().to_string()))?;

        if !status.is_success() {
            let message = parse_stripe_error_message(&body).unwrap_or_else(|| "unexpected error response".to_owned());
            return Err(StripeConnectError::HttpStatus {
                status: status.as_u16(),
                message,
            });
        }

        serde_json::from_str::<T>(&body).map_err(|e| StripeConnectError::InvalidResponse(e.to_string()))
    }
}

/// Builds the exact form-encoded parameters for `POST /v1/checkout/sessions`.
pub fn build_checkout_session_form(req: &CreateCheckoutSessionRequest) -> Vec<(String, String)> {
    let mut form = Vec::with_capacity(20);
    form.push(("mode".into(), "payment".into()));

    let mut has_card = false;
    for (idx, method) in req.payment_method_types.iter().enumerate() {
        if method.eq_ignore_ascii_case("card") {
            has_card = true;
        }
        form.push((format!("payment_method_types[{idx}]"), method.clone()));
    }
    if has_card && !req.request_three_d_secure.trim().is_empty() {
        form.push((
            "payment_method_options[card][request_three_d_secure]".into(),
            req.request_three_d_secure.trim().to_owned(),
        ));
    }

    form.push((
        "line_items[0][price_data][currency]".into(),
        req.currency.trim().to_ascii_lowercase(),
    ));
    form.push((
        "line_items[0][price_data][product_data][name]".into(),
        req.line_item_name.clone(),
    ));
    form.push((
        "line_items[0][price_data][unit_amount]".into(),
        req.unit_amount_cents.0.to_string(),
    ));
    form.push(("line_items[0][quantity]".into(), "1".into()));

    form.push((
        "payment_intent_data[application_fee_amount]".into(),
        req.application_fee_amount_cents.0.to_string(),
    ));
    form.push((
        "payment_intent_data[metadata][invoice_id]".into(),
        req.invoice_id.to_string(),
    ));
    form.push((
        "payment_intent_data[metadata][company_id]".into(),
        req.company_id.to_string(),
    ));

    form.push(("metadata[invoice_id]".into(), req.invoice_id.to_string()));
    form.push(("metadata[company_id]".into(), req.company_id.to_string()));
    form.push(("success_url".into(), req.success_url.clone()));
    form.push(("cancel_url".into(), req.cancel_url.clone()));

    if let Some(email) = req.customer_email.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        form.push(("customer_email".into(), email.to_owned()));
    }

    form
}

impl StripeConnect for HttpStripeConnect {
    fn create_account(&self) -> BoxFuture<'_, Result<ConnectedAccount, StripeConnectError>> {
        Box::pin(async move {
            let url = self.accounts_url()?;
            let dto: StripeAccountDto = self.post_form_json(url, &[("type", "standard")]).await?;
            dto.into_domain()
        })
    }

    fn create_account_link<'a>(
        &'a self,
        account_id: &'a str,
        return_url: &'a str,
        refresh_url: &'a str,
    ) -> BoxFuture<'a, Result<AccountLink, StripeConnectError>> {
        Box::pin(async move {
            let clean = validate_account_id_segment(account_id)?;
            let url = self.account_links_url()?;
            let dto: StripeAccountLinkDto = self
                .post_form_json(
                    url,
                    &[
                        ("account", clean),
                        ("return_url", return_url),
                        ("refresh_url", refresh_url),
                        ("type", "account_onboarding"),
                    ],
                )
                .await?;
            dto.into_domain()
        })
    }

    fn retrieve_account<'a>(
        &'a self,
        account_id: &'a str,
    ) -> BoxFuture<'a, Result<ConnectedAccount, StripeConnectError>> {
        Box::pin(async move {
            let url = self.account_url(account_id)?;
            let dto: StripeAccountDto = self.get_json(url).await?;
            dto.into_domain()
        })
    }

    fn deauthorize<'a>(&'a self, account_id: &'a str) -> BoxFuture<'a, Result<DeauthorizeOutcome, StripeConnectError>> {
        Box::pin(async move {
            let Some(ref client_id) = self.client_id else {
                return Ok(DeauthorizeOutcome::Skipped);
            };
            let clean = validate_account_id_segment(account_id)?;
            let url = self.deauthorize_url()?;
            let _: Value = self
                .post_form_json(url, &[("client_id", client_id.as_str()), ("stripe_user_id", clean)])
                .await?;
            Ok(DeauthorizeOutcome::Deauthorized)
        })
    }

    fn create_checkout_session<'a>(
        &'a self,
        req: &'a CreateCheckoutSessionRequest,
    ) -> BoxFuture<'a, Result<CheckoutSession, StripeConnectError>> {
        Box::pin(async move {
            let url = self.checkout_sessions_url()?;
            let form = build_checkout_session_form(req);
            let dto: StripeCheckoutSessionDto = self
                .post_form_json_for_account(url, &form, Some(&req.account_id))
                .await?;
            dto.into_domain()
        })
    }

    fn retrieve_payment_intent<'a>(
        &'a self,
        account_id: &'a str,
        payment_intent_id: &'a str,
    ) -> BoxFuture<'a, Result<StripePaymentIntent, StripeConnectError>> {
        Box::pin(async move {
            let url = self.payment_intent_url(payment_intent_id)?;
            let dto: StripePaymentIntentDto = self.get_json_for_account(url, Some(account_id)).await?;
            dto.into_domain()
        })
    }

    fn retrieve_balance_transaction<'a>(
        &'a self,
        account_id: &'a str,
        balance_transaction_id: &'a str,
    ) -> BoxFuture<'a, Result<StripePaymentBalanceTransaction, StripeConnectError>> {
        Box::pin(async move {
            let url = self.balance_transaction_url(balance_transaction_id)?;
            let dto: StripeBalanceTransactionDto = self.get_json_for_account(url, Some(account_id)).await?;
            dto.into_domain()
        })
    }
}

#[derive(Debug, Deserialize)]
struct StripeCheckoutSessionDto {
    id: String,
    #[serde(default)]
    url: Option<String>,
}

impl StripeCheckoutSessionDto {
    fn into_domain(self) -> Result<CheckoutSession, StripeConnectError> {
        let id = self.id.trim().to_owned();
        if id.is_empty() {
            return Err(StripeConnectError::InvalidResponse(
                "Stripe checkout session response had empty id".into(),
            ));
        }
        let url = self
            .url
            .map(|u| u.trim().to_owned())
            .filter(|u| !u.is_empty())
            .ok_or_else(|| StripeConnectError::InvalidResponse("Stripe checkout session response had no url".into()))?;
        Ok(CheckoutSession { id, url })
    }
}

#[derive(Debug, Deserialize)]
struct StripeBalanceTransactionDto {
    id: String,
    #[serde(default)]
    amount: i64,
    #[serde(default)]
    fee: i64,
    #[serde(default)]
    net: i64,
}

impl StripeBalanceTransactionDto {
    fn into_domain(self) -> Result<StripePaymentBalanceTransaction, StripeConnectError> {
        let id = self.id.trim().to_owned();
        if id.is_empty() {
            return Err(StripeConnectError::InvalidResponse(
                "Stripe balance transaction response had empty id".into(),
            ));
        }
        Ok(StripePaymentBalanceTransaction {
            id,
            amount_cents: Cents(self.amount),
            fee_cents: Cents(self.fee),
            net_cents: Cents(self.net),
        })
    }
}

#[derive(Debug, Deserialize)]
struct StripePaymentIntentDto {
    id: String,
    #[serde(default)]
    amount: i64,
    #[serde(default)]
    payment_method_types: Vec<String>,
    #[serde(default)]
    latest_charge: Option<Value>,
}

impl StripePaymentIntentDto {
    fn into_domain(self) -> Result<StripePaymentIntent, StripeConnectError> {
        let id = self.id.trim().to_owned();
        if id.is_empty() {
            return Err(StripeConnectError::InvalidResponse(
                "Stripe payment intent response had empty id".into(),
            ));
        }
        let mut charge_payment_method_type = None;
        let mut balance_transaction = None;
        let mut balance_transaction_id = None;

        if let Some(Value::Object(charge)) = self.latest_charge {
            charge_payment_method_type = charge
                .get("payment_method_details")
                .and_then(|d| d.get("type"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);

            match charge.get("balance_transaction") {
                Some(Value::Object(bt_obj)) => {
                    let bt_dto: StripeBalanceTransactionDto = serde_json::from_value(Value::Object(bt_obj.clone()))
                        .map_err(|e| StripeConnectError::InvalidResponse(e.to_string()))?;
                    let bt = bt_dto.into_domain()?;
                    balance_transaction_id = Some(bt.id.clone());
                    balance_transaction = Some(bt);
                }
                Some(Value::String(bt_id)) => {
                    let t = bt_id.trim();
                    if !t.is_empty() {
                        balance_transaction_id = Some(t.to_owned());
                    }
                }
                _ => {}
            }
        }

        Ok(StripePaymentIntent {
            id,
            amount_cents: Cents(self.amount),
            payment_method_types: self.payment_method_types,
            charge_payment_method_type,
            balance_transaction,
            balance_transaction_id,
        })
    }
}

#[derive(Debug, Deserialize)]
struct StripeAccountDto {
    id: String,
    #[serde(default)]
    charges_enabled: bool,
    #[serde(default)]
    details_submitted: bool,
    #[serde(default)]
    payouts_enabled: bool,
}

impl StripeAccountDto {
    fn into_domain(self) -> Result<ConnectedAccount, StripeConnectError> {
        let id = self.id.trim().to_owned();
        if id.is_empty() {
            return Err(StripeConnectError::InvalidResponse(
                "Stripe account response had empty id".into(),
            ));
        }
        Ok(ConnectedAccount {
            id,
            charges_enabled: self.charges_enabled,
            details_submitted: self.details_submitted,
            payouts_enabled: self.payouts_enabled,
        })
    }
}

#[derive(Debug, Deserialize)]
struct StripeAccountLinkDto {
    url: String,
    #[serde(default)]
    expires_at: Option<i64>,
}

impl StripeAccountLinkDto {
    fn into_domain(self) -> Result<AccountLink, StripeConnectError> {
        let url = self.url.trim().to_owned();
        if url.is_empty() {
            return Err(StripeConnectError::InvalidResponse(
                "Stripe account link response had empty url".into(),
            ));
        }
        let expires_at = match self.expires_at {
            Some(ts) => Some(DateTime::from_timestamp(ts, 0).ok_or_else(|| {
                StripeConnectError::InvalidResponse(format!("account link has invalid expires_at timestamp {ts}"))
            })?),
            None => None,
        };
        Ok(AccountLink { url, expires_at })
    }
}

fn parse_stripe_error_message(body: &str) -> Option<String> {
    let val: Value = serde_json::from_str(body).ok()?;
    if let Some(msg) = val
        .get("error")
        .and_then(|e| e.get("message"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(msg.chars().take(300).collect());
    }
    // OAuth endpoints return `{"error": "...", "error_description": "..."}`.
    val.get("error_description")
        .or_else(|| val.get("error"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.chars().take(300).collect())
}

// ── Inbound Stripe Connect webhook configuration & handler ───────────────────

/// Configuration for verifying inbound Stripe Connect webhook signatures
/// (`Stripe-Signature`). Secrets are redacted from [`fmt::Debug`] and logs.
#[derive(Clone)]
pub struct StripeConnectWebhookConfig {
    secrets: Vec<Vec<u8>>,
}

impl fmt::Debug for StripeConnectWebhookConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StripeConnectWebhookConfig")
            .field("secret_count", &self.secrets.len())
            .field("secrets", &"[REDACTED]")
            .finish()
    }
}

impl StripeConnectWebhookConfig {
    pub fn new(primary_secret: impl AsRef<[u8]>) -> anyhow::Result<Self> {
        let primary = primary_secret.as_ref();
        if primary.is_empty() {
            anyhow::bail!("Stripe Connect webhook secret must not be empty");
        }
        Ok(Self {
            secrets: vec![primary.to_vec()],
        })
    }

    /// Adds a previous signing secret to accept during zero-downtime rotation.
    pub fn with_previous(mut self, previous_secret: impl AsRef<[u8]>) -> anyhow::Result<Self> {
        let prev = previous_secret.as_ref();
        if prev.is_empty() {
            anyhow::bail!("previous Stripe Connect webhook secret must not be empty");
        }
        self.secrets.push(prev.to_vec());
        Ok(self)
    }

    pub fn secret_slices(&self) -> Vec<&[u8]> {
        self.secrets.iter().map(Vec::as_slice).collect()
    }
}

fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|v| v.to_str().ok())
}

/// Handles `POST /webhooks/stripe_connect` for signed Stripe Connect webhooks.
///
/// Verifies `Stripe-Signature` HMAC-SHA256 over the raw body BEFORE parsing
/// JSON, deduplicates events via `processed_stripe_events`, and handles
/// `account.application.deauthorized` idempotently.
pub async fn handle_webhook(State(state): State<AppState>, headers: HeaderMap, body: Bytes) -> Response {
    let Some(cfg) = state.stripe_connect_webhook.as_ref() else {
        tracing::error!("Stripe Connect webhook secret is not configured");
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({
                "error": {
                    "code": "stripe_connect_webhook_not_configured",
                    "message": "Stripe Connect webhook signing secret is not configured"
                }
            })),
        )
            .into_response();
    };

    let now = (state.clock)();
    let secrets = cfg.secret_slices();
    let sig_hdr = header_str(&headers, "stripe-signature");

    // 1. Verify timestamp tolerance and constant-time HMAC BEFORE parsing JSON.
    if let Err(err) = verify_stripe_webhook_signature(&secrets, sig_hdr, &body, now) {
        tracing::warn!(code = err.code(), "Stripe Connect webhook rejected");
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": { "code": err.code(), "message": err.to_string() } })),
        )
            .into_response();
    }

    // 2. Parse and validate the event envelope.
    let event = match parse_stripe_webhook_event(&body) {
        Ok(ev) => ev,
        Err(err) => {
            tracing::warn!(code = err.code(), "Stripe Connect webhook payload invalid");
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": { "code": err.code(), "message": err.to_string() } })),
            )
                .into_response();
        }
    };

    // 3. Checkout session events run through the payment command pipeline
    //    (performing Stripe API lookups outside DB transactions, then
    //    committing processed_stripe_events + payment + GL atomically).
    if matches!(
        event.event_type.as_str(),
        "checkout.session.completed"
            | "checkout.session.async_payment_succeeded"
            | "checkout.session.async_payment_failed"
    ) {
        return crate::stripe_connect_checkout::handle_checkout_event(&state, &event, now).await;
    }

    // 4. Dedupe by event ID and apply effects atomically in one transaction.
    let mut tx = match state.store.begin_unscoped().await {
        Ok(tx) => tx,
        Err(err) => {
            tracing::error!(error = ?err, "failed to open transaction for Stripe Connect webhook");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": { "code": "internal", "message": "internal error" } })),
            )
                .into_response();
        }
    };

    let inserted = match store_connect::record_processed_event(
        &mut tx,
        &event.id,
        &event.event_type,
        event.account.as_deref(),
        now,
    )
    .await
    {
        Ok(v) => v,
        Err(err) => {
            tx.rollback().await.ok();
            tracing::error!(error = ?err, event_id = %event.id, "failed to record Stripe webhook event");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": { "code": "internal", "message": "internal error" } })),
            )
                .into_response();
        }
    };

    if !inserted {
        tx.rollback().await.ok();
        return (
            StatusCode::OK,
            Json(json!({
                "ok": true,
                "duplicate": true,
                "event_id": event.id,
                "type": event.event_type,
            })),
        )
            .into_response();
    }

    let mut deauthorized_company_id = None;
    if event.event_type == "account.application.deauthorized"
        && let Some(ref account_id) = event.account
    {
        match store_connect::company_for_account_id(&mut tx, account_id).await {
            Ok(Some(company_id)) => {
                let apply_res: anyhow::Result<()> = async {
                    sqlx::query("SELECT set_config('visibooks.company_id', $1, true)")
                        .bind(company_id.to_string())
                        .execute(&mut *tx)
                        .await?;
                    store_connect::clear_connection(&mut tx, company_id, now).await?;
                    events::append(
                        &mut tx,
                        NewEvent {
                            company_id,
                            kind: "stripe_connect.deauthorized",
                            entity_id: Some(company_id),
                            actor_kind: ActorKind::System,
                            actor_id: None,
                            command: None,
                            mutation_decision_id: None,
                            run_id: None,
                            payload: &json!({
                                "event_id": event.id,
                                "previous_account_id": account_id,
                            }),
                            at: now,
                        },
                    )
                    .await?;
                    sqlx::query("SELECT set_config('visibooks.company_id', '', true)")
                        .execute(&mut *tx)
                        .await?;
                    Ok(())
                }
                .await;

                if let Err(err) = apply_res {
                    tx.rollback().await.ok();
                    tracing::error!(
                        error = ?err,
                        event_id = %event.id,
                        company_id = %company_id,
                        "failed to apply Stripe Connect deauthorization webhook"
                    );
                    return (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(json!({ "error": { "code": "internal", "message": "internal error" } })),
                    )
                        .into_response();
                }
                deauthorized_company_id = Some(company_id);
                tracing::info!(
                    company_id = %company_id,
                    event_id = %event.id,
                    "Stripe Connect deauthorized via webhook"
                );
            }
            Ok(None) => {
                // Already disconnected or unknown connected account; idempotent no-op.
            }
            Err(err) => {
                tx.rollback().await.ok();
                tracing::error!(error = ?err, event_id = %event.id, "failed to resolve Stripe Connect account");
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "error": { "code": "internal", "message": "internal error" } })),
                )
                    .into_response();
            }
        }
    }

    if let Err(err) = tx.commit().await {
        tracing::error!(error = ?err, event_id = %event.id, "failed to commit Stripe Connect webhook");
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": { "code": "internal", "message": "internal error" } })),
        )
            .into_response();
    }

    (
        StatusCode::OK,
        Json(json!({
            "ok": true,
            "duplicate": false,
            "event_id": event.id,
            "type": event.event_type,
            "deauthorized_company_id": deauthorized_company_id,
        })),
    )
        .into_response()
}

// ── In-memory fake for tests ──────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordedAccountLinkCall {
    pub account_id: String,
    pub return_url: String,
    pub refresh_url: String,
}

static NEXT_FAKE_ACCOUNT_SEQ: AtomicU64 = AtomicU64::new(1);
static NEXT_FAKE_SESSION_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Default)]
struct FakeStripeConnectState {
    accounts: HashMap<String, ConnectedAccount>,
    payment_intents: HashMap<(String, String), StripePaymentIntent>,
    balance_transactions: HashMap<(String, String), StripePaymentBalanceTransaction>,
    created_account_ids: Vec<String>,
    account_link_calls: Vec<RecordedAccountLinkCall>,
    retrieve_calls: Vec<String>,
    deauthorize_calls: Vec<String>,
    checkout_session_calls: Vec<CreateCheckoutSessionRequest>,
    retrieve_payment_intent_calls: Vec<(String, String)>,
    retrieve_balance_transaction_calls: Vec<(String, String)>,
    deauthorize_skipped: bool,
    fail_create_account: Option<String>,
    fail_create_account_link: Option<String>,
    fail_retrieve_account: Option<String>,
    fail_deauthorize: Option<String>,
    fail_create_checkout_session: Option<String>,
    fail_retrieve_payment_intent: Option<String>,
    fail_retrieve_balance_transaction: Option<String>,
}

/// Pure in-memory fake [`StripeConnect`] for unit and integration tests.
/// Makes zero network calls.
#[derive(Debug, Default)]
pub struct FakeStripeConnect {
    state: Mutex<FakeStripeConnectState>,
}

impl FakeStripeConnect {
    pub fn new() -> Self {
        Self::default()
    }

    /// Inserts or replaces an account in the fake's state (e.g. to mark
    /// `charges_enabled = true`).
    pub fn set_account(&self, account: ConnectedAccount) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .accounts
            .insert(account.id.clone(), account);
    }

    /// Marks an existing fake account as having `charges_enabled` set.
    pub fn set_charges_enabled(&self, account_id: &str, charges_enabled: bool) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let entry = st
            .accounts
            .entry(account_id.to_owned())
            .or_insert_with(|| ConnectedAccount {
                id: account_id.to_owned(),
                charges_enabled: false,
                details_submitted: false,
                payouts_enabled: false,
            });
        entry.charges_enabled = charges_enabled;
        entry.details_submitted = charges_enabled;
        entry.payouts_enabled = charges_enabled;
    }

    pub fn set_deauthorize_skipped(&self, skipped: bool) {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).deauthorize_skipped = skipped;
    }

    pub fn fail_create_account(&self, message: Option<String>) {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).fail_create_account = message;
    }

    pub fn fail_create_account_link(&self, message: Option<String>) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .fail_create_account_link = message;
    }

    pub fn fail_retrieve_account(&self, message: Option<String>) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .fail_retrieve_account = message;
    }

    pub fn fail_deauthorize(&self, message: Option<String>) {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).fail_deauthorize = message;
    }

    pub fn created_account_ids(&self) -> Vec<String> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .created_account_ids
            .clone()
    }

    pub fn account_link_calls(&self) -> Vec<RecordedAccountLinkCall> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .account_link_calls
            .clone()
    }

    pub fn retrieve_calls(&self) -> Vec<String> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retrieve_calls
            .clone()
    }

    pub fn deauthorize_calls(&self) -> Vec<String> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .deauthorize_calls
            .clone()
    }

    /// Returns whether `account_id` still exists in the fake Stripe registry
    /// (confirming disconnect never deletes the customer's Stripe account).
    pub fn account_still_exists(&self, account_id: &str) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .accounts
            .contains_key(account_id)
    }

    pub fn set_payment_intent(&self, account_id: &str, pi: StripePaymentIntent) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .payment_intents
            .insert((account_id.to_owned(), pi.id.clone()), pi);
    }

    pub fn set_balance_transaction(&self, account_id: &str, bt: StripePaymentBalanceTransaction) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .balance_transactions
            .insert((account_id.to_owned(), bt.id.clone()), bt);
    }

    pub fn fail_create_checkout_session(&self, message: Option<String>) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .fail_create_checkout_session = message;
    }

    pub fn fail_retrieve_payment_intent(&self, message: Option<String>) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .fail_retrieve_payment_intent = message;
    }

    pub fn fail_retrieve_balance_transaction(&self, message: Option<String>) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .fail_retrieve_balance_transaction = message;
    }

    pub fn checkout_session_calls(&self) -> Vec<CreateCheckoutSessionRequest> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .checkout_session_calls
            .clone()
    }

    pub fn retrieve_payment_intent_calls(&self) -> Vec<(String, String)> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retrieve_payment_intent_calls
            .clone()
    }

    pub fn retrieve_balance_transaction_calls(&self) -> Vec<(String, String)> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retrieve_balance_transaction_calls
            .clone()
    }
}

impl StripeConnect for FakeStripeConnect {
    fn create_account(&self) -> BoxFuture<'_, Result<ConnectedAccount, StripeConnectError>> {
        Box::pin(async move {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(ref msg) = st.fail_create_account {
                return Err(StripeConnectError::Transport(msg.clone()));
            }
            let seq = NEXT_FAKE_ACCOUNT_SEQ.fetch_add(1, Ordering::Relaxed);
            let id = format!("acct_fake_{seq:04}");
            let acct = ConnectedAccount {
                id: id.clone(),
                charges_enabled: false,
                details_submitted: false,
                payouts_enabled: false,
            };
            st.accounts.insert(id.clone(), acct.clone());
            st.created_account_ids.push(id);
            Ok(acct)
        })
    }

    fn create_account_link<'a>(
        &'a self,
        account_id: &'a str,
        return_url: &'a str,
        refresh_url: &'a str,
    ) -> BoxFuture<'a, Result<AccountLink, StripeConnectError>> {
        Box::pin(async move {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(ref msg) = st.fail_create_account_link {
                return Err(StripeConnectError::Transport(msg.clone()));
            }
            st.account_link_calls.push(RecordedAccountLinkCall {
                account_id: account_id.to_owned(),
                return_url: return_url.to_owned(),
                refresh_url: refresh_url.to_owned(),
            });
            let n = st.account_link_calls.len();
            Ok(AccountLink {
                url: format!("https://connect.stripe.test/setup/{account_id}/link-{n}"),
                expires_at: None,
            })
        })
    }

    fn retrieve_account<'a>(
        &'a self,
        account_id: &'a str,
    ) -> BoxFuture<'a, Result<ConnectedAccount, StripeConnectError>> {
        Box::pin(async move {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.retrieve_calls.push(account_id.to_owned());
            if let Some(ref msg) = st.fail_retrieve_account {
                return Err(StripeConnectError::Transport(msg.clone()));
            }
            st.accounts
                .get(account_id)
                .cloned()
                .ok_or_else(|| StripeConnectError::HttpStatus {
                    status: 404,
                    message: format!("No such account: {account_id}"),
                })
        })
    }

    fn deauthorize<'a>(&'a self, account_id: &'a str) -> BoxFuture<'a, Result<DeauthorizeOutcome, StripeConnectError>> {
        Box::pin(async move {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.deauthorize_calls.push(account_id.to_owned());
            if let Some(ref msg) = st.fail_deauthorize {
                return Err(StripeConnectError::Transport(msg.clone()));
            }
            if st.deauthorize_skipped {
                return Ok(DeauthorizeOutcome::Skipped);
            }
            // Intentionally does NOT remove `account_id` from `st.accounts`:
            // deauthorizing revokes platform access without deleting the
            // customer's Stripe account.
            Ok(DeauthorizeOutcome::Deauthorized)
        })
    }

    fn create_checkout_session<'a>(
        &'a self,
        req: &'a CreateCheckoutSessionRequest,
    ) -> BoxFuture<'a, Result<CheckoutSession, StripeConnectError>> {
        Box::pin(async move {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(ref msg) = st.fail_create_checkout_session {
                return Err(StripeConnectError::Transport(msg.clone()));
            }
            st.checkout_session_calls.push(req.clone());
            let seq = NEXT_FAKE_SESSION_SEQ.fetch_add(1, Ordering::Relaxed);
            let id = format!("cs_fake_{seq:04}");
            Ok(CheckoutSession {
                url: format!("https://checkout.stripe.test/c/pay/{id}"),
                id,
            })
        })
    }

    fn retrieve_payment_intent<'a>(
        &'a self,
        account_id: &'a str,
        payment_intent_id: &'a str,
    ) -> BoxFuture<'a, Result<StripePaymentIntent, StripeConnectError>> {
        Box::pin(async move {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.retrieve_payment_intent_calls
                .push((account_id.to_owned(), payment_intent_id.to_owned()));
            if let Some(ref msg) = st.fail_retrieve_payment_intent {
                return Err(StripeConnectError::Transport(msg.clone()));
            }
            st.payment_intents
                .get(&(account_id.to_owned(), payment_intent_id.to_owned()))
                .cloned()
                .ok_or_else(|| StripeConnectError::HttpStatus {
                    status: 404,
                    message: format!("No such payment_intent: {payment_intent_id}"),
                })
        })
    }

    fn retrieve_balance_transaction<'a>(
        &'a self,
        account_id: &'a str,
        balance_transaction_id: &'a str,
    ) -> BoxFuture<'a, Result<StripePaymentBalanceTransaction, StripeConnectError>> {
        Box::pin(async move {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.retrieve_balance_transaction_calls
                .push((account_id.to_owned(), balance_transaction_id.to_owned()));
            if let Some(ref msg) = st.fail_retrieve_balance_transaction {
                return Err(StripeConnectError::Transport(msg.clone()));
            }
            st.balance_transactions
                .get(&(account_id.to_owned(), balance_transaction_id.to_owned()))
                .cloned()
                .ok_or_else(|| StripeConnectError::HttpStatus {
                    status: 404,
                    message: format!("No such balance_transaction: {balance_transaction_id}"),
                })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn http_config_validates_and_redacts_secrets() {
        let secret = "sk_test_fake_secret_never_log";
        let client_id = "ca_fake_client_id_never_log";
        let cfg = StripeConnectHttpConfig {
            api_base_url: "https://api.stripe.com/".into(),
            connect_base_url: "https://connect.stripe.com/".into(),
            secret_key: secret.into(),
            client_id: Some(client_id.into()),
        };
        let cfg_dbg = format!("{cfg:?}");
        assert!(!cfg_dbg.contains(secret));
        assert!(!cfg_dbg.contains(client_id));
        assert!(cfg_dbg.contains("[REDACTED]"));

        let client = HttpStripeConnect::new(cfg).unwrap();
        let client_dbg = format!("{client:?}");
        assert!(!client_dbg.contains(secret));
        assert!(!client_dbg.contains(client_id));
        assert_eq!(client.api_base_url(), "https://api.stripe.com");
        assert_eq!(client.connect_base_url(), "https://connect.stripe.com");
        assert!(client.has_client_id());

        assert_eq!(
            client.accounts_url().unwrap().as_str(),
            "https://api.stripe.com/v1/accounts"
        );
        assert_eq!(
            client.account_url("acct_fake_123").unwrap().as_str(),
            "https://api.stripe.com/v1/accounts/acct_fake_123"
        );
        assert!(client.account_url("../evil").is_err());
        assert_eq!(
            client.account_links_url().unwrap().as_str(),
            "https://api.stripe.com/v1/account_links"
        );
        assert_eq!(
            client.deauthorize_url().unwrap().as_str(),
            "https://connect.stripe.com/oauth/deauthorize"
        );

        // Rejects empty secret and bad URLs.
        assert!(
            HttpStripeConnect::new(StripeConnectHttpConfig {
                secret_key: "  ".into(),
                ..Default::default()
            })
            .is_err()
        );
        assert!(
            HttpStripeConnect::new(StripeConnectHttpConfig {
                api_base_url: "ftp://api.stripe.com".into(),
                secret_key: secret.into(),
                ..Default::default()
            })
            .is_err()
        );
        assert!(validate_return_url("https://books.example.test/settings/payments").is_ok());
        assert!(validate_return_url("javascript:alert(1)").is_err());
        assert!(validate_return_url("https://user:pass@books.example.test/settings/payments").is_err());
    }

    #[test]
    fn webhook_config_redacts_secrets_and_parses_dtos() {
        let primary = "whsec_fake_primary";
        let prev = "whsec_fake_previous";
        let cfg = StripeConnectWebhookConfig::new(primary)
            .unwrap()
            .with_previous(prev)
            .unwrap();
        let dbg = format!("{cfg:?}");
        assert!(!dbg.contains(primary));
        assert!(!dbg.contains(prev));
        assert!(dbg.contains("[REDACTED]"));
        assert_eq!(cfg.secret_slices().len(), 2);

        let acct: StripeAccountDto = serde_json::from_str(
            r#"{"id":"acct_fake_1","charges_enabled":true,"details_submitted":true,"payouts_enabled":false}"#,
        )
        .unwrap();
        let acct = acct.into_domain().unwrap();
        assert_eq!(acct.id, "acct_fake_1");
        assert!(acct.charges_enabled);
        assert!(acct.details_submitted);
        assert!(!acct.payouts_enabled);

        let link: StripeAccountLinkDto =
            serde_json::from_str(r#"{"url":"https://connect.stripe.com/setup/s/abc","expires_at":1791331200}"#)
                .unwrap();
        let link = link.into_domain().unwrap();
        assert_eq!(link.url, "https://connect.stripe.com/setup/s/abc");
        assert!(link.expires_at.is_some());

        assert_eq!(
            parse_stripe_error_message(r#"{"error":{"message":"Invalid account"}}"#).as_deref(),
            Some("Invalid account")
        );
        assert_eq!(
            parse_stripe_error_message(r#"{"error":"invalid_client","error_description":"Unknown client"}"#).as_deref(),
            Some("Unknown client")
        );
    }

    #[tokio::test]
    async fn fake_stripe_connect_tracks_calls_and_preserves_account_on_deauthorize() {
        let fake = FakeStripeConnect::new();
        let created = fake.create_account().await.unwrap();
        assert!(created.id.starts_with("acct_fake_"));
        assert!(!created.charges_enabled);

        let link = fake
            .create_account_link(
                &created.id,
                "https://books.example.test/settings/payments",
                "https://books.example.test/settings/payments",
            )
            .await
            .unwrap();
        assert!(link.url.contains(&created.id));
        assert_eq!(fake.account_link_calls().len(), 1);

        fake.set_charges_enabled(&created.id, true);
        let fetched = fake.retrieve_account(&created.id).await.unwrap();
        assert!(fetched.charges_enabled);

        let outcome = fake.deauthorize(&created.id).await.unwrap();
        assert_eq!(outcome, DeauthorizeOutcome::Deauthorized);
        assert!(fake.account_still_exists(&created.id));
    }

    #[test]
    fn checkout_session_form_urls_and_payment_intent_dtos_work() {
        let client = HttpStripeConnect::new(StripeConnectHttpConfig {
            api_base_url: "https://api.stripe.com".into(),
            connect_base_url: "https://connect.stripe.com".into(),
            secret_key: "sk_test_fake_secret".into(),
            client_id: None,
        })
        .unwrap();

        assert_eq!(
            client.checkout_sessions_url().unwrap().as_str(),
            "https://api.stripe.com/v1/checkout/sessions"
        );
        assert_eq!(
            client.payment_intent_url("pi_test_123").unwrap().as_str(),
            "https://api.stripe.com/v1/payment_intents/pi_test_123?expand%5B%5D=latest_charge.balance_transaction"
        );
        assert!(client.payment_intent_url("../evil").is_err());
        assert_eq!(
            client.balance_transaction_url("txn_test_123").unwrap().as_str(),
            "https://api.stripe.com/v1/balance_transactions/txn_test_123"
        );
        assert!(client.balance_transaction_url("bad/id").is_err());

        let inv_id = Uuid::now_v7();
        let co_id = Uuid::now_v7();
        let form = build_checkout_session_form(&CreateCheckoutSessionRequest {
            account_id: "acct_test_1".into(),
            currency: "USD".into(),
            line_item_name: "Invoice INV-00010".into(),
            unit_amount_cents: Cents(125_000),
            payment_method_types: vec!["card".into(), "us_bank_account".into()],
            request_three_d_secure: "any".into(),
            application_fee_amount_cents: Cents::ZERO,
            invoice_id: inv_id,
            company_id: co_id,
            customer_email: Some("ap@harbor.test".into()),
            success_url: "https://books.example.test/public/pay/tok/success?session_id={CHECKOUT_SESSION_ID}".into(),
            cancel_url: "https://books.example.test/public/pay/tok".into(),
        });
        assert!(form.contains(&("mode".into(), "payment".into())));
        assert!(form.contains(&("payment_method_types[0]".into(), "card".into())));
        assert!(form.contains(&("payment_method_types[1]".into(), "us_bank_account".into())));
        assert!(form.contains(&(
            "payment_method_options[card][request_three_d_secure]".into(),
            "any".into()
        )));
        assert!(form.contains(&("line_items[0][price_data][currency]".into(), "usd".into())));
        assert!(form.contains(&(
            "line_items[0][price_data][product_data][name]".into(),
            "Invoice INV-00010".into()
        )));
        assert!(form.contains(&("line_items[0][price_data][unit_amount]".into(), "125000".into())));
        assert!(form.contains(&("line_items[0][quantity]".into(), "1".into())));
        assert!(form.contains(&("payment_intent_data[application_fee_amount]".into(), "0".into())));
        assert!(form.contains(&("payment_intent_data[metadata][invoice_id]".into(), inv_id.to_string())));
        assert!(form.contains(&("payment_intent_data[metadata][company_id]".into(), co_id.to_string())));
        assert!(form.contains(&("metadata[invoice_id]".into(), inv_id.to_string())));
        assert!(form.contains(&("metadata[company_id]".into(), co_id.to_string())));
        assert!(form.contains(&("customer_email".into(), "ap@harbor.test".into())));

        // ACH-only checkout omits card-only 3DS option.
        let ach_only_form = build_checkout_session_form(&CreateCheckoutSessionRequest {
            account_id: "acct_test_1".into(),
            currency: "USD".into(),
            line_item_name: "Invoice INV-00011".into(),
            unit_amount_cents: Cents(50_000),
            payment_method_types: vec!["us_bank_account".into()],
            request_three_d_secure: "any".into(),
            application_fee_amount_cents: Cents::ZERO,
            invoice_id: inv_id,
            company_id: co_id,
            customer_email: None,
            success_url: "https://books.example.test/public/pay/tok/success".into(),
            cancel_url: "https://books.example.test/public/pay/tok".into(),
        });
        assert!(
            !ach_only_form
                .iter()
                .any(|(k, _)| k == "payment_method_options[card][request_three_d_secure]")
        );

        // Expanded PaymentIntent fixture (card with balance transaction).
        let pi_expanded: StripePaymentIntentDto = serde_json::from_str(
            r#"{
                "id": "pi_test_card_1",
                "amount": 100000,
                "payment_method_types": ["card"],
                "latest_charge": {
                    "id": "ch_test_1",
                    "payment_method_details": { "type": "card" },
                    "balance_transaction": {
                        "id": "txn_test_1",
                        "amount": 100000,
                        "fee": 2930,
                        "net": 97070
                    }
                }
            }"#,
        )
        .unwrap();
        let pi_expanded = pi_expanded.into_domain().unwrap();
        assert_eq!(pi_expanded.charge_payment_method_type.as_deref(), Some("card"));
        assert_eq!(
            pi_expanded.balance_transaction,
            Some(StripePaymentBalanceTransaction {
                id: "txn_test_1".into(),
                amount_cents: Cents(100_000),
                fee_cents: Cents(2_930),
                net_cents: Cents(97_070),
            })
        );

        // Pending ACH fixture (balance_transaction is null until settlement).
        let pi_pending_ach: StripePaymentIntentDto = serde_json::from_str(
            r#"{
                "id": "pi_test_ach_1",
                "amount": 320000,
                "payment_method_types": ["us_bank_account"],
                "latest_charge": {
                    "id": "ch_test_ach_1",
                    "payment_method_details": { "type": "us_bank_account" },
                    "balance_transaction": null
                }
            }"#,
        )
        .unwrap();
        let pi_pending_ach = pi_pending_ach.into_domain().unwrap();
        assert_eq!(
            pi_pending_ach.charge_payment_method_type.as_deref(),
            Some("us_bank_account")
        );
        assert_eq!(pi_pending_ach.balance_transaction, None);
        assert_eq!(pi_pending_ach.balance_transaction_id, None);
    }
}
