//! Outbound email transport abstraction.
//!
//! Three implementations are provided:
//! - [`RecordingMailer`]: records every sent email in memory for tests and
//!   local development (default).
//! - [`SesMailer`]: live AWS SES v2 `SendEmail` transport using raw MIME
//!   messages and hand-signed AWS SigV4 requests over `reqwest`.
//! - [`DisabledMailer`]: refuses every send when production starts without a
//!   configured mail transport.

use std::collections::BTreeMap;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use url::Url;
use uuid::Uuid;
use visibooks_domain::mail::{
    DEFAULT_FROM_EMAIL, DEFAULT_SES_CONFIGURATION_SET, EmailKind, HEADER_SES_CONFIGURATION_SET,
};
use visibooks_domain::mime::{MimeAttachment, MimeMessage, build_raw_mime, extract_envelope_address};
use visibooks_domain::sigv4::{SigV4Credentials, SigV4Request, sign_request};

use crate::Clock;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

const SES_HTTP_TIMEOUT: Duration = Duration::from_secs(30);
const SES_V2_SEND_EMAIL_PATH: &str = "/v2/email/outbound-emails";

/// Static mail rendering and sender configuration shared across outbound emails.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MailConfig {
    /// Sender email address used in `From` headers (e.g. `hello@visibooks.app`).
    pub from_email: String,
    /// Public API origin for public invoice view/pay links (`SEAM(#78)`).
    pub public_origin: String,
    /// Frontend app origin for authenticated fallback links.
    pub app_origin: String,
    /// Optional SES configuration set header value.
    pub ses_configuration_set: Option<String>,
}

impl Default for MailConfig {
    fn default() -> Self {
        Self {
            from_email: DEFAULT_FROM_EMAIL.to_owned(),
            public_origin: "http://localhost:8090".to_owned(),
            app_origin: "http://localhost:5174".to_owned(),
            ses_configuration_set: Some(DEFAULT_SES_CONFIGURATION_SET.to_owned()),
        }
    }
}

mod base64_bytes {
    use base64::Engine;
    use base64::engine::general_purpose::STANDARD;
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&STANDARD.encode(bytes))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<u8>, D::Error> {
        let s = String::deserialize(deserializer)?;
        STANDARD.decode(s.as_bytes()).map_err(serde::de::Error::custom)
    }
}

/// Binary file attachment included on an [`OutboundEmail`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MailAttachment {
    pub filename: String,
    pub content_type: String,
    #[serde(with = "base64_bytes")]
    pub content: Vec<u8>,
}

/// Complete outbound email delivered through a [`Mailer`] implementation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutboundEmail {
    pub kind: EmailKind,
    pub from: String,
    pub to: Vec<String>,
    pub cc: Vec<String>,
    pub bcc: Vec<String>,
    pub reply_to: Option<String>,
    pub subject: String,
    pub text_body: String,
    pub html_body: Option<String>,
    pub headers: BTreeMap<String, String>,
    pub attachments: Vec<MailAttachment>,
}

/// Receipt returned when a transport accepts an outbound email.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MailReceipt {
    pub message_id: String,
}

/// Errors returned by [`Mailer`] configuration or delivery.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum MailError {
    #[error("invalid mail configuration: {0}")]
    Config(String),
    #[error("mail transport not yet implemented: {0}")]
    NotImplemented(String),
    #[error("mail delivery failed: {0}")]
    Transport(String),
    /// Transient / throttling / 5xx error: outbox row stays queued with a backoff.
    #[error("transient mail delivery error ({}): {message}", status.map(|s| s.to_string()).unwrap_or_else(|| "network".into()))]
    Retryable {
        status: Option<u16>,
        code: Option<String>,
        message: String,
        retry_after_secs: Option<u64>,
    },
    /// Permanent 4xx provider rejection: outbox row transitions to `failed`.
    #[error("mail rejected by provider ({status}{}): {message}", code.as_deref().map(|c| format!(" {c}")).unwrap_or_default())]
    Rejected {
        status: u16,
        code: Option<String>,
        message: String,
    },
}

impl MailError {
    /// Returns `true` when the error is transient (throttling, 5xx, network)
    /// and the outbox row should remain queued with a backoff.
    pub fn is_retryable(&self) -> bool {
        matches!(self, MailError::Retryable { .. })
    }

    pub fn retry_after_secs(&self) -> Option<u64> {
        match self {
            MailError::Retryable { retry_after_secs, .. } => *retry_after_secs,
            _ => None,
        }
    }
}

/// Outbound email transport trait used by commands and background senders.
pub trait Mailer: Send + Sync {
    fn send<'a>(&'a self, email: &'a OutboundEmail) -> BoxFuture<'a, Result<MailReceipt, MailError>>;

    fn config(&self) -> &MailConfig;
}

/// In-memory recording mailer for tests and local development.
#[derive(Debug, Clone)]
pub struct RecordingMailer {
    config: MailConfig,
    sent: Arc<Mutex<Vec<OutboundEmail>>>,
    fail_next: Arc<Mutex<Option<MailError>>>,
}

impl Default for RecordingMailer {
    fn default() -> Self {
        Self::new(MailConfig::default())
    }
}

impl RecordingMailer {
    pub fn new(config: MailConfig) -> Self {
        Self {
            config,
            sent: Arc::new(Mutex::new(Vec::new())),
            fail_next: Arc::new(Mutex::new(None)),
        }
    }

    /// Returns a snapshot of every email recorded so far.
    pub fn sent(&self) -> Vec<OutboundEmail> {
        self.sent.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn count(&self) -> usize {
        self.sent.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    pub fn clear(&self) {
        self.sent.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }

    /// Injects a one-shot permanent transport failure for the next [`Mailer::send`] call.
    pub fn fail_next(&self, message: impl Into<String>) {
        *self.fail_next.lock().unwrap_or_else(|e| e.into_inner()) = Some(MailError::Transport(message.into()));
    }

    /// Injects an arbitrary [`MailError`] (e.g. [`MailError::Retryable`] or
    /// [`MailError::Rejected`]) for the next [`Mailer::send`] call.
    pub fn fail_next_error(&self, err: MailError) {
        *self.fail_next.lock().unwrap_or_else(|e| e.into_inner()) = Some(err);
    }
}

impl Mailer for RecordingMailer {
    fn send<'a>(&'a self, email: &'a OutboundEmail) -> BoxFuture<'a, Result<MailReceipt, MailError>> {
        Box::pin(async move {
            if let Some(err) = self.fail_next.lock().unwrap_or_else(|e| e.into_inner()).take() {
                return Err(err);
            }
            self.sent.lock().unwrap_or_else(|e| e.into_inner()).push(email.clone());
            Ok(MailReceipt {
                message_id: format!("recording-{}", Uuid::now_v7()),
            })
        })
    }

    fn config(&self) -> &MailConfig {
        &self.config
    }
}

/// AWS SES v2 transport configuration. Secrets (`secret_access_key` and
/// optional `session_token`) are redacted from [`fmt::Debug`].
#[derive(Clone)]
pub struct SesConfig {
    pub region: String,
    pub access_key_id: String,
    pub secret_access_key: String,
    pub session_token: Option<String>,
    pub endpoint: Option<String>,
}

impl fmt::Debug for SesConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SesConfig")
            .field("region", &self.region)
            .field("access_key_id", &self.access_key_id)
            .field("secret_access_key", &"<redacted>")
            .field("session_token", &self.session_token.as_ref().map(|_| "<redacted>"))
            .field("endpoint", &self.endpoint)
            .finish()
    }
}

/// Live AWS SES v2 `SendEmail` mailer using raw MIME messages and SigV4-signed
/// `reqwest` HTTP requests.
#[derive(Clone)]
pub struct SesMailer {
    mail_config: MailConfig,
    ses_config: SesConfig,
    endpoint_url: Url,
    http: reqwest::Client,
    clock: Clock,
}

impl fmt::Debug for SesMailer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SesMailer")
            .field("mail_config", &self.mail_config)
            .field("ses_config", &self.ses_config)
            .field("endpoint_url", &self.endpoint_url.as_str())
            .finish()
    }
}

impl SesMailer {
    pub fn new(mail_config: MailConfig, ses_config: SesConfig) -> Result<Self, MailError> {
        let region = ses_config.region.trim().to_owned();
        if region.is_empty()
            || !region
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        {
            return Err(MailError::Config("SES region must be a valid AWS region name".into()));
        }
        let access_key_id = ses_config.access_key_id.trim().to_owned();
        if access_key_id.is_empty() {
            return Err(MailError::Config("SES access key ID must not be empty".into()));
        }
        if ses_config.secret_access_key.is_empty() {
            return Err(MailError::Config("SES secret access key must not be empty".into()));
        }
        let session_token = ses_config
            .session_token
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);

        let raw_endpoint = match ses_config.endpoint.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(raw) => raw.trim_end_matches('/').to_owned(),
            None => format!("https://email.{region}.amazonaws.com"),
        };
        let endpoint_url =
            Url::parse(&raw_endpoint).map_err(|e| MailError::Config(format!("invalid SES endpoint URL: {e}")))?;
        if !matches!(endpoint_url.scheme(), "http" | "https") || endpoint_url.host_str().is_none() {
            return Err(MailError::Config(
                "SES endpoint must use http or https with a host".into(),
            ));
        }
        if mail_config.from_email.trim().is_empty() {
            return Err(MailError::Config("mail from_email must not be empty".into()));
        }

        let http = reqwest::Client::builder()
            .timeout(SES_HTTP_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| MailError::Config(format!("failed to build SES HTTP client: {e}")))?;

        Ok(Self {
            mail_config,
            ses_config: SesConfig {
                region,
                access_key_id,
                secret_access_key: ses_config.secret_access_key,
                session_token,
                endpoint: ses_config
                    .endpoint
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned),
            },
            endpoint_url,
            http,
            clock: Arc::new(Utc::now),
        })
    }

    pub fn with_clock(mut self, clock: Clock) -> Self {
        self.clock = clock;
        self
    }

    pub fn region(&self) -> &str {
        &self.ses_config.region
    }

    pub fn endpoint(&self) -> Option<&str> {
        self.ses_config.endpoint.as_deref()
    }

    fn send_email_url(&self) -> Result<(Url, String, String), MailError> {
        let base_path = self.endpoint_url.path().trim_end_matches('/');
        let path = format!("{base_path}{SES_V2_SEND_EMAIL_PATH}");
        let mut url = self.endpoint_url.clone();
        url.set_path(&path);
        url.set_query(None);
        url.set_fragment(None);

        let host_name = url
            .host_str()
            .ok_or_else(|| MailError::Config("SES endpoint URL missing host".into()))?;
        let host = match url.port() {
            Some(p) => format!("{host_name}:{p}"),
            None => host_name.to_owned(),
        };
        Ok((url, host, path))
    }

    async fn send_inner(&self, email: &OutboundEmail) -> Result<MailReceipt, MailError> {
        let mime_msg = MimeMessage {
            from: email.from.clone(),
            to: email.to.clone(),
            cc: email.cc.clone(),
            reply_to: email.reply_to.clone(),
            subject: email.subject.clone(),
            text_body: email.text_body.clone(),
            html_body: email.html_body.clone(),
            headers: email.headers.clone(),
            attachments: email
                .attachments
                .iter()
                .map(|a| MimeAttachment {
                    filename: a.filename.clone(),
                    content_type: a.content_type.clone(),
                    content: a.content.clone(),
                })
                .collect(),
        };

        let raw_mime = build_raw_mime(&mime_msg).map_err(|e| MailError::Rejected {
            status: 400,
            code: Some("InvalidMimeMessage".into()),
            message: e.to_string(),
        })?;
        let envelope_from = extract_envelope_address(&email.from).map_err(|e| MailError::Rejected {
            status: 400,
            code: Some("InvalidFromAddress".into()),
            message: e.to_string(),
        })?;

        let mut destination = json!({
            "ToAddresses": email.to,
        });
        if !email.cc.is_empty() {
            destination["CcAddresses"] = json!(email.cc);
        }
        if !email.bcc.is_empty() {
            destination["BccAddresses"] = json!(email.bcc);
        }

        let mut body_json = json!({
            "FromEmailAddress": envelope_from,
            "Destination": destination,
            "Content": {
                "Raw": {
                    "Data": BASE64_STANDARD.encode(&raw_mime),
                }
            }
        });

        let config_set = email
            .headers
            .get(HEADER_SES_CONFIGURATION_SET)
            .map(String::as_str)
            .or(self.mail_config.ses_configuration_set.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if let Some(cs) = config_set {
            body_json["ConfigurationSetName"] = json!(cs);
        }

        let payload_bytes =
            serde_json::to_vec(&body_json).map_err(|e| MailError::Transport(format!("serialize SES request: {e}")))?;

        let (url, host, canonical_uri) = self.send_email_url()?;
        let now = (self.clock)();
        let signed = sign_request(
            &SigV4Credentials {
                access_key_id: &self.ses_config.access_key_id,
                secret_access_key: &self.ses_config.secret_access_key,
                session_token: self.ses_config.session_token.as_deref(),
                region: &self.ses_config.region,
                service: "ses",
            },
            &SigV4Request {
                method: "POST",
                host: &host,
                canonical_uri: &canonical_uri,
                canonical_query: "",
                content_type: "application/json",
                payload: &payload_bytes,
            },
            now,
        );

        let mut req = self
            .http
            .post(url)
            .header("content-type", "application/json")
            .header("x-amz-date", &signed.amz_date)
            .header("x-amz-content-sha256", &signed.content_sha256)
            .header("authorization", &signed.authorization)
            .body(payload_bytes);
        if let Some(ref token) = signed.session_token {
            req = req.header("x-amz-security-token", token);
        }

        let resp = req.send().await.map_err(|e| MailError::Retryable {
            status: None,
            code: None,
            message: format!("SES HTTP request failed: {e}"),
            retry_after_secs: None,
        })?;

        let status = resp.status().as_u16();
        let aws_err_type = resp
            .headers()
            .get("x-amzn-errortype")
            .and_then(|v| v.to_str().ok())
            .map(|s| s.split(':').next().unwrap_or(s).trim().to_owned())
            .filter(|s| !s.is_empty());
        let retry_after_secs = resp
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.trim().parse::<u64>().ok());

        let resp_body = resp.text().await.unwrap_or_default();

        if (200..300).contains(&status) {
            let parsed: Value = serde_json::from_str(&resp_body).map_err(|e| MailError::Retryable {
                status: Some(status),
                code: Some("InvalidResponse".into()),
                message: format!("invalid JSON from SES: {e}"),
                retry_after_secs: None,
            })?;
            let message_id = parsed
                .get("MessageId")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| MailError::Retryable {
                    status: Some(status),
                    code: Some("MissingMessageId".into()),
                    message: "SES 2xx response omitted MessageId".into(),
                    retry_after_secs: None,
                })?;
            return Ok(MailReceipt {
                message_id: message_id.to_owned(),
            });
        }

        Err(classify_ses_http_error(
            status,
            aws_err_type,
            retry_after_secs,
            &resp_body,
        ))
    }
}

fn classify_ses_http_error(
    status: u16,
    header_code: Option<String>,
    retry_after_secs: Option<u64>,
    body: &str,
) -> MailError {
    let parsed_json = serde_json::from_str::<Value>(body).ok();
    let body_message = parsed_json
        .as_ref()
        .and_then(|v| {
            v.get("message")
                .or_else(|| v.get("Message"))
                .or_else(|| v.get("error"))
                .and_then(Value::as_str)
        })
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let body_code = parsed_json
        .as_ref()
        .and_then(|v| v.get("code").or_else(|| v.get("__type")).and_then(Value::as_str))
        .map(|s| s.split('#').next_back().unwrap_or(s).trim().to_owned())
        .filter(|s| !s.is_empty());

    let code = header_code.or(body_code);
    let message = body_message.unwrap_or_else(|| {
        let trimmed = body.trim();
        if trimmed.is_empty() {
            format!("SES returned HTTP {status}")
        } else {
            trimmed.chars().take(512).collect()
        }
    });

    let is_throttling_code = code.as_deref().is_some_and(|c| {
        matches!(
            c,
            "TooManyRequestsException"
                | "Throttling"
                | "ThrottlingException"
                | "LimitExceededException"
                | "ServiceUnavailableException"
                | "InternalFailure"
        )
    });

    if status == 429 || status >= 500 || is_throttling_code {
        MailError::Retryable {
            status: Some(status),
            code,
            message,
            retry_after_secs,
        }
    } else {
        MailError::Rejected { status, code, message }
    }
}

impl Mailer for SesMailer {
    fn send<'a>(&'a self, email: &'a OutboundEmail) -> BoxFuture<'a, Result<MailReceipt, MailError>> {
        Box::pin(async move { self.send_inner(email).await })
    }

    fn config(&self) -> &MailConfig {
        &self.mail_config
    }
}

/// Mailer used when the server runs in production mode without a real
/// transport. It refuses every send so `invoice.send` reports
/// `email_delivery_failed` and auto-send records `failed` on the invoice,
/// instead of the recording mailer claiming delivery while nothing leaves the
/// process (and keeping every message in memory).
pub struct DisabledMailer {
    config: MailConfig,
}

impl DisabledMailer {
    pub fn new(config: MailConfig) -> Self {
        Self { config }
    }
}

impl Mailer for DisabledMailer {
    fn send<'a>(&'a self, _email: &'a OutboundEmail) -> BoxFuture<'a, Result<MailReceipt, MailError>> {
        Box::pin(async move {
            Err(MailError::NotImplemented(
                "no mail transport is configured on this server; nothing was sent".into(),
            ))
        })
    }

    fn config(&self) -> &MailConfig {
        &self.config
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::extract::State;
    use axum::http::{HeaderMap, StatusCode};
    use axum::response::IntoResponse;
    use axum::routing::post;
    use axum::{Json, Router};
    use chrono::TimeZone;

    fn sample_email() -> OutboundEmail {
        let mut headers = BTreeMap::new();
        headers.insert(
            visibooks_domain::mail::HEADER_INVOICE_ID.into(),
            "01950000-0000-7000-8000-000000000001".into(),
        );
        headers.insert(
            HEADER_SES_CONFIGURATION_SET.into(),
            DEFAULT_SES_CONFIGURATION_SET.into(),
        );
        OutboundEmail {
            kind: EmailKind::InvoicePosted,
            from: "Café Northwind via VisiBooks <hello@visibooks.app>".into(),
            to: vec!["billing@example.test".into()],
            cc: vec!["ap@example.test".into()],
            bcc: vec!["audit-bcc@example.test".into()],
            reply_to: Some("support@example.test".into()),
            subject: "Invoice INV-00001 from Café Northwind".into(),
            text_body: "Invoice body".into(),
            html_body: Some("<p>Invoice body</p>".into()),
            headers,
            attachments: vec![MailAttachment {
                filename: "INV-00001.pdf".into(),
                content_type: "application/pdf".into(),
                content: b"%PDF-1.4\nfake-pdf-bytes".to_vec(),
            }],
        }
    }

    #[tokio::test]
    async fn recording_mailer_records_and_supports_failure_injection() {
        let mailer = RecordingMailer::default();
        assert_eq!(mailer.count(), 0);

        let receipt = mailer.send(&sample_email()).await.unwrap();
        assert!(receipt.message_id.starts_with("recording-"));
        assert_eq!(mailer.count(), 1);
        assert_eq!(mailer.sent()[0].subject, "Invoice INV-00001 from Café Northwind");

        mailer.fail_next("simulated smtp timeout");
        let err = mailer.send(&sample_email()).await.unwrap_err();
        assert_eq!(err, MailError::Transport("simulated smtp timeout".into()));
        assert_eq!(mailer.count(), 1);

        mailer.send(&sample_email()).await.unwrap();
        assert_eq!(mailer.count(), 2);

        mailer.clear();
        assert_eq!(mailer.count(), 0);
    }

    type CapturedSesRequest = (BTreeMap<String, String>, Value);

    #[derive(Clone)]
    struct FakeSesResponse {
        status: StatusCode,
        err_type: Option<&'static str>,
        retry_after: Option<&'static str>,
        body: Value,
    }

    #[derive(Clone)]
    struct FakeSesState {
        next_response: Arc<Mutex<FakeSesResponse>>,
        captured: Arc<Mutex<Vec<CapturedSesRequest>>>,
    }

    async fn fake_ses_handler(
        State(st): State<FakeSesState>,
        headers: HeaderMap,
        Json(body): Json<Value>,
    ) -> impl IntoResponse {
        let hdrs: BTreeMap<String, String> = headers
            .iter()
            .filter_map(|(k, v)| v.to_str().ok().map(|s| (k.as_str().to_owned(), s.to_owned())))
            .collect();
        st.captured.lock().unwrap().push((hdrs, body));
        let next = st.next_response.lock().unwrap().clone();
        let mut resp = (next.status, Json(next.body)).into_response();
        if let Some(et) = next.err_type {
            resp.headers_mut().insert("x-amzn-errortype", et.parse().unwrap());
        }
        if let Some(ra) = next.retry_after {
            resp.headers_mut().insert("retry-after", ra.parse().unwrap());
        }
        resp
    }

    #[tokio::test]
    async fn ses_mailer_validates_config_redacts_secrets_signs_sigv4_and_classifies_errors() {
        let secret = "super-secret-ses-key-never-log";
        let session_tok = "super-secret-session-token-never-log";
        let cfg = SesConfig {
            region: "us-east-1".into(),
            access_key_id: "AKIAEXAMPLE".into(),
            secret_access_key: secret.into(),
            session_token: Some(session_tok.into()),
            endpoint: Some("https://email.us-east-1.amazonaws.com".into()),
        };
        let cfg_debug = format!("{cfg:?}");
        assert!(!cfg_debug.contains(secret));
        assert!(!cfg_debug.contains(session_tok));

        // Rejects empty region or bad endpoint.
        assert!(
            SesMailer::new(
                MailConfig::default(),
                SesConfig {
                    region: "".into(),
                    access_key_id: "k".into(),
                    secret_access_key: "s".into(),
                    session_token: None,
                    endpoint: None,
                },
            )
            .is_err()
        );
        assert!(
            SesMailer::new(
                MailConfig::default(),
                SesConfig {
                    region: "us-east-1".into(),
                    access_key_id: "k".into(),
                    secret_access_key: "s".into(),
                    session_token: None,
                    endpoint: Some("ftp://bad.example".into()),
                },
            )
            .is_err()
        );

        // Start a local fake SES v2 HTTP server (no external network).
        let state = FakeSesState {
            next_response: Arc::new(Mutex::new(FakeSesResponse {
                status: StatusCode::OK,
                err_type: None,
                retry_after: None,
                body: json!({ "MessageId": "01000195-ses-fake-0001" }),
            })),
            captured: Arc::new(Mutex::new(Vec::new())),
        };
        let app = Router::new()
            .route("/v2/email/outbound-emails", post(fake_ses_handler))
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_task = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let fixed_now = Utc.with_ymd_and_hms(2026, 3, 15, 14, 0, 0).unwrap();
        let mailer = SesMailer::new(
            MailConfig::default(),
            SesConfig {
                region: "us-east-1".into(),
                access_key_id: "AKIAEXAMPLE".into(),
                secret_access_key: secret.into(),
                session_token: Some(session_tok.into()),
                endpoint: Some(format!("http://{addr}")),
            },
        )
        .unwrap()
        .with_clock(Arc::new(move || fixed_now));

        assert!(!format!("{mailer:?}").contains(secret));
        assert!(!format!("{mailer:?}").contains(session_tok));
        assert_eq!(mailer.region(), "us-east-1");

        // 1. Success -> returns SES MessageId, sends valid SigV4 + raw MIME without leaking Bcc.
        let receipt = mailer.send(&sample_email()).await.unwrap();
        assert_eq!(receipt.message_id, "01000195-ses-fake-0001");

        {
            let captured = state.captured.lock().unwrap();
            assert_eq!(captured.len(), 1);
            let (hdrs, body) = &captured[0];
            assert_eq!(hdrs.get("x-amz-date").map(String::as_str), Some("20260315T140000Z"));
            assert_eq!(hdrs.get("x-amz-security-token").map(String::as_str), Some(session_tok));
            let auth = hdrs.get("authorization").unwrap();
            assert!(auth.starts_with("AWS4-HMAC-SHA256 Credential=AKIAEXAMPLE/20260315/us-east-1/ses/aws4_request,"));
            assert_eq!(body["FromEmailAddress"], "hello@visibooks.app");
            assert_eq!(body["Destination"]["ToAddresses"], json!(["billing@example.test"]));
            assert_eq!(body["Destination"]["CcAddresses"], json!(["ap@example.test"]));
            assert_eq!(body["Destination"]["BccAddresses"], json!(["audit-bcc@example.test"]));
            assert_eq!(body["ConfigurationSetName"], DEFAULT_SES_CONFIGURATION_SET);

            let raw_b64 = body["Content"]["Raw"]["Data"].as_str().unwrap();
            let raw_mime = String::from_utf8(BASE64_STANDARD.decode(raw_b64).unwrap()).unwrap();
            assert!(raw_mime.contains("X-VisiBooks-Invoice-Id: 01950000-0000-7000-8000-000000000001"));
            assert!(raw_mime.contains("X-SES-CONFIGURATION-SET: visibooks-invoice-tracking"));
            assert!(raw_mime.contains("=?UTF-8?B?"));
            assert!(
                !raw_mime.contains("audit-bcc@example.test"),
                "Bcc must never appear in raw MIME"
            );
        }

        // 2. 429 Throttling with Retry-After -> Retryable with retry_after_secs.
        *state.next_response.lock().unwrap() = FakeSesResponse {
            status: StatusCode::TOO_MANY_REQUESTS,
            err_type: Some("TooManyRequestsException"),
            retry_after: Some("45"),
            body: json!({ "message": "Maximum sending rate exceeded." }),
        };
        let err = mailer.send(&sample_email()).await.unwrap_err();
        assert!(err.is_retryable());
        assert_eq!(err.retry_after_secs(), Some(45));

        // 3. 503 Service Unavailable -> Retryable.
        *state.next_response.lock().unwrap() = FakeSesResponse {
            status: StatusCode::SERVICE_UNAVAILABLE,
            err_type: Some("ServiceUnavailableException"),
            retry_after: None,
            body: json!({ "message": "Temporary SES outage" }),
        };
        let err = mailer.send(&sample_email()).await.unwrap_err();
        assert!(err.is_retryable());

        // 4. 400 MessageRejected -> Permanent Rejected (NOT retryable).
        *state.next_response.lock().unwrap() = FakeSesResponse {
            status: StatusCode::BAD_REQUEST,
            err_type: Some("MessageRejected"),
            retry_after: None,
            body: json!({ "message": "Email address is not verified." }),
        };
        let err = mailer.send(&sample_email()).await.unwrap_err();
        assert!(!err.is_retryable());
        assert!(matches!(
            err,
            MailError::Rejected {
                status: 400,
                code: Some(ref c),
                ..
            } if c == "MessageRejected"
        ));

        server_task.abort();
    }
}
