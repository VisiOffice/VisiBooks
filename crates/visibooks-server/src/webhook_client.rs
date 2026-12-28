//! Outbound webhook secret encryption at rest and HTTP delivery transport
//! with SSRF protection (DNS resolution + IP pinning + redirects disabled)
//! plus an in-memory recording fake for zero-network tests.

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::future::Future;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::pin::Pin;
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{Context, bail};
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use uuid::Uuid;
use visibooks_domain::webhook::{
    HEADER_DELIVERY, HEADER_EVENT, HEADER_SIGNATURE, HEADER_TIMESTAMP, WEBHOOK_USER_AGENT, WebhookValidationError,
    is_forbidden_ip, validate_endpoint_url,
};

use crate::credentials::CredentialCipher;

/// Domain-separation label for deriving the webhook secret encryption subkey.
pub const WEBHOOK_SECRETS_KEY_PURPOSE: &[u8] = b"visibooks-webhook-secrets-v1";

const SECRET_FORMAT_VERSION: u8 = 1;
const SECRET_NONCE_LEN: usize = 24;
const SECRET_HEADER_LEN: usize = 1 + SECRET_NONCE_LEN;
const SECRET_AAD_PREFIX: &[u8] = b"visibooks-webhook-secrets-v1\0";

/// Cap on response bytes read from a webhook receiver (64 KiB) so a hostile
/// endpoint cannot exhaust server memory.
const MAX_HTTP_RESPONSE_BYTES: usize = 64 * 1024;

/// Generates a fresh 256-bit random signing secret encoded as 64 lowercase hex
/// characters (matching Rails `SecureRandom.hex(32)`).
pub fn generate_webhook_secret() -> anyhow::Result<String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|e| anyhow::anyhow!("generate webhook secret: {e}"))?;
    Ok(hex::encode(bytes))
}

/// Authenticated encryption at rest for outbound webhook signing secrets.
///
/// Uses XChaCha20-Poly1305 with a fresh 24-byte random nonce per encryption
/// and binds `(company_id, endpoint_id)` as associated data so secrets cannot
/// be transplanted across companies or endpoints.
#[derive(Clone)]
pub struct WebhookSecretCipher {
    key: [u8; 32],
}

impl fmt::Debug for WebhookSecretCipher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("WebhookSecretCipher([REDACTED])")
    }
}

impl WebhookSecretCipher {
    pub fn from_credential_cipher(credential_cipher: &CredentialCipher) -> Self {
        Self {
            key: credential_cipher.derive_purpose_key(WEBHOOK_SECRETS_KEY_PURPOSE),
        }
    }

    fn aad(company_id: Uuid, endpoint_id: Uuid) -> Vec<u8> {
        let mut out = Vec::with_capacity(SECRET_AAD_PREFIX.len() + 32);
        out.extend_from_slice(SECRET_AAD_PREFIX);
        out.extend_from_slice(company_id.as_bytes());
        out.extend_from_slice(endpoint_id.as_bytes());
        out
    }

    pub fn encrypt(&self, company_id: Uuid, endpoint_id: Uuid, secret: &str) -> anyhow::Result<Vec<u8>> {
        let mut nonce_bytes = [0u8; SECRET_NONCE_LEN];
        getrandom::fill(&mut nonce_bytes).map_err(|e| anyhow::anyhow!("generate webhook secret nonce: {e}"))?;
        let nonce = XNonce::from_slice(&nonce_bytes);
        let aad = Self::aad(company_id, endpoint_id);

        let cipher = XChaCha20Poly1305::new((&self.key).into());
        let ciphertext = cipher
            .encrypt(
                nonce,
                Payload {
                    msg: secret.as_bytes(),
                    aad: &aad,
                },
            )
            .map_err(|_| anyhow::anyhow!("encrypt webhook secret failed"))?;

        let mut out = Vec::with_capacity(SECRET_HEADER_LEN + ciphertext.len());
        out.push(SECRET_FORMAT_VERSION);
        out.extend_from_slice(&nonce_bytes);
        out.extend_from_slice(&ciphertext);
        Ok(out)
    }

    pub fn decrypt(&self, company_id: Uuid, endpoint_id: Uuid, blob: &[u8]) -> anyhow::Result<String> {
        if blob.len() <= SECRET_HEADER_LEN {
            bail!("malformed webhook secret ciphertext");
        }
        if blob[0] != SECRET_FORMAT_VERSION {
            bail!("unsupported webhook secret ciphertext version {}", blob[0]);
        }
        let nonce = XNonce::from_slice(&blob[1..SECRET_HEADER_LEN]);
        let ciphertext = &blob[SECRET_HEADER_LEN..];
        let aad = Self::aad(company_id, endpoint_id);

        let cipher = XChaCha20Poly1305::new((&self.key).into());
        let plaintext = cipher
            .decrypt(
                nonce,
                Payload {
                    msg: ciphertext,
                    aad: &aad,
                },
            )
            .map_err(|_| anyhow::anyhow!("failed to decrypt webhook signing secret"))?;

        String::from_utf8(plaintext).context("webhook signing secret is not valid UTF-8")
    }
}

// ── HTTP transport trait ──────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebhookHttpRequest {
    pub url: String,
    pub event_type: String,
    pub delivery_id: Uuid,
    pub timestamp: i64,
    pub signature: String,
    pub body: String,
    pub timeout: Duration,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebhookHttpResponse {
    pub status: u16,
    pub body: String,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum WebhookHttpError {
    #[error("SSRF blocked: {0}")]
    SsrfBlocked(String),
    #[error("DNS resolution failed: {0}")]
    DnsResolutionFailed(String),
    #[error("HTTP request failed: {0}")]
    RequestFailed(String),
}

/// Outbound HTTP + DNS transport seam for webhook delivery.
pub trait WebhookHttpClient: Send + Sync {
    /// Whether `http://` URLs are accepted (false in production; tests may opt in).
    fn allow_insecure_http(&self) -> bool {
        false
    }

    /// Resolves `host:port` to IP addresses so both endpoint registration and
    /// send-time delivery can reject private, loopback, and link-local targets.
    fn resolve_host<'a>(
        &'a self,
        host: &'a str,
        port: u16,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<IpAddr>, String>> + Send + 'a>>;

    /// Sends one signed outbound webhook POST request.
    fn send<'a>(
        &'a self,
        req: WebhookHttpRequest,
    ) -> Pin<Box<dyn Future<Output = Result<WebhookHttpResponse, WebhookHttpError>> + Send + 'a>>;
}

/// Outcome of validating a webhook URL and checking all DNS-resolved IPs
/// against the SSRF deny-list.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EndpointUrlCheckError {
    #[error(transparent)]
    Validation(#[from] WebhookValidationError),
    #[error("DNS resolution failed for webhook host: {0}")]
    DnsFailed(String),
}

/// Validates `raw_url` syntactically and resolves any domain host through
/// `client.resolve_host`, refusing any private, loopback, or link-local IP.
pub async fn validate_and_resolve_endpoint_url(
    client: &dyn WebhookHttpClient,
    raw_url: &str,
) -> Result<(String, Vec<SocketAddr>), EndpointUrlCheckError> {
    let normalized = validate_endpoint_url(raw_url, client.allow_insecure_http())?;
    let parsed = url::Url::parse(&normalized).expect("validated URL always parses");
    let port = parsed.port_or_known_default().unwrap_or(443);

    match parsed.host() {
        Some(url::Host::Ipv4(v4)) => {
            if is_forbidden_ip(IpAddr::V4(v4)) {
                return Err(EndpointUrlCheckError::Validation(
                    WebhookValidationError::ForbiddenAddress(v4.to_string()),
                ));
            }
            Ok((normalized, vec![SocketAddr::new(IpAddr::V4(v4), port)]))
        }
        Some(url::Host::Ipv6(v6)) => {
            if is_forbidden_ip(IpAddr::V6(v6)) {
                return Err(EndpointUrlCheckError::Validation(
                    WebhookValidationError::ForbiddenAddress(v6.to_string()),
                ));
            }
            Ok((normalized, vec![SocketAddr::new(IpAddr::V6(v6), port)]))
        }
        Some(url::Host::Domain(domain)) => {
            let ips = client
                .resolve_host(domain, port)
                .await
                .map_err(EndpointUrlCheckError::DnsFailed)?;
            if ips.is_empty() {
                return Err(EndpointUrlCheckError::DnsFailed(format!(
                    "host '{domain}' resolved to no addresses"
                )));
            }
            for ip in &ips {
                if is_forbidden_ip(*ip) {
                    return Err(EndpointUrlCheckError::Validation(
                        WebhookValidationError::ForbiddenAddress(format!("{domain} -> {ip}")),
                    ));
                }
            }
            let addrs = ips.into_iter().map(|ip| SocketAddr::new(ip, port)).collect();
            Ok((normalized, addrs))
        }
        None => Err(EndpointUrlCheckError::Validation(WebhookValidationError::MissingHost)),
    }
}

// ── Live reqwest HTTP client ──────────────────────────────────────────────────

/// Live outbound webhook HTTP client.
///
/// Re-validates the URL and resolves DNS on every send, refuses any private,
/// loopback, or link-local address, pins the verified IP addresses into reqwest
/// (stopping DNS rebinding), disables HTTP redirects (stopping 3xx SSRF), and
/// enforces the per-request timeout.
#[derive(Debug, Default)]
pub struct ReqwestWebhookHttpClient {
    allow_insecure_http: bool,
}

impl ReqwestWebhookHttpClient {
    pub fn new() -> Self {
        Self {
            allow_insecure_http: false,
        }
    }
}

impl WebhookHttpClient for ReqwestWebhookHttpClient {
    fn allow_insecure_http(&self) -> bool {
        self.allow_insecure_http
    }

    fn resolve_host<'a>(
        &'a self,
        host: &'a str,
        port: u16,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<IpAddr>, String>> + Send + 'a>> {
        Box::pin(async move {
            let addrs = tokio::net::lookup_host((host, port)).await.map_err(|e| e.to_string())?;
            let mut ips = Vec::new();
            for addr in addrs {
                if !ips.contains(&addr.ip()) {
                    ips.push(addr.ip());
                }
            }
            Ok(ips)
        })
    }

    fn send<'a>(
        &'a self,
        req: WebhookHttpRequest,
    ) -> Pin<Box<dyn Future<Output = Result<WebhookHttpResponse, WebhookHttpError>> + Send + 'a>> {
        Box::pin(async move {
            let (normalized_url, pinned_addrs) =
                validate_and_resolve_endpoint_url(self, &req.url)
                    .await
                    .map_err(|err| match err {
                        EndpointUrlCheckError::Validation(v) => WebhookHttpError::SsrfBlocked(v.to_string()),
                        EndpointUrlCheckError::DnsFailed(d) => WebhookHttpError::DnsResolutionFailed(d),
                    })?;

            let parsed = url::Url::parse(&normalized_url).expect("validated URL parses");
            let mut builder = reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                // A proxy from the environment would resolve the host itself
                // and bypass the pinned, SSRF-checked addresses.
                .no_proxy()
                .timeout(req.timeout);
            if let Some(url::Host::Domain(domain)) = parsed.host() {
                builder = builder.resolve_to_addrs(domain, &pinned_addrs);
            }
            let client = builder
                .build()
                .map_err(|e| WebhookHttpError::RequestFailed(e.to_string()))?;

            let mut resp = client
                .post(&normalized_url)
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .header(reqwest::header::USER_AGENT, WEBHOOK_USER_AGENT)
                .header(HEADER_EVENT, &req.event_type)
                .header(HEADER_DELIVERY, req.delivery_id.to_string())
                .header(HEADER_TIMESTAMP, req.timestamp.to_string())
                .header(HEADER_SIGNATURE, &req.signature)
                .body(req.body)
                .send()
                .await
                .map_err(|e| WebhookHttpError::RequestFailed(e.to_string()))?;

            let status = resp.status().as_u16();
            let mut buf = Vec::new();
            while let Some(chunk) = resp
                .chunk()
                .await
                .map_err(|e| WebhookHttpError::RequestFailed(e.to_string()))?
            {
                let remaining = MAX_HTTP_RESPONSE_BYTES.saturating_sub(buf.len());
                if remaining == 0 {
                    break;
                }
                let take = remaining.min(chunk.len());
                buf.extend_from_slice(&chunk[..take]);
            }
            let body = String::from_utf8_lossy(&buf).into_owned();
            Ok(WebhookHttpResponse { status, body })
        })
    }
}

// ── In-memory fake for tests (zero network) ───────────────────────────────────

/// In-memory webhook HTTP + DNS fake for tests and local development.
///
/// Executes the exact same URL validation and send-time DNS SSRF check as
/// [`ReqwestWebhookHttpClient`] without ever touching the network.
pub struct RecordingWebhookHttpClient {
    allow_insecure_http: bool,
    requests: Mutex<Vec<WebhookHttpRequest>>,
    scripted: Mutex<VecDeque<Result<WebhookHttpResponse, WebhookHttpError>>>,
    default_response: Mutex<Result<WebhookHttpResponse, WebhookHttpError>>,
    dns_overrides: Mutex<HashMap<String, Result<Vec<IpAddr>, String>>>,
}

impl Default for RecordingWebhookHttpClient {
    fn default() -> Self {
        Self::new()
    }
}

impl RecordingWebhookHttpClient {
    pub fn new() -> Self {
        Self {
            allow_insecure_http: false,
            requests: Mutex::new(Vec::new()),
            scripted: Mutex::new(VecDeque::new()),
            default_response: Mutex::new(Ok(WebhookHttpResponse {
                status: 200,
                body: r#"{"ok":true}"#.to_owned(),
            })),
            dns_overrides: Mutex::new(HashMap::new()),
        }
    }

    pub fn with_allow_insecure_http(mut self, allow: bool) -> Self {
        self.allow_insecure_http = allow;
        self
    }

    pub fn set_default_response(&self, resp: Result<WebhookHttpResponse, WebhookHttpError>) {
        *self.default_response.lock().unwrap_or_else(|e| e.into_inner()) = resp;
    }

    pub fn push_response(&self, resp: Result<WebhookHttpResponse, WebhookHttpError>) {
        self.scripted.lock().unwrap_or_else(|e| e.into_inner()).push_back(resp);
    }

    pub fn set_dns(&self, host: &str, res: Result<Vec<IpAddr>, String>) {
        self.dns_overrides
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(host.trim().to_ascii_lowercase(), res);
    }

    pub fn requests(&self) -> Vec<WebhookHttpRequest> {
        self.requests.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn clear_requests(&self) {
        self.requests.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }
}

impl WebhookHttpClient for RecordingWebhookHttpClient {
    fn allow_insecure_http(&self) -> bool {
        self.allow_insecure_http
    }

    fn resolve_host<'a>(
        &'a self,
        host: &'a str,
        _port: u16,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<IpAddr>, String>> + Send + 'a>> {
        let key = host.trim().to_ascii_lowercase();
        let res = self
            .dns_overrides
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&key)
            .cloned()
            .unwrap_or_else(|| Ok(vec![IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34))]));
        Box::pin(async move { res })
    }

    fn send<'a>(
        &'a self,
        req: WebhookHttpRequest,
    ) -> Pin<Box<dyn Future<Output = Result<WebhookHttpResponse, WebhookHttpError>> + Send + 'a>> {
        Box::pin(async move {
            // Run the exact same send-time URL + DNS SSRF check as production.
            validate_and_resolve_endpoint_url(self, &req.url)
                .await
                .map_err(|err| match err {
                    EndpointUrlCheckError::Validation(v) => WebhookHttpError::SsrfBlocked(v.to_string()),
                    EndpointUrlCheckError::DnsFailed(d) => WebhookHttpError::DnsResolutionFailed(d),
                })?;

            self.requests.lock().unwrap_or_else(|e| e.into_inner()).push(req);
            let next = self.scripted.lock().unwrap_or_else(|e| e.into_inner()).pop_front();
            match next {
                Some(r) => r,
                None => self.default_response.lock().unwrap_or_else(|e| e.into_inner()).clone(),
            }
        })
    }
}

/// Outbound webhook transport used when `VISIBOOKS_OUTBOUND=off`.
///
/// Never constructs a `reqwest::Client`, never resolves DNS, and refuses every
/// outbound webhook delivery cleanly.
#[derive(Debug, Default, Clone, Copy)]
pub struct DisabledWebhookHttpClient;

impl WebhookHttpClient for DisabledWebhookHttpClient {
    fn resolve_host<'a>(
        &'a self,
        _host: &'a str,
        _port: u16,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<IpAddr>, String>> + Send + 'a>> {
        Box::pin(async { Err("outbound network delivery is disabled (VISIBOOKS_OUTBOUND=off)".into()) })
    }

    fn send<'a>(
        &'a self,
        _req: WebhookHttpRequest,
    ) -> Pin<Box<dyn Future<Output = Result<WebhookHttpResponse, WebhookHttpError>> + Send + 'a>> {
        Box::pin(async {
            Err(WebhookHttpError::RequestFailed(
                "outbound network delivery is disabled (VISIBOOKS_OUTBOUND=off)".into(),
            ))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::confirm::ConfirmKey;
    use crate::credentials::{CREDENTIALS_KEY_PURPOSE, CredentialCipher};

    #[test]
    fn webhook_secret_cipher_round_trips_and_binds_company_and_endpoint() {
        let confirm = ConfirmKey::new(&[11u8; 32]);
        let cred = CredentialCipher::from_subkey(confirm.derive_subkey(CREDENTIALS_KEY_PURPOSE));
        let cipher = WebhookSecretCipher::from_credential_cipher(&cred);

        let c1 = Uuid::from_u128(1);
        let c2 = Uuid::from_u128(2);
        let ep1 = Uuid::from_u128(10);
        let ep2 = Uuid::from_u128(20);

        let raw = generate_webhook_secret().unwrap();
        assert_eq!(raw.len(), 64);

        let blob1 = cipher.encrypt(c1, ep1, &raw).unwrap();
        let blob2 = cipher.encrypt(c1, ep1, &raw).unwrap();
        assert_ne!(blob1, blob2);
        assert!(!blob1.windows(raw.len()).any(|w| w == raw.as_bytes()));

        assert_eq!(cipher.decrypt(c1, ep1, &blob1).unwrap(), raw);
        assert!(cipher.decrypt(c2, ep1, &blob1).is_err());
        assert!(cipher.decrypt(c1, ep2, &blob1).is_err());

        let mut tampered = blob1.clone();
        let last = tampered.len() - 1;
        tampered[last] ^= 0x01;
        assert!(cipher.decrypt(c1, ep1, &tampered).is_err());
        assert_eq!(format!("{cipher:?}"), "WebhookSecretCipher([REDACTED])");
    }
}
