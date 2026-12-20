//! Request authentication. Agents use `Authorization: Bearer vbk_…` keys
//! (only the SHA-256 is stored). People sign in through the suite OIDC issuer
//! (`webauth`, backed by Postgres sessions); `X-Dev-Person: <uuid>` works only
//! when `dev_auth` is explicitly enabled (`--dev-auth`), for local development
//! and tests.

use std::fmt;
use std::sync::Arc;

use axum::Json;
use axum::extract::FromRequestParts;
use axum::http::header::{CACHE_CONTROL, CONTENT_TYPE, HeaderValue, PRAGMA, REFERRER_POLICY, X_CONTENT_TYPE_OPTIONS};
use axum::http::request::Parts;
use axum::http::{Method, StatusCode};
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, Utc};
use serde_json::json;
use sha2::{Digest, Sha256};
use uuid::Uuid;
use visibooks_domain::mail::escape_html;
use visibooks_store::Store;
use visibooks_store::access::{self, PersonResolution, ResolvePersonError, ResolvedPerson};

use crate::commands::CommandError;
use crate::{Actor, AppState, Clock, error_response};

pub const KEY_PREFIX: &str = "vbk_";
/// Default OIDC claim carrying the list of suite app keys the account may use.
pub const DEFAULT_APP_ACCESS_CLAIM: &str = "visi_apps";
/// Default app key expected in the app-access claim for VisiBooks.
pub const DEFAULT_APP_KEY: &str = "books";

/// A new random agent key and the hash to store for it.
pub fn new_agent_key() -> (String, Vec<u8>) {
    let mut b = [0u8; 32];
    getrandom::fill(&mut b).expect("random bytes");
    let key = format!("{KEY_PREFIX}{}", hex::encode(b));
    let hash = hash_key(&key);
    (key, hash)
}

pub fn hash_key(key: &str) -> Vec<u8> {
    Sha256::digest(key.as_bytes()).to_vec()
}

/// Configuration for OIDC suite sign-in via [`webauth`].
#[derive(Clone)]
pub struct SuiteAuthConfig {
    pub issuer: String,
    pub client_id: String,
    pub client_secret: String,
    pub public_origin: String,
    pub production: bool,
    pub suite_sign_out: bool,
    /// OIDC claim name listing the app keys the account may use (default `"visi_apps"`).
    pub app_access_claim: String,
    /// App key required in `app_access_claim` to sign in (default `"books"`).
    pub app_key: String,
    /// Admin console URL linked from the app-access refusal page.
    /// Defaults to `<issuer>/admin/apps` when unset.
    pub admin_console_url: Option<String>,
}

impl fmt::Debug for SuiteAuthConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SuiteAuthConfig")
            .field("issuer", &self.issuer)
            .field("client_id", &self.client_id)
            .field("client_secret", &"[REDACTED]")
            .field("public_origin", &self.public_origin)
            .field("production", &self.production)
            .field("suite_sign_out", &self.suite_sign_out)
            .field("app_access_claim", &self.app_access_claim)
            .field("app_key", &self.app_key)
            .field("admin_console_url", &self.admin_console_url)
            .finish()
    }
}

/// Validates and resolves the admin console URL linked from the sign-in refusal page.
pub fn resolve_admin_console_url(issuer: &str, configured: Option<&str>, production: bool) -> anyhow::Result<String> {
    let raw = match configured.map(str::trim).filter(|s| !s.is_empty()) {
        Some(u) => u.to_owned(),
        None => format!("{}/admin/apps", issuer.trim_end_matches('/')),
    };
    let parsed = reqwest::Url::parse(&raw).map_err(|e| anyhow::anyhow!("invalid admin console URL: {e}"))?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        anyhow::bail!("admin console URL must use http or https with a host");
    }
    if production && parsed.scheme() != "https" {
        anyhow::bail!("admin console URL must use https in production");
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        anyhow::bail!("admin console URL must not include credentials");
    }
    Ok(raw)
}

/// Plain HTML refusal page returned when a signing-in account's app-access
/// claim does not include the configured VisiBooks app key.
pub fn app_access_refused_response(admin_console_url: &str) -> Response {
    let escaped_url = escape_html(admin_console_url);
    let body = format!(
        "<!doctype html>\n\
         <html lang=\"en\">\n\
         <head>\n\
         <meta charset=\"utf-8\">\n\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n\
         <title>VisiBooks isn&#39;t switched on</title>\n\
         </head>\n\
         <body>\n\
         <main>\n\
         <h1>VisiBooks isn&#39;t switched on for your organisation</h1>\n\
         <p>Your account does not currently have access to VisiBooks. An owner or admin of your organisation can switch VisiBooks on in the admin console.</p>\n\
         <p><a href=\"{escaped_url}\">Open the admin console</a></p>\n\
         </main>\n\
         </body>\n\
         </html>\n"
    );
    let mut resp = (StatusCode::FORBIDDEN, body).into_response();
    let headers = resp.headers_mut();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("text/html; charset=utf-8"));
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(PRAGMA, HeaderValue::from_static("no-cache"));
    headers.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    headers.insert(REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    resp
}

#[derive(Debug, thiserror::Error)]
pub enum IdentityResolutionError {
    #[error("ambiguous email link: {matches} imported people share this verified email")]
    AmbiguousEmail { matches: usize },
    #[error(transparent)]
    Internal(#[from] anyhow::Error),
}

/// Resolves a verified [`webauth::Identity`] to a VisiBooks `Person`, linking a
/// unique `rails-import` person by verified email on first sign-in or creating
/// a new person. Refuses ambiguous email matches without modifying any rows.
pub async fn resolve_identity(
    store: &Store,
    identity: &webauth::Identity,
    now: DateTime<Utc>,
) -> Result<ResolvedPerson, IdentityResolutionError> {
    let mut tx = store.begin_unscoped().await?;
    match access::resolve_suite_person(
        &mut tx,
        &identity.issuer,
        &identity.subject,
        &identity.email,
        &identity.name,
        now,
    )
    .await
    {
        Ok(resolved) => {
            tx.commit().await.map_err(anyhow::Error::from)?;
            if resolved.outcome == PersonResolution::LinkedFromImport {
                tracing::info!(
                    person_id = %resolved.person.id,
                    issuer = %identity.issuer,
                    "linked imported person to suite identity"
                );
            }
            Ok(resolved)
        }
        Err(ResolvePersonError::AmbiguousEmail { matches }) => {
            tx.rollback().await.ok();
            Err(IdentityResolutionError::AmbiguousEmail { matches })
        }
        Err(ResolvePersonError::Db(err)) => {
            tx.rollback().await.ok();
            Err(IdentityResolutionError::Internal(err.into()))
        }
    }
}

/// Initializes Postgres-backed [`webauth::Auth`] with person-linking wired into
/// the sign-in callback hook.
///
/// Runs `webauth`'s Postgres migrations (`webauth_sessions`,
/// `webauth_migrations`) idempotently before constructing [`webauth::Auth`].
pub async fn init_suite_auth(cfg: SuiteAuthConfig, store: Store, clock: Clock) -> anyhow::Result<webauth::Auth> {
    let app_access_claim = {
        let trimmed = cfg.app_access_claim.trim();
        if trimmed.is_empty() {
            DEFAULT_APP_ACCESS_CLAIM.to_owned()
        } else {
            trimmed.to_owned()
        }
    };
    let app_key = {
        let trimmed = cfg.app_key.trim();
        if trimmed.is_empty() {
            DEFAULT_APP_KEY.to_owned()
        } else {
            trimmed.to_owned()
        }
    };
    let admin_console_url = resolve_admin_console_url(&cfg.issuer, cfg.admin_console_url.as_deref(), cfg.production)?;

    let pg_store = Arc::new(webauth::PgStore::new(store.pool().clone()));
    pg_store.migrate().await?;

    let sessions_for_hook: Arc<dyn webauth::SessionStore> = pg_store.clone();
    let store_for_hook = store.clone();
    let clock_for_hook = clock.clone();

    let hooks = webauth::Hooks::new()
        .before_sign_in(move |identity, _intent, _return_path| {
            // The issuer omits the claim when it has no app catalogue ("show
            // everything"), so only a claim that is present and lacks this app
            // refuses. The issuer itself refuses disallowed sign-ins when it
            // enforces; this is the backstop.
            if identity.apps.is_none() || identity.has_app(&app_key) {
                Ok(())
            } else {
                tracing::warn!(
                    issuer = %identity.issuer,
                    subject = %identity.subject,
                    app_key = %app_key,
                    "refused suite sign-in: app key missing from app-access claim"
                );
                Err(app_access_refused_response(&admin_console_url))
            }
        })
        .on_sign_in_async(move |session, _intent, return_path| {
            let store = store_for_hook.clone();
            let sessions = sessions_for_hook.clone();
            let clock = clock_for_hook.clone();
            async move {
                let now = clock();
                match resolve_identity(&store, &session.identity, now).await {
                    Ok(_) => return_path,
                    Err(IdentityResolutionError::AmbiguousEmail { matches }) => {
                        tracing::warn!(
                            issuer = %session.identity.issuer,
                            subject = %session.identity.subject,
                            matches,
                            "refused suite sign-in: ambiguous rails-import email match"
                        );
                        if let Err(err) = sessions.delete(&session.id).await {
                            tracing::warn!(error = %err, "failed to delete session after ambiguous email link");
                        }
                        webauth::FAILED_PATH.to_owned()
                    }
                    Err(IdentityResolutionError::Internal(err)) => {
                        tracing::error!(error = ?err, "failed to resolve person during suite sign-in");
                        if let Err(del_err) = sessions.delete(&session.id).await {
                            tracing::warn!(error = %del_err, "failed to delete session after sign-in error");
                        }
                        webauth::FAILED_PATH.to_owned()
                    }
                }
            }
        });

    let auth = webauth::Auth::new(
        webauth::Config {
            issuer: cfg.issuer,
            client_id: cfg.client_id,
            client_secret: cfg.client_secret,
            public_origin: cfg.public_origin,
            production: cfg.production,
            clock: Some(clock),
            sessions: Some(pg_store),
            suite_sign_out: cfg.suite_sign_out,
            app_access_claim: Some(app_access_claim),
            ..webauth::Config::default()
        },
        hooks,
    )
    .await?;

    Ok(auth)
}

pub struct Authenticated(pub Actor);

impl FromRequestParts<AppState> for Authenticated {
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, Self::Rejection> {
        let unauthorized = || {
            error_response(&CommandError::Forbidden(
                "sign in, or send an agent key as a Bearer token".into(),
            ))
        };
        if let Some(h) = parts.headers.get(axum::http::header::AUTHORIZATION) {
            let key = h
                .to_str()
                .ok()
                .and_then(|v| v.strip_prefix("Bearer "))
                .ok_or_else(unauthorized)?;
            if !key.starts_with(KEY_PREFIX) {
                return Err(unauthorized());
            }
            let now = (state.clock)();
            let mut tx = state
                .store
                .begin_unscoped()
                .await
                .map_err(|e| error_response(&e.into()))?;
            let found = access::agent_key_by_hash(&mut tx, &hash_key(key))
                .await
                .map_err(|e| error_response(&e.into()))?;
            let Some(k) = found else {
                tx.rollback().await.ok();
                return Err(unauthorized());
            };
            if let Err(auth_err) =
                visibooks_domain::permissions::check_agent_key_active(k.revoked_at, k.paused_at, k.expires_at, now)
            {
                tx.rollback().await.ok();
                return Err((
                    StatusCode::FORBIDDEN,
                    Json(json!({
                        "error": {
                            "code": auth_err.code(),
                            "message": auth_err.message(),
                        }
                    })),
                )
                    .into_response());
            }
            access::touch_agent_key_last_used(&mut tx, k.id, now)
                .await
                .map_err(|e| error_response(&e.into()))?;
            tx.commit().await.map_err(|e| error_response(&CommandError::from(e)))?;
            return Ok(Authenticated(Actor::Agent {
                key_id: k.id,
                company_id: k.company_id,
                scopes: k.scopes,
                read_only: k.read_only,
            }));
        }
        if let Some(ref webauth) = state.webauth
            && let Some(session) = webauth.current(&parts.headers).await
        {
            if !matches!(parts.method, Method::GET | Method::HEAD | Method::OPTIONS)
                && !webauth.same_origin(&parts.headers)
            {
                tracing::warn!(
                    method = %parts.method,
                    path = %parts.uri.path(),
                    "refused cross-origin cookie-authenticated request"
                );
                return Err((
                    StatusCode::FORBIDDEN,
                    Json(json!({
                        "error": {
                            "code": "forbidden_origin",
                            "message": "cross-origin request refused",
                        }
                    })),
                )
                    .into_response());
            }
            let now = (state.clock)();
            match resolve_identity(&state.store, &session.identity, now).await {
                Ok(resolved) => {
                    return Ok(Authenticated(Actor::Person {
                        person_id: resolved.person.id,
                    }));
                }
                Err(IdentityResolutionError::AmbiguousEmail { matches }) => {
                    tracing::warn!(
                        issuer = %session.identity.issuer,
                        subject = %session.identity.subject,
                        matches,
                        "refused suite session: ambiguous rails-import email match"
                    );
                    return Err((
                        StatusCode::FORBIDDEN,
                        Json(json!({
                            "error": {
                                "code": "ambiguous_identity",
                                "message": "sign-in refused: multiple imported accounts match your verified email",
                            }
                        })),
                    )
                        .into_response());
                }
                Err(IdentityResolutionError::Internal(err)) => {
                    return Err(error_response(&CommandError::Internal(err)));
                }
            }
        }
        if state.dev_auth
            && let Some(id) = parts
                .headers
                .get("x-dev-person")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| Uuid::parse_str(v).ok())
        {
            return Ok(Authenticated(Actor::Person { person_id: id }));
        }
        Err(unauthorized().into_response())
    }
}
