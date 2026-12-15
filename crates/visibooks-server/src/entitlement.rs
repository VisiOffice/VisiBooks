//! Product and feature entitlement checks.
//!
//! Self-hosted installations use [`AlwaysEntitled`] (the default).
//! Hosted suite installations configure [`SuiteEntitlement`], which queries a
//! suite HTTP endpoint.
//!
//! Because the VisiOffice suite entitlement HTTP contract is not yet finalized,
//! [`SuiteEntitlement`] defines a minimal JSON-over-HTTP contract:
//!
//! - Request: `POST <entitlement_url>` with `Content-Type: application/json`,
//!   `Accept: application/json`, optional `Authorization: Bearer <token>`, and
//!   body [`EntitlementQuery`] (omitting unset fields).
//! - Response: `200 OK` with JSON `{ "allowed": bool, "reason"?: string,
//!   "plan"?: string }`.
//! - Any transport error, non-200 status, or malformed JSON returns
//!   `Err(EntitlementError)` so callers fail closed.

use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use reqwest::header::ACCEPT;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(5);

/// Subject and optional feature for an entitlement check.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EntitlementQuery {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub company_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub issuer: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subject: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub feature: Option<String>,
}

impl EntitlementQuery {
    pub fn for_company(company_id: Uuid) -> Self {
        Self {
            company_id: Some(company_id),
            ..Self::default()
        }
    }

    pub fn for_person(issuer: impl Into<String>, subject: impl Into<String>) -> Self {
        Self {
            issuer: Some(issuer.into()),
            subject: Some(subject.into()),
            ..Self::default()
        }
    }

    pub fn with_company(mut self, company_id: Uuid) -> Self {
        self.company_id = Some(company_id);
        self
    }

    pub fn with_feature(mut self, feature: impl Into<String>) -> Self {
        self.feature = Some(feature.into());
        self
    }
}

/// Decision returned by an [`Entitlement`] provider.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EntitlementDecision {
    pub allowed: bool,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub plan: Option<String>,
}

impl EntitlementDecision {
    pub fn allow() -> Self {
        Self {
            allowed: true,
            reason: None,
            plan: None,
        }
    }

    pub fn deny(reason: impl Into<String>) -> Self {
        Self {
            allowed: false,
            reason: Some(reason.into()),
            plan: None,
        }
    }
}

/// Errors returned when checking entitlement with a remote provider.
#[derive(Debug, thiserror::Error)]
pub enum EntitlementError {
    #[error("invalid entitlement configuration: {0}")]
    Config(String),
    #[error("entitlement service request failed: {0}")]
    Transport(String),
    #[error("entitlement service returned unexpected status {status}")]
    UnexpectedStatus { status: u16 },
    #[error("invalid entitlement response: {0}")]
    InvalidResponse(String),
}

/// Checks whether a person or company is entitled to use VisiBooks (or a feature).
pub trait Entitlement: Send + Sync {
    fn check<'a>(&'a self, query: &'a EntitlementQuery)
    -> BoxFuture<'a, Result<EntitlementDecision, EntitlementError>>;
}

/// Self-hosted entitlement implementation: always allows every request.
#[derive(Debug, Clone, Copy, Default)]
pub struct AlwaysEntitled;

impl Entitlement for AlwaysEntitled {
    fn check<'a>(
        &'a self,
        _query: &'a EntitlementQuery,
    ) -> BoxFuture<'a, Result<EntitlementDecision, EntitlementError>> {
        Box::pin(async { Ok(EntitlementDecision::allow()) })
    }
}

/// Suite entitlement implementation: asks a configurable suite HTTP endpoint.
#[derive(Clone)]
pub struct SuiteEntitlement {
    url: String,
    bearer_token: Option<String>,
    http: reqwest::Client,
}

impl SuiteEntitlement {
    /// Creates a client targeting `url` (`http://` or `https://`).
    pub fn new(url: impl Into<String>) -> Result<Self, EntitlementError> {
        let url = url.into();
        let parsed = reqwest::Url::parse(&url).map_err(|e| EntitlementError::Config(format!("invalid url: {e}")))?;
        if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
            return Err(EntitlementError::Config(
                "entitlement url must use http or https with a host".into(),
            ));
        }
        let http = reqwest::Client::builder()
            .timeout(DEFAULT_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| EntitlementError::Config(format!("failed to build HTTP client: {e}")))?;
        Ok(Self {
            url,
            bearer_token: None,
            http,
        })
    }

    /// Sends `Authorization: Bearer <token>` on every entitlement request.
    pub fn with_bearer_token(mut self, token: impl Into<String>) -> Self {
        let token = token.into();
        self.bearer_token = (!token.is_empty()).then_some(token);
        self
    }

    /// Overrides the HTTP client (e.g. custom timeouts in tests).
    pub fn with_http_client(mut self, http: reqwest::Client) -> Self {
        self.http = http;
        self
    }

    pub fn url(&self) -> &str {
        &self.url
    }
}

impl Entitlement for SuiteEntitlement {
    fn check<'a>(
        &'a self,
        query: &'a EntitlementQuery,
    ) -> BoxFuture<'a, Result<EntitlementDecision, EntitlementError>> {
        Box::pin(async move {
            let mut req = self.http.post(&self.url).header(ACCEPT, "application/json").json(query);
            if let Some(ref token) = self.bearer_token {
                req = req.bearer_auth(token);
            }
            let resp = req
                .send()
                .await
                .map_err(|e| EntitlementError::Transport(e.to_string()))?;
            let status = resp.status();
            if status != reqwest::StatusCode::OK {
                return Err(EntitlementError::UnexpectedStatus {
                    status: status.as_u16(),
                });
            }
            resp.json::<EntitlementDecision>()
                .await
                .map_err(|e| EntitlementError::InvalidResponse(e.to_string()))
        })
    }
}
