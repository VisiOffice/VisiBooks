use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::{DateTime, Utc};
use jsonwebtoken::{Algorithm, DecodingKey, Header, Validation};
use reqwest::header::ACCEPT;
use serde::Deserialize;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use tokio::sync::Mutex;
use url::Url;

use crate::{Error, Identity};

const TOKEN_EXCHANGE_TIMEOUT: Duration = Duration::from_secs(15);
const JWKS_MIN_REFRESH_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Debug, Clone)]
pub(crate) struct Discovery {
    pub authorization_endpoint: String,
    pub token_endpoint: String,
    pub jwks_uri: String,
    pub userinfo_endpoint: String,
}

#[derive(Debug, Deserialize)]
struct DiscoveryDocument {
    issuer: String,
    authorization_endpoint: String,
    token_endpoint: String,
    #[serde(default)]
    jwks_uri: String,
    #[serde(default)]
    userinfo_endpoint: String,
    #[serde(default)]
    code_challenge_methods_supported: Vec<String>,
    #[serde(default)]
    token_endpoint_auth_methods_supported: Vec<String>,
}

/// Fetches and validates `<issuer>/.well-known/openid-configuration`.
pub(crate) async fn discover(http: &reqwest::Client, issuer: &str) -> Result<Discovery, Error> {
    let url = format!("{}/.well-known/openid-configuration", issuer.trim_end_matches('/'));
    let resp = http
        .get(&url)
        .send()
        .await
        .map_err(|e| Error::Discovery(format!("request failed: {e}")))?;
    if !resp.status().is_success() {
        return Err(Error::Discovery(format!("unexpected status {}", resp.status())));
    }
    let doc: DiscoveryDocument = resp
        .json()
        .await
        .map_err(|e| Error::Discovery(format!("invalid JSON: {e}")))?;

    if doc.issuer != issuer {
        return Err(Error::Discovery(format!(
            "discovery issuer {:?} does not match configured issuer {:?}",
            doc.issuer, issuer
        )));
    }
    Url::parse(&doc.authorization_endpoint)
        .map_err(|e| Error::Discovery(format!("invalid authorization_endpoint: {e}")))?;
    Url::parse(&doc.token_endpoint).map_err(|e| Error::Discovery(format!("invalid token_endpoint: {e}")))?;
    if !doc.jwks_uri.is_empty() {
        Url::parse(&doc.jwks_uri).map_err(|e| Error::Discovery(format!("invalid jwks_uri: {e}")))?;
    }
    if !doc.userinfo_endpoint.is_empty() {
        Url::parse(&doc.userinfo_endpoint).map_err(|e| Error::Discovery(format!("invalid userinfo_endpoint: {e}")))?;
    }
    if !doc.code_challenge_methods_supported.iter().any(|m| m == "S256") {
        return Err(Error::Discovery("the issuer does not offer S256 PKCE".into()));
    }
    if !doc.token_endpoint_auth_methods_supported.is_empty()
        && !doc
            .token_endpoint_auth_methods_supported
            .iter()
            .any(|m| m == "client_secret_basic")
    {
        return Err(Error::Discovery("the issuer does not offer client_secret_basic".into()));
    }

    Ok(Discovery {
        authorization_endpoint: doc.authorization_endpoint,
        token_endpoint: doc.token_endpoint,
        jwks_uri: doc.jwks_uri,
        userinfo_endpoint: doc.userinfo_endpoint,
    })
}

/// Computes the PKCE S256 code challenge for `verifier`.
pub(crate) fn pkce_s256_challenge(verifier: &str) -> String {
    let hash = Sha256::digest(verifier.as_bytes());
    URL_SAFE_NO_PAD.encode(hash)
}

/// Builds the authorization request URL for the OIDC code flow.
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_authorize_url(
    authorization_endpoint: &str,
    client_id: &str,
    redirect_uri: &str,
    state: &str,
    nonce: &str,
    verifier: &str,
    signup: bool,
    silent: bool,
) -> String {
    let mut url = Url::parse(authorization_endpoint).expect("validated authorization_endpoint");
    {
        let mut pairs = url.query_pairs_mut();
        pairs.append_pair("response_type", "code");
        pairs.append_pair("client_id", client_id);
        pairs.append_pair("redirect_uri", redirect_uri);
        pairs.append_pair("scope", "openid email profile");
        pairs.append_pair("state", state);
        pairs.append_pair("nonce", nonce);
        pairs.append_pair("code_challenge", &pkce_s256_challenge(verifier));
        pairs.append_pair("code_challenge_method", "S256");
        if signup {
            pairs.append_pair("screen_hint", "signup");
        }
        if silent {
            pairs.append_pair("prompt", "none");
        }
    }
    url.into()
}

#[derive(Debug, Deserialize)]
struct TokenResponse {
    id_token: Option<String>,
    access_token: Option<String>,
}

pub(crate) struct TokenExchange {
    pub id_token: Option<String>,
    pub access_token: Option<String>,
}

/// Exchanges an authorization code at the token endpoint using strictly
/// `client_secret_basic` (never placing `client_secret` in the request body).
pub(crate) async fn exchange_code(
    http: &reqwest::Client,
    token_endpoint: &str,
    client_id: &str,
    client_secret: &str,
    redirect_uri: &str,
    code: &str,
    verifier: &str,
) -> Result<TokenExchange, String> {
    let form = [
        ("grant_type", "authorization_code"),
        ("code", code),
        ("redirect_uri", redirect_uri),
        ("code_verifier", verifier),
    ];
    let resp = http
        .post(token_endpoint)
        .timeout(TOKEN_EXCHANGE_TIMEOUT)
        .basic_auth(client_id, Some(client_secret))
        .form(&form)
        .send()
        .await
        .map_err(|e| e.to_string())?;
    let status = resp.status();
    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        return Err(format!("token endpoint returned {status}: {body}"));
    }
    let parsed: TokenResponse = resp.json().await.map_err(|e| format!("invalid token JSON: {e}"))?;
    Ok(TokenExchange {
        id_token: parsed.id_token.filter(|s| !s.is_empty()),
        access_token: parsed.access_token.filter(|s| !s.is_empty()),
    })
}

#[derive(Debug, Deserialize)]
struct JwkSet {
    #[serde(default)]
    keys: Vec<Jwk>,
}

#[derive(Debug, Deserialize)]
struct Jwk {
    kty: String,
    #[serde(rename = "use")]
    key_use: Option<String>,
    alg: Option<String>,
    kid: Option<String>,
    n: Option<String>,
    e: Option<String>,
}

struct CachedKey {
    kid: Option<String>,
    decoding: DecodingKey,
}

struct JwksState {
    keys: Vec<CachedKey>,
    last_fetch: Option<Instant>,
}

/// Caching remote JWKS verifier supporting RS256 keys and refresh on unknown `kid`.
pub(crate) struct JwksCache {
    uri: String,
    http: reqwest::Client,
    state: Mutex<JwksState>,
}

impl JwksCache {
    pub(crate) fn new(uri: String, http: reqwest::Client) -> Self {
        Self {
            uri,
            http,
            state: Mutex::new(JwksState {
                keys: Vec::new(),
                last_fetch: None,
            }),
        }
    }

    async fn fetch_keys(&self) -> Result<Vec<CachedKey>, String> {
        let resp = self
            .http
            .get(&self.uri)
            .timeout(TOKEN_EXCHANGE_TIMEOUT)
            .send()
            .await
            .map_err(|e| format!("jwks request failed: {e}"))?;
        if !resp.status().is_success() {
            return Err(format!("jwks returned {}", resp.status()));
        }
        let set: JwkSet = resp.json().await.map_err(|e| format!("invalid jwks JSON: {e}"))?;
        let mut keys = Vec::new();
        for jwk in set.keys {
            if jwk.kty != "RSA" {
                continue;
            }
            if let Some(ref u) = jwk.key_use
                && u != "sig"
            {
                continue;
            }
            if let Some(ref alg) = jwk.alg
                && alg != "RS256"
            {
                continue;
            }
            let (Some(n), Some(e)) = (jwk.n, jwk.e) else {
                continue;
            };
            if let Ok(decoding) = DecodingKey::from_rsa_components(&n, &e) {
                keys.push(CachedKey { kid: jwk.kid, decoding });
            }
        }
        Ok(keys)
    }

    /// Verifies a compact RS256 JWS against the issuer's published JWKS and
    /// returns its decoded header and JSON claims object.
    pub(crate) async fn verify_rs256(&self, raw: &str) -> Result<(Header, Map<String, Value>), String> {
        if raw.split('.').count() != 3 {
            return Err("not a compact JWS".into());
        }
        let header = jsonwebtoken::decode_header(raw).map_err(|_| "not an RS256 JWS".to_string())?;
        if header.alg != Algorithm::RS256 {
            return Err("not an RS256 JWS".into());
        }

        let mut validation = Validation::new(Algorithm::RS256);
        validation.validate_exp = false;
        validation.validate_nbf = false;
        validation.validate_aud = false;
        validation.required_spec_claims.clear();

        let mut state = self.state.lock().await;
        let try_verify = |keys: &[CachedKey]| -> Option<Map<String, Value>> {
            for k in keys {
                if let Some(ref want_kid) = header.kid
                    && k.kid.as_deref() != Some(want_kid.as_str())
                {
                    continue;
                }
                if let Ok(data) = jsonwebtoken::decode::<Map<String, Value>>(raw, &k.decoding, &validation) {
                    return Some(data.claims);
                }
            }
            None
        };

        if !state.keys.is_empty()
            && let Some(claims) = try_verify(&state.keys)
        {
            return Ok((header, claims));
        }

        let should_refresh = match state.last_fetch {
            None => true,
            Some(last) => last.elapsed() >= JWKS_MIN_REFRESH_INTERVAL,
        };

        if should_refresh {
            let fresh = self.fetch_keys().await?;
            state.keys = fresh;
            state.last_fetch = Some(Instant::now());
            if let Some(claims) = try_verify(&state.keys) {
                return Ok((header, claims));
            }
        }

        Err("the signature did not verify".into())
    }
}

pub(crate) struct VerifiedIdToken {
    pub identity: Identity,
    pub sid: String,
}

/// Verifies an OIDC ID token's signature and claims against the expected
/// issuer, client ID, nonce, clock, and verified-email requirement.
pub(crate) async fn verify_id_token(
    jwks: &JwksCache,
    raw: &str,
    expected_issuer: &str,
    expected_client_id: &str,
    expected_nonce: &str,
    now: DateTime<Utc>,
    app_access_claim: Option<&str>,
) -> Result<VerifiedIdToken, String> {
    let (header, claims) = jwks
        .verify_rs256(raw)
        .await
        .map_err(|e| format!("the ID token did not verify: {e}"))?;

    if let Some(ref typ) = header.typ {
        let lower = typ.to_ascii_lowercase();
        if lower == "logout+jwt" || lower == "application/logout+jwt" {
            return Err("the ID token did not verify: logout token rejected".into());
        }
    }

    match claims.get("iss").and_then(Value::as_str) {
        Some(iss) if iss == expected_issuer => {}
        _ => return Err("the ID token did not verify: iss mismatch".into()),
    }

    if !audience_matches(claims.get("aud"), expected_client_id, claims.get("azp")) {
        return Err("the ID token did not verify: aud mismatch".into());
    }

    let Some(exp) = numeric_date(claims.get("exp")) else {
        return Err("the ID token did not verify: missing exp".into());
    };
    if now >= exp {
        return Err("the ID token did not verify: token expired".into());
    }

    let nonce = claims.get("nonce").and_then(Value::as_str).unwrap_or("");
    if !bool::from(nonce.as_bytes().ct_eq(expected_nonce.as_bytes())) {
        return Err("the ID token's nonce is not this sign-in's".into());
    }

    let Some(iat) = numeric_date(claims.get("iat")) else {
        return Err("the ID token's iat is missing or in the future".into());
    };
    if iat > now + chrono::Duration::seconds(60) {
        return Err("the ID token's iat is missing or in the future".into());
    }

    let sub = claims
        .get("sub")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "the ID token has no sub or no email".to_string())?;
    let email = claims
        .get("email")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "the ID token has no sub or no email".to_string())?;

    // email_verified must be the JSON boolean true: not "true", not absent.
    if claims.get("email_verified") != Some(&Value::Bool(true)) {
        return Err("the email is not verified".into());
    }

    let name = claims.get("name").and_then(Value::as_str).unwrap_or("").to_owned();
    let sid = claims.get("sid").and_then(Value::as_str).unwrap_or("").to_owned();
    let apps = match app_access_claim {
        Some(claim_name) => extract_app_access_claim(&claims, claim_name)?,
        None => None,
    };

    Ok(VerifiedIdToken {
        identity: Identity {
            issuer: expected_issuer.to_owned(),
            subject: sub.to_owned(),
            email: email.to_owned(),
            name,
            apps,
        },
        sid,
    })
}

pub(crate) fn extract_app_access_claim(
    claims: &Map<String, Value>,
    claim_name: &str,
) -> Result<Option<Vec<String>>, String> {
    let Some(val) = claims.get(claim_name) else {
        return Ok(None);
    };
    if val.is_null() {
        return Ok(None);
    }
    let Some(arr) = val.as_array() else {
        return Err(format!("the {claim_name:?} claim must be a JSON array of strings"));
    };
    let mut apps = Vec::with_capacity(arr.len());
    for item in arr {
        let Some(s) = item.as_str() else {
            return Err(format!("the {claim_name:?} claim must contain only strings"));
        };
        apps.push(s.to_owned());
    }
    Ok(Some(apps))
}

/// Fetches `app_access_claim` from the issuer's OIDC userinfo endpoint using
/// `Authorization: Bearer <access_token>` and verifies `sub` matches the ID token.
pub(crate) async fn fetch_userinfo_app_access(
    http: &reqwest::Client,
    userinfo_endpoint: &str,
    access_token: &str,
    expected_subject: &str,
    claim_name: &str,
) -> Result<Option<Vec<String>>, String> {
    let resp = http
        .get(userinfo_endpoint)
        .timeout(TOKEN_EXCHANGE_TIMEOUT)
        .bearer_auth(access_token)
        .header(ACCEPT, "application/json")
        .send()
        .await
        .map_err(|e| format!("userinfo request failed: {e}"))?;
    let status = resp.status();
    if !status.is_success() {
        return Err(format!("userinfo endpoint returned {status}"));
    }
    let claims: Map<String, Value> = resp.json().await.map_err(|e| format!("invalid userinfo JSON: {e}"))?;
    match claims.get("sub").and_then(Value::as_str) {
        Some(sub) if sub == expected_subject => {}
        _ => return Err("userinfo subject does not match ID token".into()),
    }
    extract_app_access_claim(&claims, claim_name)
}

pub(crate) fn audience_contains(aud: Option<&Value>, client_id: &str) -> bool {
    match aud {
        Some(Value::String(s)) => s == client_id,
        Some(Value::Array(arr)) => arr.iter().any(|v| v.as_str() == Some(client_id)),
        _ => false,
    }
}

fn audience_matches(aud: Option<&Value>, client_id: &str, azp: Option<&Value>) -> bool {
    match aud {
        Some(Value::String(s)) => s == client_id,
        Some(Value::Array(arr)) => {
            if !arr.iter().any(|v| v.as_str() == Some(client_id)) {
                return false;
            }
            if arr.len() > 1
                && let Some(azp_val) = azp
            {
                return azp_val.as_str() == Some(client_id);
            }
            true
        }
        _ => false,
    }
}

pub(crate) fn numeric_date(val: Option<&Value>) -> Option<DateTime<Utc>> {
    let v = val?;
    let secs = if let Some(i) = v.as_i64() {
        if i <= 0 {
            return None;
        }
        i
    } else {
        let f = v.as_f64()?;
        if !f.is_finite() || f <= 0.0 || f > i64::MAX as f64 {
            return None;
        }
        f as i64
    };
    DateTime::<Utc>::from_timestamp(secs, 0)
}
