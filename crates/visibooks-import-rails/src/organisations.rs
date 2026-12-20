//! Suite organisations HTTP client for hosted `visibooks-import-rails` runs.
//!
//! Uses HTTP Basic authentication (`client_id`, `client_secret` — never logged)
//! against:
//! - `GET /api/apps/organisations?sub=...&organisation_id=...` to confirm the
//!   runner is an owner or admin of the target organisation and `app_enabled`
//!   is true.
//! - `GET /api/apps/organisations/{organisation_id}/members` (paged) to list
//!   current verified-email members of the target organisation.

use std::collections::HashSet;
use std::fmt;
use std::time::Duration;

use anyhow::{Context, bail};
use chrono::{DateTime, Utc};
use reqwest::StatusCode;
use reqwest::header::ACCEPT;
use serde::Deserialize;
use uuid::Uuid;
use visibooks_domain::organisation::{OrgMember, OrgMembership, OrgRole};

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10);
const MEMBERS_PAGE_LIMIT: usize = 200;
const MAX_MEMBER_PAGES: usize = 1000;

/// HTTP client for the Visi suite organisations API used during hosted imports.
#[derive(Clone)]
pub struct SuiteOrganisationsClient {
    base_url: String,
    client_id: String,
    client_secret: String,
    http: reqwest::Client,
}

impl fmt::Debug for SuiteOrganisationsClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SuiteOrganisationsClient")
            .field("base_url", &self.base_url)
            .field("client_id", &self.client_id)
            .field("client_secret", &"[redacted]")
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

#[derive(Deserialize)]
struct ErrorBody {
    #[serde(default)]
    error: Option<String>,
}

impl SuiteOrganisationsClient {
    pub fn new(
        base_url: impl Into<String>,
        client_id: impl Into<String>,
        client_secret: impl Into<String>,
    ) -> anyhow::Result<Self> {
        let raw_url = base_url.into();
        let trimmed = raw_url.trim().trim_end_matches('/').to_owned();
        let parsed = reqwest::Url::parse(&trimmed).with_context(|| format!("invalid organisations url {raw_url:?}"))?;
        if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
            bail!("organisations url must use http or https with a host");
        }
        let client_id = client_id.into();
        if client_id.trim().is_empty() {
            bail!("organisations client_id must not be empty");
        }
        let client_secret = client_secret.into();
        if client_secret.is_empty() {
            bail!("organisations client_secret must not be empty");
        }
        let http = reqwest::Client::builder()
            .timeout(DEFAULT_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .context("build organisations HTTP client")?;
        Ok(Self {
            base_url: trimmed,
            client_id,
            client_secret,
            http,
        })
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// Confirms that `runner_subject` is an `owner` or `admin` of
    /// `organisation_id` and that VisiBooks is enabled (`app_enabled: true`)
    /// for that organisation.
    pub async fn verify_runner_admin(
        &self,
        runner_subject: &str,
        organisation_id: Uuid,
    ) -> anyhow::Result<OrgMembership> {
        let runner = runner_subject.trim();
        if runner.is_empty() {
            bail!("runner subject must not be empty");
        }
        let url = format!("{}/api/apps/organisations", self.base_url);
        let org_str = organisation_id.to_string();
        let resp = self
            .http
            .get(&url)
            .query(&[("sub", runner), ("organisation_id", org_str.as_str())])
            .header(ACCEPT, "application/json")
            .basic_auth(&self.client_id, Some(&self.client_secret))
            .send()
            .await
            .context("request runner organisation membership")?;

        let status = resp.status();
        match status {
            StatusCode::OK => {
                let body: OrganisationsResponse = resp.json().await.context("decode organisations response")?;
                let Some(raw) = body
                    .organisations
                    .into_iter()
                    .find(|o| o.organisation_id == organisation_id)
                else {
                    bail!("runner is not a member of organisation {organisation_id}");
                };
                if !raw.app_enabled {
                    bail!("VisiBooks is not enabled for organisation {organisation_id}");
                }
                let role = OrgRole::parse(&raw.role)
                    .with_context(|| format!("unrecognized organisation role {:?}", raw.role))?;
                if !role.can_manage_companies() {
                    bail!(
                        "runner must be an owner or admin of organisation {organisation_id} (found role '{}')",
                        role.as_str()
                    );
                }
                Ok(OrgMembership {
                    organisation_id: raw.organisation_id,
                    name: raw.name,
                    role,
                    app_enabled: raw.app_enabled,
                })
            }
            StatusCode::UNAUTHORIZED => {
                bail!("organisations API rejected client credentials (401 unauthorized)");
            }
            StatusCode::FORBIDDEN => {
                let err_code = parse_error_code(resp).await;
                if err_code.as_deref() == Some("not_a_member") {
                    bail!("runner is not a member of organisation {organisation_id}");
                }
                bail!("organisations API refused runner check (403 {:?})", err_code);
            }
            StatusCode::NOT_FOUND => {
                bail!("runner subject was not found or is unverified in the suite");
            }
            other => {
                let err_code = parse_error_code(resp).await;
                bail!("organisations API returned unexpected status {other} ({err_code:?})");
            }
        }
    }

    /// Fetches every current verified-email member of `organisation_id` by
    /// paging through `GET /api/apps/organisations/{organisation_id}/members`.
    pub async fn list_members(&self, organisation_id: Uuid) -> anyhow::Result<Vec<OrgMember>> {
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
            let resp = req.send().await.context("request organisation members page")?;
            let status = resp.status();
            match status {
                StatusCode::OK => {
                    let page: MembersPageResponse =
                        resp.json().await.context("decode organisation members response")?;
                    for raw in page.members {
                        let role = OrgRole::parse(&raw.role)
                            .with_context(|| format!("unrecognized organisation member role {:?}", raw.role))?;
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
                                bail!("organisation members pagination cursor repeated");
                            }
                            cursor = Some(next);
                        }
                        None => return Ok(members),
                    }
                }
                StatusCode::UNAUTHORIZED => {
                    bail!("organisations members API rejected client credentials (401 unauthorized)");
                }
                StatusCode::FORBIDDEN => {
                    let err_code = parse_error_code(resp).await;
                    match err_code.as_deref() {
                        Some("app_not_enabled") => {
                            bail!("VisiBooks is not enabled for organisation {organisation_id}");
                        }
                        Some("app_not_permitted") => {
                            bail!("this VisiBooks client is not permitted to list organisation members");
                        }
                        other => bail!("organisations members API returned 403 ({other:?})"),
                    }
                }
                StatusCode::NOT_FOUND => {
                    bail!("organisation {organisation_id} was not found");
                }
                other => {
                    let err_code = parse_error_code(resp).await;
                    bail!("organisations members API returned unexpected status {other} ({err_code:?})");
                }
            }
        }

        bail!("organisation members pagination exceeded {MAX_MEMBER_PAGES} pages");
    }
}

async fn parse_error_code(resp: reqwest::Response) -> Option<String> {
    resp.json::<ErrorBody>().await.ok().and_then(|b| b.error)
}
