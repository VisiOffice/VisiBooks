//! Request authentication. Agents use `Authorization: Bearer vbk_…` keys
//! (only the SHA-256 is stored). People sign in through the suite OIDC issuer
//! (`webauth`, backed by Postgres sessions); `X-Dev-Person: <uuid>` works only
//! when `dev_auth` is explicitly enabled (`--dev-auth`), for local development
//! and tests.

use std::sync::Arc;

use axum::Json;
use axum::extract::FromRequestParts;
use axum::http::request::Parts;
use axum::http::{Method, StatusCode};
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, Utc};
use serde_json::json;
use sha2::{Digest, Sha256};
use uuid::Uuid;
use visibooks_store::Store;
use visibooks_store::access::{self, PersonResolution, ResolvePersonError, ResolvedPerson};

use crate::commands::CommandError;
use crate::{Actor, AppState, Clock, error_response};

pub const KEY_PREFIX: &str = "vbk_";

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
#[derive(Debug, Clone)]
pub struct SuiteAuthConfig {
    pub issuer: String,
    pub client_id: String,
    pub client_secret: String,
    pub public_origin: String,
    pub production: bool,
    pub suite_sign_out: bool,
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
    let pg_store = Arc::new(webauth::PgStore::new(store.pool().clone()));
    pg_store.migrate().await?;

    let sessions_for_hook: Arc<dyn webauth::SessionStore> = pg_store.clone();
    let store_for_hook = store.clone();
    let clock_for_hook = clock.clone();

    let hooks = webauth::Hooks::new().on_sign_in_async(move |session, _intent, return_path| {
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
