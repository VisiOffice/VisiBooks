//! Signed, expiring public digest-settings tokens and CSRF-safe public routes
//! (`GET /public/books/digest/{token}`, `POST /public/books/digest/{token}`)
//! (issue #126).
//!
//! Security model:
//! - Settings tokens are HMAC-SHA256 signed over `(digest_email_id, person_id, exp)`
//!   with a 90-day TTL and ALSO verified by SHA-256 hash against `digest_emails`
//!   through the narrow SELECT-only `digest_emails_settings_token_lookup` RLS policy.
//! - Separate from `reply_token`: a settings token can never authenticate a reply
//!   and a reply token can never open or mutate settings.
//! - `GET` is strictly read-only (mail scanners following links never mutate state),
//!   issues an `HttpOnly; SameSite=Lax` double-submit CSRF cookie, and renders an
//!   HTML-escaped form carrying the matching HMAC-bound hidden `csrf_token`.
//! - `POST` refuses `Sec-Fetch-Site: cross-site`, verifies the double-submit
//!   CSRF token in constant time, validates `frequency` in `{daily, weekly, off}`,
//!   and updates `notification_settings.digest_frequency` across every company
//!   the person can view.

use std::fmt;

use axum::extract::{Form, Path, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::{DateTime, Duration, Utc};
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use subtle::ConstantTimeEq;
use uuid::Uuid;
use visibooks_domain::digest::{DIGEST_SETTINGS_TTL_DAYS, render_digest_settings_page};
use visibooks_domain::notification::DigestFrequency;
use visibooks_store::{access, digests as store_digests, notifications as store_notif};

use crate::AppState;

type HmacSha256 = Hmac<Sha256>;

const SETTINGS_TOKEN_DOMAIN: &[u8] = b"visibooks-digest-settings-token-v1\0";
const SETTINGS_CSRF_DOMAIN: &[u8] = b"visibooks-digest-settings-csrf-v1\0";
const CSRF_COOKIE_NAME: &str = "vb_digest_csrf";
const MAX_TOKEN_LEN: usize = 512;

static X_ROBOTS_TAG: HeaderName = HeaderName::from_static("x-robots-tag");

/// HMAC-SHA256 signing key derived from [`crate::confirm::ConfirmKey`] for
/// expiring public digest-settings links and their CSRF form tokens.
#[derive(Clone)]
pub struct DigestSettingsKey([u8; 32]);

impl fmt::Debug for DigestSettingsKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("DigestSettingsKey(<redacted>)")
    }
}

/// Verified claims inside a signed digest-settings token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DigestSettingsClaims {
    pub digest_email_id: Uuid,
    pub person_id: Uuid,
    pub expires_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DigestSettingsTokenError {
    Malformed,
    InvalidSignature,
    Expired,
}

#[derive(Serialize, Deserialize)]
struct DigestSettingsPayload {
    d: Uuid,
    p: Uuid,
    exp: i64,
}

impl DigestSettingsKey {
    pub fn from_subkey(subkey: [u8; 32]) -> Self {
        Self(subkey)
    }

    fn sign_token(&self, payload_b64: &str) -> String {
        let mut mac = HmacSha256::new_from_slice(&self.0).expect("hmac key");
        mac.update(SETTINGS_TOKEN_DOMAIN);
        mac.update(payload_b64.as_bytes());
        hex::encode(mac.finalize().into_bytes())
    }

    /// Mints a signed settings token valid for [`DIGEST_SETTINGS_TTL_DAYS`] (90 days).
    pub fn issue(&self, digest_email_id: Uuid, person_id: Uuid, now: DateTime<Utc>) -> String {
        let exp = (now + Duration::days(DIGEST_SETTINGS_TTL_DAYS)).timestamp();
        let payload = DigestSettingsPayload {
            d: digest_email_id,
            p: person_id,
            exp,
        };
        let raw = serde_json::to_vec(&payload).expect("serialize digest settings payload");
        let payload_b64 = URL_SAFE_NO_PAD.encode(raw);
        let sig = self.sign_token(&payload_b64);
        format!("{payload_b64}.{sig}")
    }

    /// Builds the full public settings URL for inclusion in a daily digest email.
    pub fn settings_url(&self, public_origin: &str, token: &str) -> String {
        let origin = public_origin.trim().trim_end_matches('/');
        format!("{origin}/public/books/digest/{token}")
    }

    /// Verifies the HMAC signature and expiration of a settings token.
    pub fn verify(&self, token: &str, now: DateTime<Utc>) -> Result<DigestSettingsClaims, DigestSettingsTokenError> {
        let trimmed = token.trim();
        if trimmed.is_empty() || trimmed.len() > MAX_TOKEN_LEN {
            return Err(DigestSettingsTokenError::Malformed);
        }
        let (payload_b64, sig) = trimmed.split_once('.').ok_or(DigestSettingsTokenError::Malformed)?;
        if payload_b64.is_empty() || sig.is_empty() || sig.contains('.') {
            return Err(DigestSettingsTokenError::Malformed);
        }
        let want = self.sign_token(payload_b64);
        if !bool::from(want.as_bytes().ct_eq(sig.as_bytes())) {
            return Err(DigestSettingsTokenError::InvalidSignature);
        }
        let raw = URL_SAFE_NO_PAD
            .decode(payload_b64)
            .map_err(|_| DigestSettingsTokenError::Malformed)?;
        let payload: DigestSettingsPayload =
            serde_json::from_slice(&raw).map_err(|_| DigestSettingsTokenError::Malformed)?;
        if now.timestamp() > payload.exp {
            return Err(DigestSettingsTokenError::Expired);
        }
        let expires_at = DateTime::<Utc>::from_timestamp(payload.exp, 0).ok_or(DigestSettingsTokenError::Malformed)?;
        Ok(DigestSettingsClaims {
            digest_email_id: payload.d,
            person_id: payload.p,
            expires_at,
        })
    }

    /// Computes the HMAC-bound CSRF form token for `(nonce, digest_email_id, person_id)`.
    pub fn csrf_token_for(&self, nonce: &str, digest_email_id: Uuid, person_id: Uuid) -> String {
        let mut mac = HmacSha256::new_from_slice(&self.0).expect("hmac key");
        mac.update(SETTINGS_CSRF_DOMAIN);
        mac.update(nonce.as_bytes());
        mac.update(b":");
        mac.update(digest_email_id.as_bytes());
        mac.update(b":");
        mac.update(person_id.as_bytes());
        hex::encode(mac.finalize().into_bytes())
    }

    /// Constant-time verification of the double-submit CSRF token.
    pub fn verify_csrf(&self, cookie_nonce: &str, form_token: &str, digest_email_id: Uuid, person_id: Uuid) -> bool {
        if cookie_nonce.is_empty() || form_token.is_empty() {
            return false;
        }
        let expected = self.csrf_token_for(cookie_nonce, digest_email_id, person_id);
        bool::from(expected.as_bytes().ct_eq(form_token.trim().as_bytes()))
    }
}

fn generate_csrf_nonce() -> String {
    let mut bytes = [0u8; 24];
    getrandom::fill(&mut bytes).expect("random bytes");
    URL_SAFE_NO_PAD.encode(bytes)
}

fn read_csrf_cookie(headers: &HeaderMap) -> Option<String> {
    for val in headers.get_all(header::COOKIE) {
        let Ok(raw) = val.to_str() else { continue };
        for part in raw.split(';') {
            let trimmed = part.trim();
            if let Some((name, v)) = trimmed.split_once('=')
                && name.trim() == CSRF_COOKIE_NAME
            {
                let v = v.trim();
                if !v.is_empty() {
                    return Some(v.to_owned());
                }
            }
        }
    }
    None
}

fn build_csrf_cookie_header(state: &AppState, nonce: &str) -> HeaderValue {
    let secure = state
        .public_origin
        .as_deref()
        .is_some_and(|o| o.trim().starts_with("https://"));
    let mut s = format!("{CSRF_COOKIE_NAME}={nonce}; Path=/public/books/digest; HttpOnly; SameSite=Lax");
    if secure {
        s.push_str("; Secure");
    }
    HeaderValue::from_str(&s).expect("valid cookie header")
}

fn plain_response(status: StatusCode, msg: &'static str) -> Response {
    (
        status,
        [
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/plain; charset=utf-8"),
            ),
            (header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff")),
            (header::REFERRER_POLICY, HeaderValue::from_static("no-referrer")),
            (X_ROBOTS_TAG.clone(), HeaderValue::from_static("noindex, nofollow")),
            (header::CACHE_CONTROL, HeaderValue::from_static("private, no-store")),
        ],
        msg,
    )
        .into_response()
}

fn html_response_with_cookie(status: StatusCode, html: String, set_cookie: Option<HeaderValue>) -> Response {
    let mut resp = (
        status,
        [
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/html; charset=utf-8"),
            ),
            (header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff")),
            (header::REFERRER_POLICY, HeaderValue::from_static("no-referrer")),
            (X_ROBOTS_TAG.clone(), HeaderValue::from_static("noindex, nofollow")),
            (header::CACHE_CONTROL, HeaderValue::from_static("private, no-store")),
        ],
        html,
    )
        .into_response();
    if let Some(cookie) = set_cookie {
        resp.headers_mut().append(header::SET_COOKIE, cookie);
    }
    resp
}

enum ResolvedSettingsToken {
    Valid(store_digests::DigestEmailRow),
    NotFound,
    Expired,
    Internal(anyhow::Error),
}

async fn resolve_settings_token(state: &AppState, raw_token: &str, now: DateTime<Utc>) -> ResolvedSettingsToken {
    let claims = match state.digest_settings_key.verify(raw_token, now) {
        Ok(c) => c,
        Err(DigestSettingsTokenError::Expired) => return ResolvedSettingsToken::Expired,
        Err(DigestSettingsTokenError::Malformed | DigestSettingsTokenError::InvalidSignature) => {
            return ResolvedSettingsToken::NotFound;
        }
    };

    let mut tx = match state.store.begin_unscoped().await {
        Ok(tx) => tx,
        Err(e) => return ResolvedSettingsToken::Internal(e),
    };
    let found = store_digests::find_digest_by_settings_token(&mut tx, raw_token).await;
    tx.rollback().await.ok();
    match found {
        Ok(Some(row)) if row.id == claims.digest_email_id && row.person_id == claims.person_id => {
            ResolvedSettingsToken::Valid(row)
        }
        Ok(_) => ResolvedSettingsToken::NotFound,
        Err(e) => ResolvedSettingsToken::Internal(e),
    }
}

/// Resolves a person's current effective digest frequency across every company
/// they have a grant on (`daily` > `weekly` > `off`).
pub(crate) async fn effective_digest_frequency_for_person(
    state: &AppState,
    person_id: Uuid,
) -> anyhow::Result<DigestFrequency> {
    let mut tx = state.store.begin_unscoped().await?;
    let companies = access::companies_for(&mut tx, person_id).await?;
    tx.rollback().await.ok();

    let mut effective = DigestFrequency::Off;
    for (company, _) in companies {
        let mut ctx = state.store.begin(company.id).await?;
        let settings = store_notif::get_settings(&mut ctx, person_id).await?;
        ctx.rollback().await.ok();
        if let Some(s) = settings {
            match (effective, s.digest_frequency) {
                (_, DigestFrequency::Daily) => effective = DigestFrequency::Daily,
                (DigestFrequency::Off, DigestFrequency::Weekly) => effective = DigestFrequency::Weekly,
                _ => {}
            }
        }
    }
    Ok(effective)
}

/// Updates `notification_settings.digest_frequency` across every company the
/// person has a grant on, preserving each company's `email_enabled` flag.
async fn update_digest_frequency_for_person(
    state: &AppState,
    person_id: Uuid,
    frequency: DigestFrequency,
    now: DateTime<Utc>,
) -> anyhow::Result<()> {
    let mut tx = state.store.begin_unscoped().await?;
    let companies = access::companies_for(&mut tx, person_id).await?;
    tx.rollback().await.ok();

    for (company, _) in companies {
        let mut ctx = state.store.begin(company.id).await?;
        let existing = store_notif::get_settings(&mut ctx, person_id).await?;
        let email_enabled = existing.map(|s| s.email_enabled).unwrap_or(true);
        store_notif::upsert_settings(&mut ctx, company.id, person_id, email_enabled, frequency, now).await?;
        ctx.commit().await?;
    }
    Ok(())
}

/// `GET /public/books/digest/{token}`
///
/// Read-only: verifies the signed, expiring settings token, shows the user's
/// current digest frequency, and sets a double-submit CSRF cookie + form token.
pub async fn show(State(state): State<AppState>, Path(token): Path<String>, headers: HeaderMap) -> Response {
    let now = (state.clock)();
    let digest = match resolve_settings_token(&state, &token, now).await {
        ResolvedSettingsToken::Valid(row) => row,
        ResolvedSettingsToken::NotFound => return plain_response(StatusCode::NOT_FOUND, "This link is invalid."),
        ResolvedSettingsToken::Expired => return plain_response(StatusCode::GONE, "This link has expired."),
        ResolvedSettingsToken::Internal(err) => {
            tracing::error!(error = ?err, "failed resolving digest settings token");
            return plain_response(StatusCode::INTERNAL_SERVER_ERROR, "Internal error");
        }
    };

    let current = match effective_digest_frequency_for_person(&state, digest.person_id).await {
        Ok(f) => f,
        Err(err) => {
            tracing::error!(error = ?err, "failed loading person digest frequency");
            return plain_response(StatusCode::INTERNAL_SERVER_ERROR, "Internal error");
        }
    };

    let (nonce, set_cookie) = match read_csrf_cookie(&headers) {
        Some(existing) => (existing, None),
        None => {
            let fresh = generate_csrf_nonce();
            let header_val = build_csrf_cookie_header(&state, &fresh);
            (fresh, Some(header_val))
        }
    };
    let csrf_token = state
        .digest_settings_key
        .csrf_token_for(&nonce, digest.id, digest.person_id);
    let html = render_digest_settings_page(current, &csrf_token, false);
    html_response_with_cookie(StatusCode::OK, html, set_cookie)
}

#[derive(Deserialize)]
pub struct UpdateDigestSettingsForm {
    pub frequency: Option<String>,
    pub csrf_token: Option<String>,
}

/// `POST /public/books/digest/{token}`
///
/// CSRF-safe frequency update: refuses cross-site Fetch Metadata and invalid or
/// missing double-submit CSRF tokens, validates the requested frequency, and
/// updates `digest_frequency` across the user's companies.
pub async fn update(
    State(state): State<AppState>,
    Path(token): Path<String>,
    headers: HeaderMap,
    Form(form): Form<UpdateDigestSettingsForm>,
) -> Response {
    let now = (state.clock)();
    let digest = match resolve_settings_token(&state, &token, now).await {
        ResolvedSettingsToken::Valid(row) => row,
        ResolvedSettingsToken::NotFound => return plain_response(StatusCode::NOT_FOUND, "This link is invalid."),
        ResolvedSettingsToken::Expired => return plain_response(StatusCode::GONE, "This link has expired."),
        ResolvedSettingsToken::Internal(err) => {
            tracing::error!(error = ?err, "failed resolving digest settings token");
            return plain_response(StatusCode::INTERNAL_SERVER_ERROR, "Internal error");
        }
    };

    if let Some(site) = headers.get("sec-fetch-site").and_then(|v| v.to_str().ok())
        && site.trim().eq_ignore_ascii_case("cross-site")
    {
        return plain_response(StatusCode::FORBIDDEN, "Cross-site requests are not allowed.");
    }

    let cookie_nonce = read_csrf_cookie(&headers).unwrap_or_default();
    let form_csrf = form.csrf_token.as_deref().unwrap_or("");
    if !state
        .digest_settings_key
        .verify_csrf(&cookie_nonce, form_csrf, digest.id, digest.person_id)
    {
        return plain_response(StatusCode::FORBIDDEN, "Invalid or missing CSRF token.");
    }

    let Some(raw_freq) = form.frequency.as_deref().map(str::trim) else {
        return plain_response(StatusCode::UNPROCESSABLE_ENTITY, "Unknown setting.");
    };
    let Some(next_freq) = DigestFrequency::parse(raw_freq) else {
        return plain_response(StatusCode::UNPROCESSABLE_ENTITY, "Unknown setting.");
    };

    if let Err(err) = update_digest_frequency_for_person(&state, digest.person_id, next_freq, now).await {
        tracing::error!(error = ?err, person_id = %digest.person_id, "failed updating digest frequency");
        return plain_response(StatusCode::INTERNAL_SERVER_ERROR, "Internal error");
    }

    let csrf_token = state
        .digest_settings_key
        .csrf_token_for(&cookie_nonce, digest.id, digest.person_id);
    let html = render_digest_settings_page(next_freq, &csrf_token, true);
    html_response_with_cookie(StatusCode::OK, html, None)
}
