use std::collections::HashMap;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::State;
use axum::http::header::{CONTENT_TYPE, COOKIE, HeaderName, HeaderValue, LOCATION, ORIGIN, SET_COOKIE};
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use chrono::SecondsFormat;
use serde_json::json;
use subtle::ConstantTimeEq;

use crate::oidc;
use crate::{
    Auth, BACKCHANNEL_LOGOUT_PATH, CALLBACK_PATH, CHECK_COOKIE_TTL_SECS, Identity, LOGIN_PATH, LOGOUT_PATH,
    MAX_PENDING, MAX_PENDING_PER_BROWSER, SESSION_PATH, SIGNUP_PATH, Session, Transaction, ValidEntry, digest,
    no_store, random_token, safe_return, sanitize, session_id, sweep_locked, write_json,
};

static SEC_FETCH_SITE: HeaderName = HeaderName::from_static("sec-fetch-site");

impl Auth {
    /// Returns an axum [`Router`] mounting the six redirect-mode auth routes:
    /// `/auth/login`, `/auth/signup`, `/auth/callback`, `/api/auth/session`,
    /// `/api/auth/logout`, and `/auth/backchannel-logout`.
    pub fn router(&self) -> Router {
        Router::new()
            .route(LOGIN_PATH, any(login_route))
            .route(SIGNUP_PATH, any(signup_route))
            .route(CALLBACK_PATH, any(callback_route))
            .route(SESSION_PATH, any(session_route))
            .route(LOGOUT_PATH, any(logout_route))
            .route(BACKCHANNEL_LOGOUT_PATH, any(backchannel_logout_route))
            .with_state(self.clone())
    }

    /// Reports whether an unsafe request comes from this app's own pages.
    ///
    /// Requires an `Origin` header matching `public_origin` exactly, and
    /// refuses any non-empty `Sec-Fetch-Site` other than `"same-origin"`.
    pub fn same_origin(&self, headers: &HeaderMap) -> bool {
        let mut origins = headers.get_all(ORIGIN).iter();
        let Some(first) = origins.next() else {
            return false;
        };
        if origins.next().is_some() {
            return false;
        }
        let Ok(origin) = first.to_str() else {
            return false;
        };
        if origin.is_empty() || origin != self.inner.public_origin {
            return false;
        }
        for site in headers.get_all(&SEC_FETCH_SITE) {
            let Ok(s) = site.to_str() else {
                return false;
            };
            if !s.is_empty() && s != "same-origin" {
                return false;
            }
        }
        true
    }

    /// Returns the request's live session, if any. Store errors are logged and
    /// treated as signed out.
    pub async fn current(&self, headers: &HeaderMap) -> Option<Session> {
        let raw = cookie_value(headers, &self.session_cookie())?;
        if raw.is_empty() {
            return None;
        }
        let id = session_id(&raw);
        let session = match self.inner.sessions.get(&id).await {
            Ok(s) => s?,
            Err(err) => {
                self.log(&format!("webauth: session lookup failed: {err}"));
                return None;
            }
        };
        if self.now() >= session.expires {
            return None;
        }
        Some(session)
    }

    /// Reports whether `id` is still a live session (not logged out, not
    /// replaced, not expired). Positive lookups are cached for `valid_cache`
    /// (default 5 seconds).
    pub async fn valid(&self, id: &str) -> bool {
        if id.is_empty() {
            return false;
        }
        let now = self.now();
        let valid_gen = {
            let mut st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            if !self.inner.valid_ttl.is_zero()
                && let Some(entry) = st.valid_cache.get(id)
            {
                if now < entry.valid_until && now < entry.session_exp {
                    return true;
                }
                st.valid_cache.remove(id);
            }
            st.valid_gen
        };

        let fetched = tokio::time::timeout(Duration::from_secs(5), self.inner.sessions.get(id)).await;
        let session = match fetched {
            Ok(Ok(Some(s))) => s,
            Ok(Ok(None)) => return false,
            Ok(Err(err)) => {
                self.log(&format!("webauth: session lookup failed: {err}"));
                return false;
            }
            Err(_) => {
                self.log("webauth: session lookup failed: timed out");
                return false;
            }
        };
        if now >= session.expires {
            return false;
        }

        if !self.inner.valid_ttl.is_zero() {
            let mut until = now + chrono::Duration::from_std(self.inner.valid_ttl).unwrap_or_default();
            if session.expires < until {
                until = session.expires;
            }
            let mut st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            if st.valid_gen == valid_gen {
                st.valid_cache.insert(
                    id.to_owned(),
                    ValidEntry {
                        valid_until: until,
                        session_exp: session.expires,
                    },
                );
            }
        }
        true
    }

    /// Handles `GET /auth/login`.
    pub async fn handle_login(&self, method: &Method, uri: &Uri, headers: &HeaderMap) -> Response {
        if method != Method::GET {
            return method_not_allowed();
        }
        let ret = return_param(uri);
        self.begin_login(headers, &ret, "", false)
    }

    /// Handles `GET /auth/signup` (`screen_hint=signup`).
    pub async fn handle_signup(&self, method: &Method, uri: &Uri, headers: &HeaderMap) -> Response {
        if method != Method::GET {
            return method_not_allowed();
        }
        let ret = return_param(uri);
        self.begin_login(headers, &ret, "", true)
    }

    /// Starts an OIDC redirect sign-in, keeping `return_path` (sanitized) and
    /// `intent` server-side under a fresh one-time state bound to this browser.
    pub fn begin_login(&self, headers: &HeaderMap, return_path: &str, intent: &str, signup: bool) -> Response {
        self.begin_login_inner(headers, return_path, intent, signup, false)
            .expect("non-silent begin_login always produces a response")
    }

    /// Silently asks the issuer (`prompt=none`) whether this browser already
    /// has a suite session, once per 600 seconds.
    ///
    /// Returns `Some(redirect)` when the caller should return that redirect;
    /// returns `None` without side effects when `quick_check` is off, `method`
    /// is not `GET`, the browser is already signed in, the `_checked` cookie
    /// is present, or too many sign-ins are in progress.
    pub async fn quick_check(&self, method: &Method, headers: &HeaderMap, return_path: &str) -> Option<Response> {
        if !self.inner.quick_check || method != Method::GET {
            return None;
        }
        if cookie_value(headers, &self.check_cookie()).is_some_and(|v| !v.is_empty()) {
            return None;
        }
        if self.current(headers).await.is_some() {
            return None;
        }
        self.begin_login_inner(headers, return_path, "", false, true)
    }

    fn begin_login_inner(
        &self,
        headers: &HeaderMap,
        return_path: &str,
        intent: &str,
        signup: bool,
        silent: bool,
    ) -> Option<Response> {
        let browser = match cookie_value(headers, &self.browser_cookie()) {
            Some(v) if v.len() == 43 => v,
            _ => random_token(32),
        };
        let now = self.now();
        let verifier = random_token(32);
        let nonce = random_token(32);
        let state = random_token(32);
        let browser_digest = digest(&browser);
        let tx_ttl =
            chrono::Duration::from_std(self.inner.transaction_ttl).unwrap_or_else(|_| chrono::Duration::minutes(10));
        let tx = Transaction {
            browser: browser_digest,
            verifier: verifier.clone(),
            nonce: nonce.clone(),
            return_path: safe_return(return_path),
            intent: intent.to_owned(),
            silent,
            expires: now + tx_ttl,
        };

        {
            let mut st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            sweep_locked(&mut st, now);
            let mine = st.pending.values().filter(|p| p.browser == browser_digest).count();
            if mine >= MAX_PENDING_PER_BROWSER || st.pending.len() >= MAX_PENDING {
                if silent {
                    return None;
                }
                let mut resp = (StatusCode::TOO_MANY_REQUESTS, "too many sign-ins in progress").into_response();
                no_store(resp.headers_mut());
                return Some(resp);
            }
            st.pending.insert(state.clone(), tx);
        }

        let authorize_url = oidc::build_authorize_url(
            &self.inner.discovery.authorization_endpoint,
            &self.inner.client_id,
            &self.callback(),
            &state,
            &nonce,
            &verifier,
            signup,
            silent,
        );

        let mut resp = redirect_see_other(&authorize_url);
        if silent {
            self.append_cookie(resp.headers_mut(), &self.check_cookie(), "1", CHECK_COOKIE_TTL_SECS);
        }
        self.append_cookie(
            resp.headers_mut(),
            &self.browser_cookie(),
            &browser,
            self.inner.transaction_ttl.as_secs() as i64,
        );
        Some(resp)
    }

    /// Handles `GET /auth/callback`.
    pub async fn handle_callback(&self, method: &Method, uri: &Uri, headers: &HeaderMap) -> Response {
        if method != Method::GET {
            return method_not_allowed();
        }
        let q = parse_query(uri);
        let state = match single_param(&q, "state") {
            Some(s) if !s.is_empty() => s,
            _ => return self.fail("no state"),
        };

        let now = self.now();
        let browser_cookie = cookie_value(headers, &self.browser_cookie());
        let claimed = {
            let mut st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            match st.pending.get(state) {
                None => Err("unknown or used state"),
                Some(t) => match browser_cookie.as_deref() {
                    None => Err("no browser binding"),
                    Some("") => Err("the state belongs to another browser"),
                    Some(val) => {
                        let b = digest(val);
                        if bool::from(b.ct_eq(&t.browser)) {
                            Ok(st.pending.remove(state).expect("just checked"))
                        } else {
                            Err("the state belongs to another browser")
                        }
                    }
                },
            }
        };

        let t = match claimed {
            Ok(t) => t,
            Err(why) => return self.fail(why),
        };

        let fail = |why: &str| -> Response {
            if t.silent {
                self.fail_check(&t.return_path, why)
            } else {
                self.fail(why)
            }
        };

        if now >= t.expires {
            return fail("the sign-in took too long");
        }
        match single_param(&q, "iss") {
            Some(iss) if iss == self.inner.issuer => {}
            _ => return fail("the callback's iss is missing or is not the issuer"),
        }
        if let Some(err) = first_param(&q, "error")
            && !err.is_empty()
        {
            return fail(&format!("the issuer answered {}", sanitize(err)));
        }
        let code = match single_param(&q, "code") {
            Some(c) if !c.is_empty() => c,
            _ => return fail("no code"),
        };

        let exchange = match oidc::exchange_code(
            &self.inner.http,
            &self.inner.discovery.token_endpoint,
            &self.inner.client_id,
            &self.inner.client_secret,
            &self.callback(),
            code,
            &t.verifier,
        )
        .await
        {
            Ok(ex) => ex,
            Err(err) => return fail(&format!("the code exchange failed: {}", sanitize(&err))),
        };
        let Some(raw_id_token) = exchange.id_token else {
            return fail("no ID token");
        };

        let Some(ref jwks) = self.inner.jwks else {
            return fail("the ID token did not verify: no jwks_uri");
        };
        let mut verified = match oidc::verify_id_token(
            jwks,
            &raw_id_token,
            &self.inner.issuer,
            &self.inner.client_id,
            &t.nonce,
            now,
            self.inner.app_access_claim.as_deref(),
        )
        .await
        {
            Ok(v) => v,
            Err(why) => return fail(&sanitize(&why)),
        };

        if let Some(ref claim_name) = self.inner.app_access_claim
            && verified.identity.apps.is_none()
            && !self.inner.discovery.userinfo_endpoint.is_empty()
            && let Some(ref access_token) = exchange.access_token
        {
            match oidc::fetch_userinfo_app_access(
                &self.inner.http,
                &self.inner.discovery.userinfo_endpoint,
                access_token,
                &verified.identity.subject,
                claim_name,
            )
            .await
            {
                Ok(apps) => verified.identity.apps = apps,
                Err(why) => return fail(&sanitize(&why)),
            }
        }

        if let Some(ref hook) = self.inner.hooks.before_sign_in
            && let Err(mut resp) = hook(verified.identity.clone(), t.intent.clone(), t.return_path.clone()).await
        {
            if t.silent {
                return self.fail_check(&t.return_path, "sign-in refused by application");
            }
            no_store(resp.headers_mut());
            return resp;
        }

        let (session, session_cookie_val) = match self.start_session(headers, verified.identity, verified.sid).await {
            Ok(pair) => pair,
            Err(()) => return fail("could not save session"),
        };

        let next = if let Some(ref hook) = self.inner.hooks.after_sign_in {
            safe_return(&hook(session, t.intent, t.return_path).await)
        } else {
            t.return_path
        };

        let mut resp = redirect_see_other(&next);
        self.append_cookie(
            resp.headers_mut(),
            &self.session_cookie(),
            &session_cookie_val,
            self.inner.session_ttl.as_secs() as i64,
        );
        resp
    }

    /// Handles `GET /api/auth/session`.
    pub async fn handle_session(&self, method: &Method, headers: &HeaderMap) -> Response {
        if method != Method::GET {
            return method_not_allowed();
        }
        let Some(s) = self.current(headers).await else {
            return write_json(
                StatusCode::OK,
                &json!({
                    "signedIn": false,
                    "login": LOGIN_PATH,
                    "signup": SIGNUP_PATH,
                }),
            );
        };
        write_json(
            StatusCode::OK,
            &json!({
                "signedIn": true,
                "user": {
                    "name": s.identity.name,
                    "email": s.identity.email,
                },
                "expiresAt": s.expires.to_rfc3339_opts(SecondsFormat::Secs, true),
            }),
        )
    }

    /// Handles `POST /api/auth/logout`.
    pub async fn handle_logout(&self, method: &Method, headers: &HeaderMap) -> Response {
        if method != Method::POST {
            return method_not_allowed();
        }
        if !self.same_origin(headers) {
            return write_json(StatusCode::FORBIDDEN, &json!({ "error": "Forbidden_Origin" }));
        }

        let mut ended = None;
        if let Some(raw) = cookie_value(headers, &self.session_cookie())
            && !raw.is_empty()
        {
            let id = session_id(&raw);
            self.invalidate_valid(&id);
            match self.inner.sessions.delete(&id).await {
                Ok(deleted) => ended = deleted,
                Err(err) => self.log(&format!("webauth: session delete failed: {err}")),
            }
        }

        if let Some(s) = ended {
            self.run_session_ended(s).await;
        }

        let mut resp = if self.inner.suite_sign_out {
            let next = self.suite_sign_out_url();
            let mt = media_type(headers);
            if mt.eq_ignore_ascii_case("application/x-www-form-urlencoded")
                || mt.eq_ignore_ascii_case("multipart/form-data")
            {
                redirect_see_other(&next)
            } else {
                write_json(StatusCode::OK, &json!({ "signOut": next }))
            }
        } else {
            let mut r = StatusCode::NO_CONTENT.into_response();
            no_store(r.headers_mut());
            if self.inner.quick_check {
                self.append_cookie(r.headers_mut(), &self.check_cookie(), "1", CHECK_COOKIE_TTL_SECS);
            }
            r
        };

        self.append_cookie(resp.headers_mut(), &self.session_cookie(), "", -1);
        resp
    }

    async fn start_session(
        &self,
        headers: &HeaderMap,
        identity: Identity,
        sid: String,
    ) -> Result<(Session, String), ()> {
        let token = random_token(32);
        let now = self.now();
        let ttl = chrono::Duration::from_std(self.inner.session_ttl).unwrap_or_else(|_| chrono::Duration::hours(12));
        let session = Session {
            id: session_id(&token),
            identity,
            sid,
            created: now,
            expires: now + ttl,
        };

        let mut old = None;
        if let Some(raw) = cookie_value(headers, &self.session_cookie())
            && !raw.is_empty()
        {
            let old_id = session_id(&raw);
            self.invalidate_valid(&old_id);
            match self.inner.sessions.delete(&old_id).await {
                Ok(deleted) => old = deleted,
                Err(err) => self.log(&format!("webauth: session delete failed: {err}")),
            }
        }

        if let Err(err) = self.inner.sessions.put(&session).await {
            self.log(&format!("webauth: session save failed: {err}"));
            if let Some(old_session) = old {
                self.run_session_ended(old_session).await;
            }
            return Err(());
        }

        if let Some(old_session) = old {
            self.run_session_ended(old_session).await;
        }
        Ok((session, token))
    }

    fn fail(&self, why: &str) -> Response {
        self.log(&format!("webauth: sign-in failed: {why}"));
        redirect_see_other(&self.inner.failed_path)
    }

    fn fail_check(&self, return_path: &str, why: &str) -> Response {
        if why != "the issuer answered login_required" {
            self.log(&format!("webauth: quick check failed: {why}"));
        }
        redirect_see_other(&safe_return(return_path))
    }

    fn append_cookie(&self, headers: &mut HeaderMap, name: &str, value: &str, max_age: i64) {
        let age = if max_age < 0 { 0 } else { max_age };
        let mut s = format!("{name}={value}; Path=/; Max-Age={age}; HttpOnly; SameSite=Lax");
        if self.inner.production {
            s.push_str("; Secure");
        }
        if let Ok(hv) = HeaderValue::from_str(&s) {
            headers.append(SET_COOKIE, hv);
        }
    }
}

async fn login_route(State(auth): State<Auth>, method: Method, uri: Uri, headers: HeaderMap) -> Response {
    auth.handle_login(&method, &uri, &headers).await
}

async fn signup_route(State(auth): State<Auth>, method: Method, uri: Uri, headers: HeaderMap) -> Response {
    auth.handle_signup(&method, &uri, &headers).await
}

async fn callback_route(State(auth): State<Auth>, method: Method, uri: Uri, headers: HeaderMap) -> Response {
    auth.handle_callback(&method, &uri, &headers).await
}

async fn session_route(State(auth): State<Auth>, method: Method, headers: HeaderMap) -> Response {
    auth.handle_session(&method, &headers).await
}

async fn logout_route(State(auth): State<Auth>, method: Method, headers: HeaderMap) -> Response {
    auth.handle_logout(&method, &headers).await
}

async fn backchannel_logout_route(
    State(auth): State<Auth>,
    method: Method,
    headers: HeaderMap,
    body: Body,
) -> Response {
    auth.handle_backchannel_logout(&method, &headers, body).await
}

fn redirect_see_other(location: &str) -> Response {
    let mut resp = StatusCode::SEE_OTHER.into_response();
    no_store(resp.headers_mut());
    if let Ok(hv) = HeaderValue::from_str(location) {
        resp.headers_mut().insert(LOCATION, hv);
    }
    resp
}

fn method_not_allowed() -> Response {
    let mut resp = (StatusCode::METHOD_NOT_ALLOWED, "method not allowed").into_response();
    no_store(resp.headers_mut());
    resp
}

fn parse_query(uri: &Uri) -> HashMap<String, Vec<String>> {
    let mut map: HashMap<String, Vec<String>> = HashMap::new();
    if let Some(q) = uri.query() {
        for (k, v) in url::form_urlencoded::parse(q.as_bytes()) {
            map.entry(k.into_owned()).or_default().push(v.into_owned());
        }
    }
    map
}

fn first_param<'a>(map: &'a HashMap<String, Vec<String>>, key: &str) -> Option<&'a str> {
    map.get(key)?.first().map(String::as_str)
}

fn single_param<'a>(map: &'a HashMap<String, Vec<String>>, key: &str) -> Option<&'a str> {
    let vals = map.get(key)?;
    if vals.len() == 1 { Some(vals[0].as_str()) } else { None }
}

fn return_param(uri: &Uri) -> String {
    let q = parse_query(uri);
    if let Some(s) = first_param(&q, "return")
        && !s.is_empty()
    {
        return safe_return(s);
    }
    if let Some(s) = first_param(&q, "return_to") {
        return safe_return(s);
    }
    "/".to_owned()
}

fn media_type(headers: &HeaderMap) -> &str {
    headers
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.split(';').next().unwrap_or("").trim())
        .unwrap_or("")
}

pub(crate) fn cookie_value(headers: &HeaderMap, name: &str) -> Option<String> {
    for hv in headers.get_all(COOKIE) {
        let Ok(raw) = hv.to_str() else {
            continue;
        };
        for pair in raw.split(';') {
            let pair = pair.trim();
            if let Some((k, v)) = pair.split_once('=')
                && k.trim() == name
            {
                return Some(v.trim().to_owned());
            }
        }
    }
    None
}
