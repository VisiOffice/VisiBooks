use std::collections::HashMap;

use axum::body::Body;
use axum::http::header::{ALLOW, HeaderValue};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, Duration, Utc};
use serde_json::Value;
use url::Url;

use crate::oidc::{audience_contains, numeric_date};
use crate::{Auth, Error, no_store};

const BACKCHANNEL_LOGOUT_EVENT: &str = "http://schemas.openid.net/event/backchannel-logout";
const LOGOUT_TOKEN_SKEW_SECS: i64 = 30;
const LOGOUT_TOKEN_MAX_AGE_SECS: i64 = 10 * 60;
const MAX_SEEN_JTIS: usize = 10_000;
const MAX_LOGOUT_BODY: usize = 64 * 1024;

struct LogoutClaims {
    issuer: String,
    subject: String,
    sid: String,
    jti: String,
    exp: DateTime<Utc>,
}

enum JtiResult {
    New,
    Seen,
    Full,
}

impl Auth {
    /// Returns the issuer page that ends the shared suite sign-in and returns
    /// the browser to this app's start page (`public_origin + "/"`).
    pub fn suite_sign_out_url(&self) -> String {
        let base = format!("{}/oidc/signout", self.inner.issuer.trim_end_matches('/'));
        let mut url = Url::parse(&base).expect("validated issuer URL");
        url.query_pairs_mut()
            .append_pair("client_id", &self.inner.client_id)
            .append_pair("return_to", &format!("{}/", self.inner.public_origin));
        url.into()
    }

    /// Handles `POST /auth/backchannel-logout` (OpenID Connect Back-Channel
    /// Logout 1.0).
    ///
    /// The `logout_token` is the credential, so no cookie or CSRF check applies.
    /// Returns 200 on success, 400 for an invalid or replayed token, 501 when
    /// back-channel logout is unavailable, 503 when the replay cache is full,
    /// and 500 on a store failure so the issuer retries.
    pub async fn handle_backchannel_logout(&self, method: &Method, _headers: &HeaderMap, body: Body) -> Response {
        if method != Method::POST {
            let mut resp = (StatusCode::METHOD_NOT_ALLOWED, "method not allowed").into_response();
            no_store(resp.headers_mut());
            resp.headers_mut().insert(ALLOW, HeaderValue::from_static("POST"));
            return resp;
        }
        if !self.inner.sessions.supports_end_sessions() || self.inner.jwks.is_none() {
            self.log(
                "webauth: back-channel logout is not available: the session store cannot end sessions by sign-in, or discovery gave no jwks_uri",
            );
            let mut resp = (StatusCode::NOT_IMPLEMENTED, "back-channel logout is not available").into_response();
            no_store(resp.headers_mut());
            return resp;
        }
        let bytes = match axum::body::to_bytes(body, MAX_LOGOUT_BODY).await {
            Ok(b) => b,
            Err(_) => return self.refuse_logout("the form is unreadable"),
        };
        let mut params: HashMap<String, Vec<String>> = HashMap::new();
        for (k, v) in url::form_urlencoded::parse(&bytes) {
            params.entry(k.into_owned()).or_default().push(v.into_owned());
        }
        let raw = match params.get("logout_token") {
            Some(vals) if vals.len() == 1 && !vals[0].is_empty() => vals[0].as_str(),
            _ => return self.refuse_logout("logout_token is missing or repeated"),
        };

        let claims = match self.verify_logout_token(raw).await {
            Ok(c) => c,
            Err(why) => return self.refuse_logout(&why),
        };

        let now = self.now();
        match self.claim_jti(&claims.jti, claims.exp, now) {
            JtiResult::Seen => return self.refuse_logout("the jti was already used"),
            JtiResult::Full => {
                self.log("webauth: back-channel logout: replay cache full");
                let mut resp = (StatusCode::SERVICE_UNAVAILABLE, "busy").into_response();
                no_store(resp.headers_mut());
                return resp;
            }
            JtiResult::New => {}
        }

        let ended = match self
            .inner
            .sessions
            .end_sessions(&claims.issuer, &claims.subject, &claims.sid)
            .await
        {
            Ok(sessions) => sessions,
            Err(err) => {
                // Release JTI so the issuer can retry the same token.
                self.release_jti(&claims.jti);
                self.log(&format!("webauth: back-channel logout: ending sessions failed: {err}"));
                let mut resp = (StatusCode::INTERNAL_SERVER_ERROR, "could not end sessions").into_response();
                no_store(resp.headers_mut());
                return resp;
            }
        };

        for s in ended {
            self.invalidate_valid(&s.id);
            self.run_session_ended(s).await;
        }

        let mut resp = StatusCode::OK.into_response();
        no_store(resp.headers_mut());
        resp
    }

    /// Ends this app's sessions from one issuer sign-in (`sid`), or all of
    /// `subject`'s sessions when `sid` is empty, invoking `Hooks::on_session_ended`
    /// for each removed session.
    pub async fn end_sessions_for(&self, subject: &str, sid: &str) -> Result<usize, Error> {
        if !self.inner.sessions.supports_end_sessions() {
            return Err(Error::NoSessionEnder);
        }
        if subject.is_empty() && sid.is_empty() {
            return Err(Error::InvalidArgument("subject or sid is required".into()));
        }
        let ended = self
            .inner
            .sessions
            .end_sessions(&self.inner.issuer, subject, sid)
            .await?;
        let count = ended.len();
        for s in ended {
            self.invalidate_valid(&s.id);
            self.run_session_ended(s).await;
        }
        Ok(count)
    }

    fn refuse_logout(&self, why: &str) -> Response {
        self.log(&format!("webauth: back-channel logout refused: {why}"));
        let mut resp = (StatusCode::BAD_REQUEST, "invalid logout token").into_response();
        no_store(resp.headers_mut());
        resp
    }

    async fn verify_logout_token(&self, raw: &str) -> Result<LogoutClaims, String> {
        let jwks = self
            .inner
            .jwks
            .as_ref()
            .ok_or_else(|| "no jwks_uri configured".to_string())?;
        let (header, claims) = jwks.verify_rs256(raw).await?;

        let typ = header.typ.as_deref().unwrap_or("").to_ascii_lowercase();
        if typ != "logout+jwt" && typ != "application/logout+jwt" {
            return Err("the header typ is not logout+jwt".into());
        }

        let iss = claims.get("iss").and_then(Value::as_str).unwrap_or("");
        if iss != self.inner.issuer {
            return Err("iss is not the issuer".into());
        }

        if !audience_contains(claims.get("aud"), &self.inner.client_id) {
            return Err("aud does not name this client".into());
        }

        let now = self.now();
        let skew = Duration::seconds(LOGOUT_TOKEN_SKEW_SECS);
        let max_age = Duration::seconds(LOGOUT_TOKEN_MAX_AGE_SECS);

        let Some(iat) = numeric_date(claims.get("iat")) else {
            return Err("iat is missing, in the future or too old".into());
        };
        if iat > now + skew || iat < now - max_age {
            return Err("iat is missing, in the future or too old".into());
        }

        let Some(exp) = numeric_date(claims.get("exp")) else {
            return Err("exp is missing or passed".into());
        };
        if now >= exp + skew {
            return Err("exp is missing or passed".into());
        }

        let jti = claims
            .get("jti")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "jti is missing".to_string())?;

        if claims.contains_key("nonce") {
            return Err("a logout token must not carry a nonce".into());
        }

        let events = claims
            .get("events")
            .and_then(Value::as_object)
            .ok_or_else(|| "events has no back-channel logout member".to_string())?;
        let Some(ev) = events.get(BACKCHANNEL_LOGOUT_EVENT) else {
            return Err("events has no back-channel logout member".into());
        };
        if !ev.is_object() {
            return Err("the back-channel logout event is not a JSON object".into());
        }

        let subject = match claims.get("sub") {
            None => "",
            Some(Value::String(s)) => s.as_str(),
            Some(_) => return Err("sub is not a string".into()),
        };
        let sid = match claims.get("sid") {
            None => "",
            Some(Value::String(s)) => s.as_str(),
            Some(_) => return Err("sid is not a string".into()),
        };
        if subject.is_empty() && sid.is_empty() {
            return Err("neither sub nor sid is present".into());
        }

        Ok(LogoutClaims {
            issuer: iss.to_owned(),
            subject: subject.to_owned(),
            sid: sid.to_owned(),
            jti: jti.to_owned(),
            exp,
        })
    }

    fn claim_jti(&self, jti: &str, exp: DateTime<Utc>, now: DateTime<Utc>) -> JtiResult {
        let mut until = exp + Duration::seconds(LOGOUT_TOKEN_SKEW_SECS);
        let min = now + Duration::seconds(LOGOUT_TOKEN_MAX_AGE_SECS);
        if until < min {
            until = min;
        }
        let mut guard = self.inner.jtis.lock().unwrap_or_else(|e| e.into_inner());
        guard.retain(|_, t| now < *t);
        if guard.contains_key(jti) {
            return JtiResult::Seen;
        }
        if guard.len() >= MAX_SEEN_JTIS {
            return JtiResult::Full;
        }
        guard.insert(jti.to_owned(), until);
        JtiResult::New
    }

    fn release_jti(&self, jti: &str) {
        let mut guard = self.inner.jtis.lock().unwrap_or_else(|e| e.into_inner());
        guard.remove(jti);
    }
}
