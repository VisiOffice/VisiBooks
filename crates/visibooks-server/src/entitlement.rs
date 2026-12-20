//! Product and plan entitlement checks.
//!
//! Self-hosted installations use [`AlwaysEntitled`] (the default).
//! Hosted suite installations configure [`SuiteEntitlement`], which queries the
//! suite accounts endpoint `GET /api/apps/entitlement?sub=<subject>` using HTTP
//! Basic authentication (`client_id` and `client_secret`).
//!
//! Contract:
//! - Request: `GET <entitlement_url>?sub=<subject>` with `Accept: application/json`
//!   and `Authorization: Basic <base64(client_id:client_secret)>`.
//! - Response (`200 OK`): `{ "plan": "free"|"bundle", "until": <rfc3339|null>,
//!   "grace": bool, "max_age": <secs >= 1>, "stale_ok": <secs >= max_age> }`.
//! - Cache each person's answer for `max_age` seconds.
//! - On 5xx or transport/timeout errors, keep the last answer for up to
//!   `stale_ok` seconds from when it was fetched.
//! - Never schedule anything on `until`; ask again after `max_age`.
//! - Past `stale_ok`, or with no answer ever (or on 401/404/invalid response),
//!   return `Err(EntitlementError)`. Callers treat that as read-only mode:
//!   reads, reports, and ledger exports keep working while writes refuse with
//!   `entitlement_unavailable`.

use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, Utc};
use reqwest::header::ACCEPT;
use serde::{Deserialize, Serialize};

use crate::Clock;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_CACHE_ENTRIES: usize = 10_000;
const ENTITLEMENT_PATH: &str = "/api/apps/entitlement";

/// Suite-wide plan returned by the entitlement endpoint.
///
/// `Bundle` maps to VisiBooks's paid tier; `Free` maps to the free tier.
/// App access is controlled solely by the OIDC app-access claim, never by `Plan`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Plan {
    Free,
    Bundle,
}

impl Plan {
    pub const fn as_str(self) -> &'static str {
        match self {
            Plan::Free => "free",
            Plan::Bundle => "bundle",
        }
    }

    /// Whether this suite plan maps to VisiBooks's paid tier.
    pub const fn is_paid(self) -> bool {
        matches!(self, Plan::Bundle)
    }
}

/// Entitlement payload returned by `GET /api/apps/entitlement?sub=<subject>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EntitlementInfo {
    pub plan: Plan,
    /// Informational timestamp ("paid through" / "payment due"). Never schedule
    /// expiration or refresh on `until`; re-query after `max_age`.
    pub until: Option<DateTime<Utc>>,
    /// True while `Plan::Bundle` is held only by the payment grace period.
    pub grace: bool,
    /// Seconds this answer may be reused before asking again (`>= 1`).
    pub max_age: u64,
    /// Seconds the last answer may be kept on 5xx/timeout errors (`>= max_age`).
    pub stale_ok: u64,
}

/// Resolved entitlement state returned by an [`Entitlement`] provider.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EntitlementStatus {
    /// Self-hosted installation (`AlwaysEntitled`): full access, no suite plan.
    SelfHosted,
    /// Hosted suite entitlement answer (fresh or within `stale_ok`).
    Suite {
        info: EntitlementInfo,
        /// True when served from cache during a 5xx/timeout error within `stale_ok`.
        stale: bool,
    },
}

impl EntitlementStatus {
    /// Plan string exposed to command handlers (`Cx::entitlement_plan`).
    pub fn plan_name(&self) -> Option<&'static str> {
        match self {
            EntitlementStatus::SelfHosted => None,
            EntitlementStatus::Suite { info, .. } => Some(info.plan.as_str()),
        }
    }

    /// Whether the resolved plan grants paid-tier limits/features.
    pub fn is_paid(&self) -> bool {
        match self {
            EntitlementStatus::SelfHosted => false,
            EntitlementStatus::Suite { info, .. } => info.plan.is_paid(),
        }
    }

    /// Returns the suite entitlement info, if hosted.
    pub fn info(&self) -> Option<&EntitlementInfo> {
        match self {
            EntitlementStatus::SelfHosted => None,
            EntitlementStatus::Suite { info, .. } => Some(info),
        }
    }
}

/// Errors returned when checking entitlement with a remote provider.
#[derive(Debug, thiserror::Error)]
pub enum EntitlementError {
    #[error("invalid entitlement configuration: {0}")]
    Config(String),
    #[error("missing subject for entitlement check")]
    MissingSubject,
    #[error("entitlement service request failed: {0}")]
    Transport(String),
    #[error("entitlement service returned unexpected status {status}")]
    UnexpectedStatus { status: u16 },
    #[error("invalid entitlement response: {0}")]
    InvalidResponse(String),
}

impl EntitlementError {
    /// Whether a cached answer within `stale_ok` may be reused on this error
    /// (5xx responses and transport/timeout failures only).
    fn allows_stale_fallback(&self) -> bool {
        match self {
            EntitlementError::Transport(_) => true,
            EntitlementError::UnexpectedStatus { status } => (500..=599).contains(status),
            EntitlementError::Config(_) | EntitlementError::MissingSubject | EntitlementError::InvalidResponse(_) => {
                false
            }
        }
    }
}

/// Checks a person's plan entitlement.
pub trait Entitlement: Send + Sync {
    /// Whether this provider requires resolving an OIDC `sub` before calling [`check`].
    /// [`AlwaysEntitled`] returns `false` so self-hosted skips the lookup.
    fn requires_subject(&self) -> bool {
        true
    }

    fn check<'a>(&'a self, subject: &'a str) -> BoxFuture<'a, Result<EntitlementStatus, EntitlementError>>;
}

/// Self-hosted entitlement implementation: always entitled with no remote calls.
#[derive(Debug, Clone, Copy, Default)]
pub struct AlwaysEntitled;

impl Entitlement for AlwaysEntitled {
    fn requires_subject(&self) -> bool {
        false
    }

    fn check<'a>(&'a self, _subject: &'a str) -> BoxFuture<'a, Result<EntitlementStatus, EntitlementError>> {
        Box::pin(async { Ok(EntitlementStatus::SelfHosted) })
    }
}

#[derive(Debug, Clone)]
struct CachedEntry {
    info: EntitlementInfo,
    fetched_at: DateTime<Utc>,
    fresh_until: DateTime<Utc>,
    stale_until: DateTime<Utc>,
}

/// Hosted suite entitlement client for `GET /api/apps/entitlement?sub=<subject>`.
///
/// Authenticates with HTTP Basic (`client_id`, `client_secret`) and caches
/// answers per person (`sub`) for `max_age` seconds, falling back to the last
/// known answer for up to `stale_ok` seconds on 5xx or transport/timeout errors.
#[derive(Clone)]
pub struct SuiteEntitlement {
    endpoint: reqwest::Url,
    url_display: String,
    client_id: String,
    client_secret: String,
    http: reqwest::Client,
    clock: Clock,
    cache: Arc<Mutex<HashMap<String, CachedEntry>>>,
}

impl fmt::Debug for SuiteEntitlement {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SuiteEntitlement")
            .field("url", &self.url_display)
            .field("client_id", &self.client_id)
            .field("client_secret", &"[REDACTED]")
            .finish()
    }
}

impl SuiteEntitlement {
    /// Creates a client targeting `url` (e.g. `https://<accounts>/api/apps/entitlement`)
    /// using HTTP Basic with `client_id` and `client_secret`.
    pub fn new(
        url: impl Into<String>,
        client_id: impl Into<String>,
        client_secret: impl Into<String>,
    ) -> Result<Self, EntitlementError> {
        let url_display = url.into();
        let parsed =
            reqwest::Url::parse(&url_display).map_err(|e| EntitlementError::Config(format!("invalid url: {e}")))?;
        if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
            return Err(EntitlementError::Config(
                "entitlement url must use http or https with a host".into(),
            ));
        }
        if !parsed.username().is_empty() || parsed.password().is_some() || parsed.fragment().is_some() {
            return Err(EntitlementError::Config(
                "entitlement url must not include credentials or a fragment".into(),
            ));
        }
        let client_id = client_id.into();
        let client_secret = client_secret.into();
        if client_id.trim().is_empty() {
            return Err(EntitlementError::Config("client_id must not be empty".into()));
        }
        if client_secret.is_empty() {
            return Err(EntitlementError::Config("client_secret must not be empty".into()));
        }
        let http = reqwest::Client::builder()
            .timeout(DEFAULT_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| EntitlementError::Config(format!("failed to build HTTP client: {e}")))?;
        Ok(Self {
            endpoint: parsed,
            url_display,
            client_id,
            client_secret,
            http,
            clock: Arc::new(Utc::now),
            cache: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    /// Creates a client targeting `<issuer>/api/apps/entitlement`.
    pub fn for_issuer(
        issuer: &str,
        client_id: impl Into<String>,
        client_secret: impl Into<String>,
    ) -> Result<Self, EntitlementError> {
        let endpoint = format!("{}{ENTITLEMENT_PATH}", issuer.trim_end_matches('/'));
        Self::new(endpoint, client_id, client_secret)
    }

    /// Overrides the HTTP client (e.g. shorter timeouts in tests).
    pub fn with_http_client(mut self, http: reqwest::Client) -> Self {
        self.http = http;
        self
    }

    /// Overrides the clock used for cache freshness and stale fallback checks.
    pub fn with_clock(mut self, clock: Clock) -> Self {
        self.clock = clock;
        self
    }

    pub fn url(&self) -> &str {
        &self.url_display
    }

    async fn fetch(&self, subject: &str) -> Result<EntitlementInfo, EntitlementError> {
        let mut req_url = self.endpoint.clone();
        req_url.query_pairs_mut().append_pair("sub", subject);

        let resp = self
            .http
            .get(req_url)
            .header(ACCEPT, "application/json")
            .basic_auth(&self.client_id, Some(&self.client_secret))
            .send()
            .await
            .map_err(|e| EntitlementError::Transport(e.to_string()))?;

        let status = resp.status();
        if status != reqwest::StatusCode::OK {
            return Err(EntitlementError::UnexpectedStatus {
                status: status.as_u16(),
            });
        }

        let info: EntitlementInfo = resp
            .json()
            .await
            .map_err(|e| EntitlementError::InvalidResponse(e.to_string()))?;

        if info.max_age < 1 {
            return Err(EntitlementError::InvalidResponse("max_age must be at least 1".into()));
        }
        if info.stale_ok < info.max_age {
            return Err(EntitlementError::InvalidResponse(
                "stale_ok must be at least max_age".into(),
            ));
        }

        Ok(info)
    }
}

fn add_seconds(base: DateTime<Utc>, secs: u64) -> Result<DateTime<Utc>, EntitlementError> {
    let secs_i64 =
        i64::try_from(secs).map_err(|_| EntitlementError::InvalidResponse("cache duration overflow".into()))?;
    let dur = chrono::Duration::try_seconds(secs_i64)
        .ok_or_else(|| EntitlementError::InvalidResponse("cache duration overflow".into()))?;
    base.checked_add_signed(dur)
        .ok_or_else(|| EntitlementError::InvalidResponse("cache deadline overflow".into()))
}

impl Entitlement for SuiteEntitlement {
    fn check<'a>(&'a self, subject: &'a str) -> BoxFuture<'a, Result<EntitlementStatus, EntitlementError>> {
        Box::pin(async move {
            let subject = subject.trim();
            if subject.is_empty() {
                return Err(EntitlementError::MissingSubject);
            }

            let now = (self.clock)();
            {
                let cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(entry) = cache.get(subject)
                    && now >= entry.fetched_at
                    && now < entry.fresh_until
                {
                    return Ok(EntitlementStatus::Suite {
                        info: entry.info.clone(),
                        stale: false,
                    });
                }
            }

            match self.fetch(subject).await {
                Ok(info) => {
                    let fresh_until = add_seconds(now, info.max_age)?;
                    let stale_until = add_seconds(now, info.stale_ok)?;
                    let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
                    if cache.len() >= MAX_CACHE_ENTRIES {
                        cache.retain(|_, e| now <= e.stale_until);
                    }
                    cache.insert(
                        subject.to_owned(),
                        CachedEntry {
                            info: info.clone(),
                            fetched_at: now,
                            fresh_until,
                            stale_until,
                        },
                    );
                    Ok(EntitlementStatus::Suite { info, stale: false })
                }
                Err(err) => {
                    let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
                    if err.allows_stale_fallback() {
                        if let Some(entry) = cache.get(subject) {
                            if now >= entry.fetched_at && now <= entry.stale_until {
                                tracing::warn!(
                                    subject = %subject,
                                    error = %err,
                                    "entitlement check failed; keeping cached answer within stale_ok"
                                );
                                return Ok(EntitlementStatus::Suite {
                                    info: entry.info.clone(),
                                    stale: true,
                                });
                            }
                            cache.remove(subject);
                        }
                    } else if matches!(err, EntitlementError::UnexpectedStatus { status: 404 }) {
                        cache.remove(subject);
                    }
                    Err(err)
                }
            }
        })
    }
}
