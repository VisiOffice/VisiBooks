//! Request authentication. Agents use `Authorization: Bearer vbk_…` keys
//! (only the SHA-256 is stored). People will sign in through the suite issuer
//! (webauth-rs, issue #3); until then `X-Dev-Person: <uuid>` works when
//! `dev_auth` is on, for local development and tests only.

use axum::extract::FromRequestParts;
use axum::http::request::Parts;
use axum::response::{IntoResponse, Response};
use sha2::{Digest, Sha256};
use uuid::Uuid;
use visibooks_store::access;

use crate::commands::CommandError;
use crate::{Actor, AppState, error_response};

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
            let mut tx = state
                .store
                .begin_unscoped()
                .await
                .map_err(|e| error_response(&e.into()))?;
            let found = access::agent_key_by_hash(&mut tx, &hash_key(key))
                .await
                .map_err(|e| error_response(&e.into()))?;
            tx.rollback().await.ok();
            let k = found.ok_or_else(unauthorized)?;
            return Ok(Authenticated(Actor::Agent {
                key_id: k.id,
                company_id: k.company_id,
                scopes: k.scopes,
            }));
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
