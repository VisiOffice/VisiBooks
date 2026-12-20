//! Same-origin browser sign-in for hosted app backends: an OpenID Connect
//! relying party (redirect mode) and opaque app session manager.
//!
//! Guarantees:
//! - OpenID Connect authorization code flow with S256 PKCE and `client_secret_basic`.
//! - Exact `iss` check on the authorization response (RFC 9207) and ID token.
//! - Nonce check (constant-time) and `email_verified` strictly JSON boolean `true`.
//! - The browser never sees a token; it holds only opaque, host-only, `HttpOnly`
//!   cookies (`__Host-` prefixed and `Secure` in production).
//! - Identity is `(issuer, subject)`, never `email`.
//! - OpenID Connect Back-Channel Logout 1.0 and suite sign-out via `/oidc/signout`.
//! - Same-origin check for unsafe requests, cached `valid(session_id)` for
//!   long-lived responses, and an hourly expired-session sweep.

mod backchannel;
mod oidc;
#[cfg(feature = "postgres")]
mod pgstore;
mod routes;
mod store;

use std::collections::HashMap;
use std::future::Future;
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::StatusCode;
use axum::http::header::{CACHE_CONTROL, CONTENT_TYPE, HeaderMap, HeaderValue, PRAGMA};
use axum::response::{IntoResponse, Response};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::{DateTime, Utc};
use serde::Serialize;
use sha2::{Digest, Sha256};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use url::{Host, Url};

use crate::oidc::{Discovery, JwksCache};
pub use crate::store::{BoxFuture, MemoryStore, SessionStore, StoreError};

#[cfg(feature = "postgres")]
pub use crate::pgstore::{MIGRATOR, PgStore, migrate};

/// Path that starts an OIDC sign-in redirect.
pub const LOGIN_PATH: &str = "/auth/login";
/// Path that starts an OIDC sign-up redirect (`screen_hint=signup`).
pub const SIGNUP_PATH: &str = "/auth/signup";
/// Path registered with the issuer as `public_origin + CALLBACK_PATH`.
pub const CALLBACK_PATH: &str = "/auth/callback";
/// JSON endpoint reporting the current session state.
pub const SESSION_PATH: &str = "/api/auth/session";
/// Same-origin POST endpoint ending the current session.
pub const LOGOUT_PATH: &str = "/api/auth/logout";
/// OpenID Connect Back-Channel Logout 1.0 endpoint.
pub const BACKCHANNEL_LOGOUT_PATH: &str = "/auth/backchannel-logout";
/// Default app-relative destination when a redirect sign-in fails.
pub const FAILED_PATH: &str = "/?signin=failed";

pub(crate) const DEFAULT_SESSION_TTL: Duration = Duration::from_secs(12 * 60 * 60);
pub(crate) const DEFAULT_TRANSACTION_TTL: Duration = Duration::from_secs(10 * 60);
pub(crate) const DEFAULT_VALID_CACHE: Duration = Duration::from_secs(5);
pub(crate) const SWEEP_INTERVAL: Duration = Duration::from_secs(60 * 60);
pub(crate) const CHECK_COOKIE_TTL_SECS: i64 = 600;
pub(crate) const MAX_PENDING_PER_BROWSER: usize = 16;
pub(crate) const MAX_PENDING: usize = 10_000;

/// Clock function returning the current UTC time (injectable for tests).
pub type Clock = Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>;

/// Logger callback receiving sign-in and store errors (never secrets).
pub type Logger = Arc<dyn Fn(&str) + Send + Sync>;

/// Errors returned when constructing [`Auth`] or calling administrative methods.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("webauth: {0}")]
    Config(String),
    #[error("webauth: discovery: {0}")]
    Discovery(String),
    #[error("webauth: the session store does not support ending sessions by issuer sign-in")]
    NoSessionEnder,
    #[error("webauth: {0}")]
    InvalidArgument(String),
    #[error("webauth: store: {0}")]
    Store(#[from] StoreError),
}

/// Controls how long [`Auth::valid`] caches positive session lookups.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ValidCache {
    /// Default caching duration (5 seconds).
    #[default]
    Default,
    /// Cache positive lookups for the given duration (`Duration::ZERO` disables caching).
    For(Duration),
    /// Disable caching; every [`Auth::valid`] call hits the store.
    Disabled,
}

/// Configuration for one OIDC relying-party client of one issuer.
#[derive(Clone)]
pub struct Config {
    /// Expected issuer URL, compared exactly against discovery, callback `iss`,
    /// ID token `iss`, and logout token `iss`.
    pub issuer: String,
    pub client_id: String,
    pub client_secret: String,
    /// App's own origin (`scheme://host[:port]`) as the browser sees it.
    pub public_origin: String,
    /// Selects `__Host-` `Secure` cookies and requires `https` for both
    /// `public_origin` and `issuer`. When `false`, `public_origin` must be
    /// `http` on a loopback host.
    pub production: bool,

    /// Session lifetime. Defaults to 12 hours when zero.
    pub session_ttl: Duration,
    /// How long a redirect sign-in transaction may take. Defaults to 10 minutes when zero.
    pub transaction_ttl: Duration,
    /// HTTP client used for discovery, JWKS, and token exchange. Defaults to a
    /// `reqwest::Client` with a 10-second timeout.
    pub http_client: Option<reqwest::Client>,
    /// Clock override for tests. Defaults to [`Utc::now`].
    pub clock: Option<Clock>,

    /// Cookie name prefix (`<prefix>_session`, `<prefix>_signin`, `<prefix>_checked`).
    /// Defaults to `"visi"`.
    pub cookie_prefix: String,
    /// App-relative path where a failed redirect sign-in lands. Defaults to [`FAILED_PATH`].
    pub failed_path: String,
    /// Callback receiving error messages (never secrets). Defaults to `tracing::warn!`.
    pub logger: Option<Logger>,

    /// Session store. Defaults to an in-memory [`MemoryStore`].
    pub sessions: Option<Arc<dyn SessionStore>>,
    /// Cache policy for [`Auth::valid`].
    pub valid_cache: ValidCache,
    /// Enables silent `prompt=none` quick checks via [`Auth::quick_check`] and
    /// sets the `_checked` cookie on logout. Off by default.
    pub quick_check: bool,
    /// Enables whole-suite sign-out through the issuer's `/oidc/signout`.
    /// Off by default (logout returns 204).
    pub suite_sign_out: bool,
    /// Optional OIDC claim name holding the list of app keys the account may
    /// use (e.g. `"visi_apps"`). Read from the ID token first, falling back to
    /// the issuer's userinfo endpoint when absent from the ID token.
    pub app_access_claim: Option<String>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            issuer: String::new(),
            client_id: String::new(),
            client_secret: String::new(),
            public_origin: String::new(),
            production: false,
            session_ttl: Duration::ZERO,
            transaction_ttl: Duration::ZERO,
            http_client: None,
            clock: None,
            cookie_prefix: String::new(),
            failed_path: String::new(),
            logger: None,
            sessions: None,
            valid_cache: ValidCache::Default,
            quick_check: false,
            suite_sign_out: false,
            app_access_claim: None,
        }
    }
}

/// Who signed in. Applications must key accounts on `(issuer, subject)` and
/// never link accounts by `email`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    pub issuer: String,
    pub subject: String,
    pub email: String,
    pub name: String,
    /// App keys reported by the issuer's configured `app_access_claim`
    /// (from the ID token, or userinfo when absent from the ID token).
    /// `None` when `app_access_claim` is not configured or the claim was
    /// absent from both the ID token and userinfo.
    pub apps: Option<Vec<String>>,
}

impl Identity {
    /// Reports whether the issuer's app-access claim explicitly lists `app_key`.
    pub fn has_app(&self, app_key: &str) -> bool {
        self.apps
            .as_deref()
            .is_some_and(|list| list.iter().any(|k| k == app_key))
    }
}

/// An opaque server-side app session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Session {
    /// Server handle for the session: a SHA-256 hash of the cookie value, never
    /// the raw cookie value itself.
    pub id: String,
    pub identity: Identity,
    /// The issuer's sign-in session identifier (`sid` claim from the ID token),
    /// used by back-channel logout. Empty if the issuer sent none.
    pub sid: String,
    pub created: DateTime<Utc>,
    pub expires: DateTime<Utc>,
}

type BeforeSignInHook = Arc<dyn Fn(Identity, String, String) -> BoxFuture<'static, Result<(), Response>> + Send + Sync>;
type AfterSignInHook = Arc<dyn Fn(Session, String, String) -> BoxFuture<'static, String> + Send + Sync>;
type SessionEndedHook = Arc<dyn Fn(Session) -> BoxFuture<'static, ()> + Send + Sync>;

/// Application lifecycle callbacks invoked on sign-in and session termination.
#[derive(Default, Clone)]
pub struct Hooks {
    pub(crate) before_sign_in: Option<BeforeSignInHook>,
    pub(crate) after_sign_in: Option<AfterSignInHook>,
    pub(crate) session_ended: Option<SessionEndedHook>,
}

impl Hooks {
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets a synchronous authorization hook invoked after the ID token (and
    /// optional userinfo fallback) is verified, before any session is created.
    ///
    /// Returning `Err(response)` refuses sign-in without creating a session or
    /// setting a session cookie, and sends `response` (with `Cache-Control: no-store`)
    /// directly to the browser.
    pub fn before_sign_in<F>(mut self, f: F) -> Self
    where
        F: Fn(&Identity, &str, &str) -> Result<(), Response> + Send + Sync + 'static,
    {
        let f = Arc::new(f);
        self.before_sign_in = Some(Arc::new(move |identity, intent, return_path| {
            let f = f.clone();
            Box::pin(async move { f(&identity, &intent, &return_path) })
        }));
        self
    }

    /// Sets an async authorization hook invoked before any session is created.
    pub fn before_sign_in_async<F, Fut>(mut self, f: F) -> Self
    where
        F: Fn(Identity, String, String) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<(), Response>> + Send + 'static,
    {
        let f = Arc::new(f);
        self.before_sign_in = Some(Arc::new(move |identity, intent, return_path| {
            Box::pin(f(identity, intent, return_path))
        }));
        self
    }

    /// Sets a synchronous hook invoked after a callback creates a session.
    /// Returns the app-relative path where the browser should be redirected.
    pub fn on_sign_in<F>(mut self, f: F) -> Self
    where
        F: Fn(&Session, &str, &str) -> String + Send + Sync + 'static,
    {
        let f = Arc::new(f);
        self.after_sign_in = Some(Arc::new(move |s, intent, return_path| {
            let f = f.clone();
            Box::pin(async move { f(&s, &intent, &return_path) })
        }));
        self
    }

    /// Sets an async hook invoked after a callback creates a session.
    pub fn on_sign_in_async<F, Fut>(mut self, f: F) -> Self
    where
        F: Fn(Session, String, String) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = String> + Send + 'static,
    {
        let f = Arc::new(f);
        self.after_sign_in = Some(Arc::new(move |s, intent, return_path| {
            Box::pin(f(s, intent, return_path))
        }));
        self
    }

    /// Sets a synchronous hook invoked after a session is deleted (logout,
    /// replacement on re-login, or back-channel logout).
    pub fn on_session_ended<F>(mut self, f: F) -> Self
    where
        F: Fn(&Session) + Send + Sync + 'static,
    {
        let f = Arc::new(f);
        self.session_ended = Some(Arc::new(move |s| {
            let f = f.clone();
            Box::pin(async move { f(&s) })
        }));
        self
    }

    /// Sets an async hook invoked after a session is deleted.
    pub fn on_session_ended_async<F, Fut>(mut self, f: F) -> Self
    where
        F: Fn(Session) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let f = Arc::new(f);
        self.session_ended = Some(Arc::new(move |s| Box::pin(f(s))));
        self
    }
}

pub(crate) struct Transaction {
    pub browser: [u8; 32],
    pub verifier: String,
    pub nonce: String,
    pub return_path: String,
    pub intent: String,
    pub silent: bool,
    pub expires: DateTime<Utc>,
}

pub(crate) struct ValidEntry {
    pub valid_until: DateTime<Utc>,
    pub session_exp: DateTime<Utc>,
}

pub(crate) struct AuthState {
    pub pending: HashMap<String, Transaction>,
    pub valid_cache: HashMap<String, ValidEntry>,
    pub valid_gen: u64,
}

pub(crate) struct AuthInner {
    pub issuer: String,
    pub client_id: String,
    pub client_secret: String,
    pub public_origin: String,
    pub production: bool,
    pub session_ttl: Duration,
    pub transaction_ttl: Duration,
    pub cookie_prefix: String,
    pub failed_path: String,
    pub quick_check: bool,
    pub suite_sign_out: bool,
    pub app_access_claim: Option<String>,
    pub clock: Clock,
    pub logger: Logger,
    pub hooks: Hooks,
    pub http: reqwest::Client,
    pub discovery: Discovery,
    pub jwks: Option<JwksCache>,
    pub sessions: Arc<dyn SessionStore>,
    pub valid_ttl: Duration,
    pub state: Mutex<AuthState>,
    pub jtis: Mutex<HashMap<String, DateTime<Utc>>>,
    stop_tx: watch::Sender<bool>,
    sweep_handle: Mutex<Option<JoinHandle<()>>>,
}

impl Drop for AuthInner {
    fn drop(&mut self) {
        let _ = self.stop_tx.send(true);
    }
}

/// Relying party and session manager for OpenID Connect redirect mode.
///
/// Cheap to clone (`Arc`-backed). Call [`Auth::close`] on shutdown to stop the
/// hourly expired-session sweep cleanly.
#[derive(Clone)]
pub struct Auth {
    pub(crate) inner: Arc<AuthInner>,
}

impl Auth {
    /// Validates `cfg`, fetches the issuer's OIDC discovery document, and
    /// starts the hourly expired-session sweep.
    ///
    /// Refuses a production configuration that is not HTTPS end-to-end, and a
    /// non-production configuration whose `public_origin` is not `http` on a
    /// loopback address.
    pub async fn new(cfg: Config, hooks: Hooks) -> Result<Self, Error> {
        let validated = validate_config(cfg)?;
        let discovery = oidc::discover(&validated.http, &validated.issuer).await?;
        let jwks = if discovery.jwks_uri.is_empty() {
            None
        } else {
            Some(JwksCache::new(discovery.jwks_uri.clone(), validated.http.clone()))
        };

        let (stop_tx, stop_rx) = watch::channel(false);
        let inner = Arc::new(AuthInner {
            issuer: validated.issuer,
            client_id: validated.client_id,
            client_secret: validated.client_secret,
            public_origin: validated.public_origin,
            production: validated.production,
            session_ttl: validated.session_ttl,
            transaction_ttl: validated.transaction_ttl,
            cookie_prefix: validated.cookie_prefix,
            failed_path: validated.failed_path,
            quick_check: validated.quick_check,
            suite_sign_out: validated.suite_sign_out,
            app_access_claim: validated.app_access_claim,
            clock: validated.clock,
            logger: validated.logger,
            hooks,
            http: validated.http,
            discovery,
            jwks,
            sessions: validated.sessions,
            valid_ttl: validated.valid_ttl,
            state: Mutex::new(AuthState {
                pending: HashMap::new(),
                valid_cache: HashMap::new(),
                valid_gen: 0,
            }),
            jtis: Mutex::new(HashMap::new()),
            stop_tx,
            sweep_handle: Mutex::new(None),
        });

        let handle = start_sweeper(Arc::downgrade(&inner), stop_rx);
        *inner.sweep_handle.lock().unwrap_or_else(|e| e.into_inner()) = Some(handle);

        Ok(Self { inner })
    }

    /// Stops the background expired-session sweep. Safe to call more than once.
    pub async fn close(&self) {
        let _ = self.inner.stop_tx.send(true);
        let handle = self.inner.sweep_handle.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(h) = handle {
            let _ = h.await;
        }
    }

    /// Redirect URI to register with the issuer (`public_origin + CALLBACK_PATH`).
    pub fn callback(&self) -> String {
        format!("{}{CALLBACK_PATH}", self.inner.public_origin)
    }

    pub(crate) fn now(&self) -> DateTime<Utc> {
        (self.inner.clock)()
    }

    pub(crate) fn log(&self, msg: &str) {
        (self.inner.logger)(msg);
    }

    pub(crate) fn cookie_name(&self, suffix: &str) -> String {
        if self.inner.production {
            format!("__Host-{}{suffix}", self.inner.cookie_prefix)
        } else {
            format!("{}{suffix}", self.inner.cookie_prefix)
        }
    }

    pub(crate) fn session_cookie(&self) -> String {
        self.cookie_name("_session")
    }

    pub(crate) fn browser_cookie(&self) -> String {
        self.cookie_name("_signin")
    }

    pub(crate) fn check_cookie(&self) -> String {
        self.cookie_name("_checked")
    }

    pub(crate) fn invalidate_valid(&self, id: &str) {
        let mut st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        st.valid_cache.remove(id);
        st.valid_gen = st.valid_gen.wrapping_add(1);
    }

    pub(crate) async fn run_session_ended(&self, session: Session) {
        if let Some(ref hook) = self.inner.hooks.session_ended {
            hook(session).await;
        }
    }
}

fn start_sweeper(weak: std::sync::Weak<AuthInner>, mut stop_rx: watch::Receiver<bool>) -> JoinHandle<()> {
    tokio::spawn(async move {
        let start = tokio::time::Instant::now() + SWEEP_INTERVAL;
        let mut ticker = tokio::time::interval_at(start, SWEEP_INTERVAL);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = stop_rx.changed() => {
                    if *stop_rx.borrow() {
                        return;
                    }
                }
                _ = ticker.tick() => {
                    let Some(inner) = weak.upgrade() else {
                        return;
                    };
                    let now = (inner.clock)();
                    {
                        let mut st = inner.state.lock().unwrap_or_else(|e| e.into_inner());
                        sweep_locked(&mut st, now);
                    }
                    let res = tokio::time::timeout(
                        Duration::from_secs(30),
                        inner.sessions.delete_expired(now),
                    ).await;
                    if *stop_rx.borrow() {
                        return;
                    }
                    match res {
                        Ok(Ok(())) => {}
                        Ok(Err(e)) => (inner.logger)(&format!("webauth: session sweep failed: {e}")),
                        Err(_) => (inner.logger)("webauth: session sweep failed: timed out"),
                    }
                }
            }
        }
    })
}

pub(crate) fn sweep_locked(st: &mut AuthState, now: DateTime<Utc>) {
    st.pending.retain(|_, t| now < t.expires);
    st.valid_cache.retain(|_, e| now < e.valid_until && now < e.session_exp);
}

struct ValidatedConfig {
    issuer: String,
    client_id: String,
    client_secret: String,
    public_origin: String,
    production: bool,
    session_ttl: Duration,
    transaction_ttl: Duration,
    http: reqwest::Client,
    clock: Clock,
    cookie_prefix: String,
    failed_path: String,
    logger: Logger,
    sessions: Arc<dyn SessionStore>,
    valid_ttl: Duration,
    quick_check: bool,
    suite_sign_out: bool,
    app_access_claim: Option<String>,
}

fn validate_config(cfg: Config) -> Result<ValidatedConfig, Error> {
    if cfg.issuer.is_empty() || cfg.client_id.is_empty() || cfg.client_secret.is_empty() || cfg.public_origin.is_empty()
    {
        return Err(Error::Config(
            "issuer, client id, client secret and public origin are required".into(),
        ));
    }

    let origin = parse_origin(&cfg.public_origin)?;
    if cfg.production {
        if origin.scheme() != "https" || !cfg.issuer.starts_with("https://") {
            return Err(Error::Config(
                "production needs an https origin and an https issuer".into(),
            ));
        }
    } else if origin.scheme() != "http" || !is_loopback_host(&origin) {
        return Err(Error::Config(format!(
            "outside production the origin must be http on a loopback address, not {:?}",
            cfg.public_origin
        )));
    }

    let session_ttl = if cfg.session_ttl.is_zero() {
        DEFAULT_SESSION_TTL
    } else {
        cfg.session_ttl
    };
    let transaction_ttl = if cfg.transaction_ttl.is_zero() {
        DEFAULT_TRANSACTION_TTL
    } else {
        cfg.transaction_ttl
    };
    let clock: Clock = cfg.clock.unwrap_or_else(|| Arc::new(Utc::now));
    let cookie_prefix = if cfg.cookie_prefix.is_empty() {
        "visi".to_owned()
    } else if !is_cookie_token(&cfg.cookie_prefix) {
        return Err(Error::Config(format!(
            "cookie prefix {:?} may only hold letters, digits, '-' and '_'",
            cfg.cookie_prefix
        )));
    } else {
        cfg.cookie_prefix
    };
    let failed_path = if cfg.failed_path.is_empty() {
        FAILED_PATH.to_owned()
    } else if safe_return(&cfg.failed_path) != cfg.failed_path {
        return Err(Error::Config(format!(
            "failed path {:?} is not an app-relative path",
            cfg.failed_path
        )));
    } else {
        cfg.failed_path
    };
    let logger: Logger = cfg.logger.unwrap_or_else(|| Arc::new(|msg| tracing::warn!("{msg}")));
    let http = match cfg.http_client {
        Some(c) => c,
        None => reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
            .map_err(|e| Error::Config(format!("failed to build HTTP client: {e}")))?,
    };
    let sessions: Arc<dyn SessionStore> = cfg
        .sessions
        .unwrap_or_else(|| Arc::new(MemoryStore::with_clock(clock.clone())));
    let valid_ttl = match cfg.valid_cache {
        ValidCache::Default => DEFAULT_VALID_CACHE,
        ValidCache::For(d) => d,
        ValidCache::Disabled => Duration::ZERO,
    };
    let app_access_claim = match cfg.app_access_claim {
        None => None,
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Err(Error::Config("app_access_claim must not be empty".into()));
            }
            Some(trimmed.to_owned())
        }
    };

    Ok(ValidatedConfig {
        issuer: cfg.issuer,
        client_id: cfg.client_id,
        client_secret: cfg.client_secret,
        public_origin: cfg.public_origin,
        production: cfg.production,
        session_ttl,
        transaction_ttl,
        http,
        clock,
        cookie_prefix,
        failed_path,
        logger,
        sessions,
        valid_ttl,
        quick_check: cfg.quick_check,
        suite_sign_out: cfg.suite_sign_out,
        app_access_claim,
    })
}

fn parse_origin(raw: &str) -> Result<Url, Error> {
    let invalid = || Error::Config(format!("public origin {raw:?} is not scheme://host[:port]"));
    if raw.ends_with('/') || raw.contains('?') || raw.contains('#') {
        return Err(invalid());
    }
    let u = Url::parse(raw).map_err(|_| invalid())?;
    if u.host_str().is_none_or(str::is_empty)
        || u.path() != "/"
        || u.query().is_some()
        || u.fragment().is_some()
        || !u.username().is_empty()
        || u.password().is_some()
        || u.authority().contains('@')
    {
        return Err(invalid());
    }
    Ok(u)
}

fn is_loopback_host(u: &Url) -> bool {
    match u.host() {
        Some(Host::Domain("localhost")) => true,
        Some(Host::Ipv4(ip)) => IpAddr::V4(ip).is_loopback(),
        Some(Host::Ipv6(ip)) => IpAddr::V6(ip).is_loopback(),
        _ => false,
    }
}

fn is_cookie_token(s: &str) -> bool {
    !s.is_empty() && s.len() <= 64 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Returns `path` if it is a safe app-relative path, and `"/"` otherwise.
///
/// Refuses schemes, hosts, protocol-relative (`//`) or backslash (`\`) tricks,
/// control characters, and paths longer than 1024 bytes.
pub fn safe_return(path: &str) -> String {
    if path.is_empty() || path.len() > 1024 || !path.starts_with('/') {
        return "/".to_owned();
    }
    if path.starts_with("//") || path.starts_with("/\\") || path.contains('\\') {
        return "/".to_owned();
    }
    if path.chars().any(|c| (c as u32) < 0x20 || c == '\x7f') {
        return "/".to_owned();
    }
    let Ok(base) = Url::parse("http://example.invalid") else {
        return "/".to_owned();
    };
    let Ok(joined) = base.join(path) else {
        return "/".to_owned();
    };
    if joined.scheme() != "http"
        || joined.host_str() != Some("example.invalid")
        || !joined.username().is_empty()
        || joined.password().is_some()
    {
        return "/".to_owned();
    }
    path.to_owned()
}

/// Marks response headers as never to be cached or stored.
pub fn no_store(headers: &mut HeaderMap) {
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(PRAGMA, HeaderValue::from_static("no-cache"));
}

/// Writes `value` as an uncached JSON response with `status`.
pub fn write_json<T: Serialize>(status: StatusCode, value: &T) -> Response {
    let body = serde_json::to_vec(value).expect("JSON serialization failed");
    let mut resp = (status, body).into_response();
    no_store(resp.headers_mut());
    resp.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static("application/json; charset=utf-8"),
    );
    resp
}

pub(crate) fn random_token(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    getrandom::fill(&mut buf).expect("OS randomness unavailable");
    URL_SAFE_NO_PAD.encode(buf)
}

pub(crate) fn digest(s: &str) -> [u8; 32] {
    Sha256::digest(s.as_bytes()).into()
}

pub(crate) fn session_id(token: &str) -> String {
    let d = digest(&format!("session:{token}"));
    URL_SAFE_NO_PAD.encode(d)
}

pub(crate) fn sanitize(s: &str) -> String {
    let mut out = String::new();
    for ch in s.chars().take(200) {
        if (ch as u32) < 0x20 || ch == '\x7f' {
            out.push('?');
        } else {
            out.push(ch);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pkce_s256_matches_rfc_7636_vector() {
        // RFC 7636 Appendix B test vector.
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        let challenge = oidc::pkce_s256_challenge(verifier);
        assert_eq!(challenge, "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM");
    }

    #[test]
    fn parse_origin_rejects_trailing_slash_userinfo_and_query() {
        assert!(parse_origin("http://127.0.0.1:8080").is_ok());
        assert!(parse_origin("http://[::1]:8080").is_ok());
        assert!(parse_origin("https://app.example").is_ok());
        assert!(parse_origin("http://127.0.0.1:8080/").is_err());
        assert!(parse_origin("http://127.0.0.1:8080/app").is_err());
        assert!(parse_origin("http://user@127.0.0.1:8080").is_err());
        assert!(parse_origin("http://127.0.0.1:8080?a=1").is_err());
        assert!(parse_origin("http://127.0.0.1:8080#top").is_err());

        let v6 = parse_origin("http://[::1]:8080").unwrap();
        assert!(is_loopback_host(&v6));
        let lh = parse_origin("http://localhost:3000").unwrap();
        assert!(is_loopback_host(&lh));
        let pub_host = parse_origin("https://app.example").unwrap();
        assert!(!is_loopback_host(&pub_host));
    }

    #[test]
    fn sanitize_replaces_control_chars_and_truncates() {
        assert_eq!(sanitize("ok\r\nline\x7f"), "ok??line?");
        let long = "a".repeat(250);
        assert_eq!(sanitize(&long).len(), 200);
    }

    #[test]
    fn production_config_validates_https_end_to_end() {
        let ok = validate_config(Config {
            issuer: "https://issuer.example".into(),
            client_id: "cid".into(),
            client_secret: "sec".into(),
            public_origin: "https://app.example".into(),
            production: true,
            ..Config::default()
        });
        assert!(ok.is_ok());
    }
}
