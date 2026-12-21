//! Suite organisations HTTP client (`GET /api/apps/organisations`,
//! `GET /api/apps/organisations/{id}/members`,
//! `POST /api/apps/organisation-invitations`,
//! `POST /api/apps/organisation-seats`).
//!
//! Authenticates as a trusted suite app using HTTP Basic (`client_id` and
//! `client_secret`, where the secret is read from an environment variable and
//! never logged). Caches active `(subject, organisation_id)` memberships for
//! 5 minutes against the server's injected clock so tests can advance time.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use chrono::{DateTime, Utc};
use reqwest::StatusCode;
use reqwest::header::ACCEPT;
use serde::{Deserialize, Serialize};
use uuid::Uuid;
use visibooks_domain::organisation::{OrgMember, OrgMembership, OrgRole};

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(5);
const DEFAULT_CACHE_TTL_SECS: i64 = 300;
const MAX_CACHE_ENTRIES: usize = 4096;
const MEMBERS_PAGE_LIMIT: usize = 200;
const MAX_MEMBER_PAGES: usize = 1000;
/// `GET /api/apps/organisations` answers at most this many organisations per
/// person; a full page means the list may be truncated.
pub const ORGANISATIONS_LIST_CAP: usize = 20;

#[derive(Debug, thiserror::Error)]
pub enum OrganisationsError {
    #[error("invalid organisations configuration: {0}")]
    Config(String),
    #[error("organisations service request failed: {0}")]
    Transport(String),
    #[error("organisations service returned unexpected status {status}")]
    UnexpectedStatus { status: u16, error: Option<String> },
    #[error("invalid organisations response: {0}")]
    InvalidResponse(String),
}

#[derive(Debug, Clone)]
struct CacheEntry {
    membership: OrgMembership,
    fetched_at: DateTime<Utc>,
    expires_at: DateTime<Utc>,
}

/// Client for the Visi suite trusted-app organisations API.
#[derive(Clone)]
pub struct OrganisationsClient {
    base_url: String,
    client_id: String,
    client_secret: String,
    http: reqwest::Client,
    cache_ttl: chrono::Duration,
    cache: Arc<RwLock<HashMap<(String, Uuid), CacheEntry>>>,
}

impl fmt::Debug for OrganisationsClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OrganisationsClient")
            .field("base_url", &self.base_url)
            .field("client_id", &self.client_id)
            .field("client_secret", &"[redacted]")
            .field("cache_ttl_secs", &self.cache_ttl.num_seconds())
            .finish()
    }
}

#[derive(Deserialize)]
struct OrganisationsResponse {
    organisations: Vec<RawOrgMembership>,
}

#[derive(Deserialize)]
struct RawOrgMembership {
    organisation_id: Uuid,
    #[serde(default)]
    name: String,
    role: String,
    app_enabled: bool,
}

#[derive(Deserialize)]
struct ErrorBody {
    #[serde(default)]
    error: Option<String>,
}

#[derive(Deserialize)]
struct MembersPageResponse {
    members: Vec<RawOrgMember>,
    #[serde(default)]
    next_cursor: Option<String>,
}

#[derive(Deserialize)]
struct RawOrgMember {
    sub: String,
    #[serde(default)]
    name: String,
    email: String,
    role: String,
    #[serde(default)]
    joined_at: Option<DateTime<Utc>>,
}

/// Result of listing an organisation's members via
/// `GET /api/apps/organisations/{organisation_id}/members`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ListMembersResult {
    Members(Vec<OrgMember>),
    AppNotEnabled,
    NotFound,
}

#[derive(Serialize)]
struct OrgInvitationRequest<'a> {
    organisation_id: Uuid,
    inviter_sub: &'a str,
    email: &'a str,
    role: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    open_url: Option<&'a str>,
}

#[derive(Deserialize)]
struct RawOrgInvitationResponse {
    status: String,
    #[serde(default)]
    sub: Option<String>,
    #[serde(default)]
    invitation_id: Option<Uuid>,
    #[serde(default)]
    role: Option<String>,
    #[serde(default)]
    expires_at: Option<DateTime<Utc>>,
    #[serde(default)]
    email_sent: Option<bool>,
}

/// Outcome of `POST /api/apps/organisation-invitations`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OrgInvitationOutcome {
    AlreadyMember {
        sub: String,
    },
    Invited {
        invitation_id: Uuid,
        role: String,
        expires_at: Option<DateTime<Utc>>,
        email_sent: bool,
    },
    Refused {
        status: u16,
        error: Option<String>,
    },
}

#[derive(Serialize)]
struct AddSeatRequest<'a> {
    organisation_id: Uuid,
    sub: &'a str,
}

#[derive(Deserialize)]
struct RawAddSeatResponse {
    added: bool,
    seat_count: i64,
    seats_used: i64,
    #[serde(default)]
    max_seats: Option<i64>,
}

/// Outcome of `POST /api/apps/organisation-seats`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AddSeatOutcome {
    Added {
        seat_count: i64,
        seats_used: i64,
        max_seats: Option<i64>,
    },
    AlreadyCovered {
        seat_count: i64,
        seats_used: i64,
        max_seats: Option<i64>,
    },
    Refused {
        status: u16,
        error: Option<String>,
    },
}

impl OrganisationsClient {
    /// Builds a client targeting `base_url` (`http://` or `https://`), calling
    /// `{base_url}/api/apps/organisations` with HTTP Basic `(client_id, client_secret)`.
    pub fn new(
        base_url: impl Into<String>,
        client_id: impl Into<String>,
        client_secret: impl Into<String>,
    ) -> Result<Self, OrganisationsError> {
        let raw_url = base_url.into();
        let trimmed = raw_url.trim().trim_end_matches('/').to_owned();
        let parsed =
            reqwest::Url::parse(&trimmed).map_err(|e| OrganisationsError::Config(format!("invalid url: {e}")))?;
        if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
            return Err(OrganisationsError::Config(
                "organisations url must use http or https with a host".into(),
            ));
        }
        let client_id = client_id.into();
        if client_id.trim().is_empty() {
            return Err(OrganisationsError::Config("client_id must not be empty".into()));
        }
        let client_secret = client_secret.into();
        if client_secret.is_empty() {
            return Err(OrganisationsError::Config("client_secret must not be empty".into()));
        }
        let http = reqwest::Client::builder()
            .timeout(DEFAULT_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| OrganisationsError::Config(format!("failed to build HTTP client: {e}")))?;
        Ok(Self {
            base_url: trimmed,
            client_id,
            client_secret,
            http,
            cache_ttl: chrono::Duration::seconds(DEFAULT_CACHE_TTL_SECS),
            cache: Arc::new(RwLock::new(HashMap::new())),
        })
    }

    /// Overrides the membership cache TTL (defaults to 5 minutes).
    pub fn with_cache_ttl(mut self, ttl: chrono::Duration) -> Self {
        self.cache_ttl = ttl;
        self
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// Returns the person's active membership in `organisation_id` if they are
    /// a member **and** the organisation has `app_enabled: true`.
    ///
    /// Caches positive (`app_enabled: true`) memberships per `(subject, organisation_id)`
    /// for 5 minutes. Treats `403 not_a_member`, `404 not_found`, and
    /// `app_enabled: false` as `Ok(None)` (no access). Fails closed on transport
    /// errors, `401`, `5xx`, or malformed responses.
    pub async fn membership(
        &self,
        subject: &str,
        organisation_id: Uuid,
        now: DateTime<Utc>,
    ) -> Result<Option<OrgMembership>, OrganisationsError> {
        let key = (subject.to_owned(), organisation_id);
        {
            let guard = self.cache.read().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = guard.get(&key)
                && now >= entry.fetched_at
                && now < entry.expires_at
            {
                return Ok(Some(entry.membership.clone()));
            }
        }

        let url = format!("{}/api/apps/organisations", self.base_url);
        let org_str = organisation_id.to_string();
        let resp = self
            .http
            .get(&url)
            .query(&[("sub", subject), ("organisation_id", org_str.as_str())])
            .header(ACCEPT, "application/json")
            .basic_auth(&self.client_id, Some(&self.client_secret))
            .send()
            .await
            .map_err(|e| OrganisationsError::Transport(e.to_string()))?;

        let status = resp.status();
        match status {
            StatusCode::OK => {
                let body: OrganisationsResponse = resp
                    .json()
                    .await
                    .map_err(|e| OrganisationsError::InvalidResponse(e.to_string()))?;
                let found = body
                    .organisations
                    .into_iter()
                    .find(|o| o.organisation_id == organisation_id);
                let Some(raw) = found else {
                    self.remove_cached(&key);
                    return Ok(None);
                };
                if !raw.app_enabled {
                    self.remove_cached(&key);
                    return Ok(None);
                }
                let membership = parse_raw_membership(raw)?;
                self.put_cached(key, membership.clone(), now);
                Ok(Some(membership))
            }
            StatusCode::FORBIDDEN => {
                let err_code = parse_error_code(resp).await;
                if err_code.as_deref() == Some("not_a_member") {
                    self.remove_cached(&key);
                    return Ok(None);
                }
                Err(OrganisationsError::UnexpectedStatus {
                    status: status.as_u16(),
                    error: err_code,
                })
            }
            StatusCode::NOT_FOUND => {
                let err_code = parse_error_code(resp).await;
                if matches!(err_code.as_deref(), None | Some("not_found")) {
                    self.remove_cached(&key);
                    return Ok(None);
                }
                Err(OrganisationsError::UnexpectedStatus {
                    status: status.as_u16(),
                    error: err_code,
                })
            }
            other => {
                let err_code = parse_error_code(resp).await;
                Err(OrganisationsError::UnexpectedStatus {
                    status: other.as_u16(),
                    error: err_code,
                })
            }
        }
    }

    /// Lists all organisations the person belongs to where `app_enabled: true`.
    ///
    /// Updates the per-`(subject, organisation_id)` cache from the response
    /// and evicts stale cached memberships for `subject` that are no longer
    /// enabled. Treats `404 not_found` as an empty list.
    pub async fn list_organisations(
        &self,
        subject: &str,
        now: DateTime<Utc>,
    ) -> Result<Vec<OrgMembership>, OrganisationsError> {
        Ok(self.list_organisations_with_truncation(subject, now).await?.0)
    }

    /// Like [`Self::list_organisations`], also reporting whether the suite's
    /// answer may have been truncated (it lists at most
    /// [`ORGANISATIONS_LIST_CAP`] organisations). A truncated answer does not
    /// prove the person left the organisations it omits, so the per-person
    /// cache is only pruned from complete answers.
    pub async fn list_organisations_with_truncation(
        &self,
        subject: &str,
        now: DateTime<Utc>,
    ) -> Result<(Vec<OrgMembership>, bool), OrganisationsError> {
        let url = format!("{}/api/apps/organisations", self.base_url);
        let resp = self
            .http
            .get(&url)
            .query(&[("sub", subject)])
            .header(ACCEPT, "application/json")
            .basic_auth(&self.client_id, Some(&self.client_secret))
            .send()
            .await
            .map_err(|e| OrganisationsError::Transport(e.to_string()))?;

        let status = resp.status();
        match status {
            StatusCode::OK => {
                let body: OrganisationsResponse = resp
                    .json()
                    .await
                    .map_err(|e| OrganisationsError::InvalidResponse(e.to_string()))?;
                let truncated = body.organisations.len() >= ORGANISATIONS_LIST_CAP;
                let mut enabled = Vec::new();
                for raw in body.organisations {
                    if !raw.app_enabled {
                        continue;
                    }
                    enabled.push(parse_raw_membership(raw)?);
                }
                if truncated {
                    for m in &enabled {
                        self.put_cached((subject.to_owned(), m.organisation_id), m.clone(), now);
                    }
                } else {
                    self.sync_person_cache(subject, &enabled, now);
                }
                Ok((enabled, truncated))
            }
            StatusCode::NOT_FOUND => {
                let err_code = parse_error_code(resp).await;
                if matches!(err_code.as_deref(), None | Some("not_found")) {
                    self.sync_person_cache(subject, &[], now);
                    return Ok((Vec::new(), false));
                }
                Err(OrganisationsError::UnexpectedStatus {
                    status: status.as_u16(),
                    error: err_code,
                })
            }
            other => {
                let err_code = parse_error_code(resp).await;
                Err(OrganisationsError::UnexpectedStatus {
                    status: other.as_u16(),
                    error: err_code,
                })
            }
        }
    }

    /// Drops one cached `(subject, organisation_id)` entry.
    pub fn invalidate_member(&self, subject: &str, organisation_id: Uuid) {
        let mut guard = self.cache.write().unwrap_or_else(|e| e.into_inner());
        guard.remove(&(subject.to_owned(), organisation_id));
    }

    /// Drops all cached memberships for `organisation_id`.
    pub fn invalidate_organisation(&self, organisation_id: Uuid) {
        let mut guard = self.cache.write().unwrap_or_else(|e| e.into_inner());
        guard.retain(|(_, org_id), _| *org_id != organisation_id);
    }

    /// Pages through `GET /api/apps/organisations/{organisation_id}/members` to
    /// list every live verified-email member of `organisation_id`.
    pub async fn list_members(&self, organisation_id: Uuid) -> Result<ListMembersResult, OrganisationsError> {
        let url = format!("{}/api/apps/organisations/{organisation_id}/members", self.base_url);
        let limit_str = MEMBERS_PAGE_LIMIT.to_string();
        let mut cursor: Option<String> = None;
        let mut seen_cursors: HashSet<String> = HashSet::new();
        let mut members = Vec::new();

        for _ in 0..MAX_MEMBER_PAGES {
            let mut req = self
                .http
                .get(&url)
                .query(&[("limit", limit_str.as_str())])
                .header(ACCEPT, "application/json")
                .basic_auth(&self.client_id, Some(&self.client_secret));
            if let Some(ref c) = cursor {
                req = req.query(&[("cursor", c.as_str())]);
            }
            let resp = req
                .send()
                .await
                .map_err(|e| OrganisationsError::Transport(e.to_string()))?;
            let status = resp.status();
            match status {
                StatusCode::OK => {
                    let page: MembersPageResponse = resp
                        .json()
                        .await
                        .map_err(|e| OrganisationsError::InvalidResponse(e.to_string()))?;
                    for raw in page.members {
                        let role = OrgRole::parse(&raw.role).ok_or_else(|| {
                            OrganisationsError::InvalidResponse(format!("unknown organisation role {:?}", raw.role))
                        })?;
                        members.push(OrgMember {
                            sub: raw.sub,
                            name: raw.name,
                            email: raw.email,
                            role,
                            joined_at: raw.joined_at,
                        });
                    }
                    match page.next_cursor.filter(|c| !c.is_empty()) {
                        Some(next) => {
                            if !seen_cursors.insert(next.clone()) {
                                return Err(OrganisationsError::InvalidResponse(
                                    "organisation members pagination cursor repeated".into(),
                                ));
                            }
                            cursor = Some(next);
                        }
                        None => return Ok(ListMembersResult::Members(members)),
                    }
                }
                StatusCode::FORBIDDEN => {
                    let err_code = parse_error_code(resp).await;
                    if err_code.as_deref() == Some("app_not_enabled") {
                        return Ok(ListMembersResult::AppNotEnabled);
                    }
                    return Err(OrganisationsError::UnexpectedStatus {
                        status: status.as_u16(),
                        error: err_code,
                    });
                }
                StatusCode::NOT_FOUND => {
                    let err_code = parse_error_code(resp).await;
                    // Only the suite's explicit `not_found` means the organisation is gone.
                    // A bare 404 (wrong base URL, a proxy) must not suspend every key.
                    if err_code.as_deref() == Some("not_found") {
                        return Ok(ListMembersResult::NotFound);
                    }
                    return Err(OrganisationsError::UnexpectedStatus {
                        status: status.as_u16(),
                        error: err_code,
                    });
                }
                other => {
                    let err_code = parse_error_code(resp).await;
                    return Err(OrganisationsError::UnexpectedStatus {
                        status: other.as_u16(),
                        error: err_code,
                    });
                }
            }
        }

        Err(OrganisationsError::InvalidResponse(format!(
            "organisation members pagination exceeded {MAX_MEMBER_PAGES} pages"
        )))
    }

    /// Asks the suite to invite `email` into `organisation_id` as `"member"`
    /// on behalf of `inviter_sub` via `POST /api/apps/organisation-invitations`.
    pub async fn invite_to_organisation(
        &self,
        organisation_id: Uuid,
        inviter_sub: &str,
        email: &str,
        open_url: Option<&str>,
    ) -> Result<OrgInvitationOutcome, OrganisationsError> {
        let url = format!("{}/api/apps/organisation-invitations", self.base_url);
        let req_body = OrgInvitationRequest {
            organisation_id,
            inviter_sub,
            email,
            role: "member",
            open_url,
        };
        let resp = self
            .http
            .post(&url)
            .header(ACCEPT, "application/json")
            .basic_auth(&self.client_id, Some(&self.client_secret))
            .json(&req_body)
            .send()
            .await
            .map_err(|e| OrganisationsError::Transport(e.to_string()))?;

        let status = resp.status();
        match status {
            StatusCode::OK => {
                let body: RawOrgInvitationResponse = resp
                    .json()
                    .await
                    .map_err(|e| OrganisationsError::InvalidResponse(e.to_string()))?;
                match body.status.as_str() {
                    "already_member" => {
                        let sub = body
                            .sub
                            .map(|s| s.trim().to_owned())
                            .filter(|s| !s.is_empty())
                            .ok_or_else(|| {
                                OrganisationsError::InvalidResponse("already_member response missing sub".into())
                            })?;
                        Ok(OrgInvitationOutcome::AlreadyMember { sub })
                    }
                    "invited" => {
                        let invitation_id = body.invitation_id.ok_or_else(|| {
                            OrganisationsError::InvalidResponse("invited response missing invitation_id".into())
                        })?;
                        Ok(OrgInvitationOutcome::Invited {
                            invitation_id,
                            role: body.role.unwrap_or_else(|| "member".to_owned()),
                            expires_at: body.expires_at,
                            email_sent: body.email_sent.unwrap_or(false),
                        })
                    }
                    other => Err(OrganisationsError::InvalidResponse(format!(
                        "unexpected organisation invitation status {other:?}"
                    ))),
                }
            }
            StatusCode::BAD_REQUEST
            | StatusCode::FORBIDDEN
            | StatusCode::NOT_FOUND
            | StatusCode::UNPROCESSABLE_ENTITY
            | StatusCode::TOO_MANY_REQUESTS => {
                let err_code = parse_error_code(resp).await;
                Ok(OrgInvitationOutcome::Refused {
                    status: status.as_u16(),
                    error: err_code,
                })
            }
            StatusCode::SERVICE_UNAVAILABLE => {
                let err_code = parse_error_code(resp).await;
                if err_code.as_deref() == Some("mail_unavailable") {
                    return Ok(OrgInvitationOutcome::Refused {
                        status: status.as_u16(),
                        error: err_code,
                    });
                }
                Err(OrganisationsError::UnexpectedStatus {
                    status: status.as_u16(),
                    error: err_code,
                })
            }
            other => {
                let err_code = parse_error_code(resp).await;
                Err(OrganisationsError::UnexpectedStatus {
                    status: other.as_u16(),
                    error: err_code,
                })
            }
        }
    }

    /// Asks the suite to ensure a paid seat covers `subject` in
    /// `organisation_id` via `POST /api/apps/organisation-seats`.
    pub async fn add_organisation_seat(
        &self,
        organisation_id: Uuid,
        subject: &str,
    ) -> Result<AddSeatOutcome, OrganisationsError> {
        let url = format!("{}/api/apps/organisation-seats", self.base_url);
        let req_body = AddSeatRequest {
            organisation_id,
            sub: subject,
        };
        let resp = self
            .http
            .post(&url)
            .header(ACCEPT, "application/json")
            .basic_auth(&self.client_id, Some(&self.client_secret))
            .json(&req_body)
            .send()
            .await
            .map_err(|e| OrganisationsError::Transport(e.to_string()))?;

        let status = resp.status();
        match status {
            StatusCode::OK => {
                let body: RawAddSeatResponse = resp
                    .json()
                    .await
                    .map_err(|e| OrganisationsError::InvalidResponse(e.to_string()))?;
                if body.added {
                    Ok(AddSeatOutcome::Added {
                        seat_count: body.seat_count,
                        seats_used: body.seats_used,
                        max_seats: body.max_seats,
                    })
                } else {
                    Ok(AddSeatOutcome::AlreadyCovered {
                        seat_count: body.seat_count,
                        seats_used: body.seats_used,
                        max_seats: body.max_seats,
                    })
                }
            }
            StatusCode::FORBIDDEN | StatusCode::NOT_FOUND | StatusCode::CONFLICT | StatusCode::UNPROCESSABLE_ENTITY => {
                let err_code = parse_error_code(resp).await;
                Ok(AddSeatOutcome::Refused {
                    status: status.as_u16(),
                    error: err_code,
                })
            }
            StatusCode::BAD_GATEWAY | StatusCode::SERVICE_UNAVAILABLE => {
                let err_code = parse_error_code(resp).await;
                if matches!(
                    err_code.as_deref(),
                    Some("billing_provider_unavailable" | "billing_unavailable")
                ) {
                    return Ok(AddSeatOutcome::Refused {
                        status: status.as_u16(),
                        error: err_code,
                    });
                }
                Err(OrganisationsError::UnexpectedStatus {
                    status: status.as_u16(),
                    error: err_code,
                })
            }
            other => {
                let err_code = parse_error_code(resp).await;
                Err(OrganisationsError::UnexpectedStatus {
                    status: other.as_u16(),
                    error: err_code,
                })
            }
        }
    }

    fn remove_cached(&self, key: &(String, Uuid)) {
        let mut guard = self.cache.write().unwrap_or_else(|e| e.into_inner());
        guard.remove(key);
    }

    fn put_cached(&self, key: (String, Uuid), membership: OrgMembership, now: DateTime<Utc>) {
        let mut guard = self.cache.write().unwrap_or_else(|e| e.into_inner());
        if guard.len() >= MAX_CACHE_ENTRIES {
            guard.retain(|_, v| now >= v.fetched_at && now < v.expires_at);
            if guard.len() >= MAX_CACHE_ENTRIES {
                guard.clear();
            }
        }
        guard.insert(
            key,
            CacheEntry {
                membership,
                fetched_at: now,
                expires_at: now + self.cache_ttl,
            },
        );
    }

    fn sync_person_cache(&self, subject: &str, enabled: &[OrgMembership], now: DateTime<Utc>) {
        let enabled_ids: HashSet<Uuid> = enabled.iter().map(|m| m.organisation_id).collect();
        let mut guard = self.cache.write().unwrap_or_else(|e| e.into_inner());
        guard.retain(|(sub, org_id), _| sub != subject || enabled_ids.contains(org_id));
        if guard.len() + enabled.len() >= MAX_CACHE_ENTRIES {
            guard.retain(|_, v| now >= v.fetched_at && now < v.expires_at);
        }
        let expires_at = now + self.cache_ttl;
        for m in enabled {
            guard.insert(
                (subject.to_owned(), m.organisation_id),
                CacheEntry {
                    membership: m.clone(),
                    fetched_at: now,
                    expires_at,
                },
            );
        }
    }
}

fn parse_raw_membership(raw: RawOrgMembership) -> Result<OrgMembership, OrganisationsError> {
    let role = OrgRole::parse(&raw.role)
        .ok_or_else(|| OrganisationsError::InvalidResponse(format!("unknown organisation role {:?}", raw.role)))?;
    Ok(OrgMembership {
        organisation_id: raw.organisation_id,
        name: raw.name,
        role,
        app_enabled: raw.app_enabled,
    })
}

async fn parse_error_code(resp: reqwest::Response) -> Option<String> {
    resp.json::<ErrorBody>().await.ok().and_then(|b| b.error)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_config_and_redacts_secret_in_debug() {
        assert!(matches!(
            OrganisationsClient::new("not-a-url", "cid", "sec"),
            Err(OrganisationsError::Config(_))
        ));
        assert!(matches!(
            OrganisationsClient::new("ftp://suite.example", "cid", "sec"),
            Err(OrganisationsError::Config(_))
        ));
        assert!(matches!(
            OrganisationsClient::new("https://suite.example", "   ", "sec"),
            Err(OrganisationsError::Config(_))
        ));
        assert!(matches!(
            OrganisationsClient::new("https://suite.example", "cid", ""),
            Err(OrganisationsError::Config(_))
        ));

        let secret = "super-secret-org-credential";
        let client = OrganisationsClient::new("https://suite.example/", "cid-1", secret).unwrap();
        assert_eq!(client.base_url(), "https://suite.example");
        let debug = format!("{client:?}");
        assert!(!debug.contains(secret), "debug output leaked secret: {debug}");
        assert!(debug.contains("[redacted]"));
    }
}
