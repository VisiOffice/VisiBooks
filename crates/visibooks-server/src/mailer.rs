//! Outbound email transport abstraction.
//!
//! Two implementations are provided:
//! - [`RecordingMailer`]: records every sent email in memory for tests and
//!   local development (default).
//! - [`SesMailer`]: configuration-only stub behind `SEAM(#72-ses)` for AWS SES.
//!   Live sending is intentionally not wired in #72.

use std::collections::BTreeMap;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use url::Url;
use uuid::Uuid;
use visibooks_domain::mail::{DEFAULT_FROM_EMAIL, DEFAULT_SES_CONFIGURATION_SET, EmailKind};

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Static mail rendering and sender configuration shared across outbound emails.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MailConfig {
    /// Sender email address used in `From` headers (e.g. `hello@visibooks.app`).
    pub from_email: String,
    /// Public API origin for public invoice view/pay links (`SEAM(#78)`).
    pub public_origin: String,
    /// Frontend app origin for authenticated fallback links.
    pub app_origin: String,
    /// Optional SES configuration set header value (`SEAM(#72-ses)`, `SEAM(#78)`).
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

/// Binary file attachment included on an [`OutboundEmail`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MailAttachment {
    pub filename: String,
    pub content_type: String,
    pub content: Vec<u8>,
}

/// Complete outbound email delivered through a [`Mailer`] implementation.
#[derive(Debug, Clone, PartialEq, Eq)]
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
    fail_next: Arc<Mutex<Option<String>>>,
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

    /// Injects a one-shot transport failure for the next [`Mailer::send`] call.
    pub fn fail_next(&self, message: impl Into<String>) {
        *self.fail_next.lock().unwrap_or_else(|e| e.into_inner()) = Some(message.into());
    }
}

impl Mailer for RecordingMailer {
    fn send<'a>(&'a self, email: &'a OutboundEmail) -> BoxFuture<'a, Result<MailReceipt, MailError>> {
        Box::pin(async move {
            if let Some(msg) = self.fail_next.lock().unwrap_or_else(|e| e.into_inner()).take() {
                return Err(MailError::Transport(msg));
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

/// SEAM(#72-ses): AWS SES transport configuration (configuration only; no live
/// sending in #72). Credentials are redacted from [`fmt::Debug`].
#[derive(Clone)]
pub struct SesConfig {
    pub region: String,
    pub access_key_id: String,
    pub secret_access_key: String,
    pub endpoint: Option<String>,
}

impl fmt::Debug for SesConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SesConfig")
            .field("region", &self.region)
            .field("access_key_id", &self.access_key_id)
            .field("secret_access_key", &"<redacted>")
            .field("endpoint", &self.endpoint)
            .finish()
    }
}

/// SEAM(#72-ses): AWS SES mailer placeholder. Validates SES configuration and
/// redacts secrets, but intentionally refuses live sends until the SES MIME /
/// SigV4 transport PR lands.
#[derive(Clone)]
pub struct SesMailer {
    mail_config: MailConfig,
    ses_config: SesConfig,
}

impl fmt::Debug for SesMailer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SesMailer")
            .field("mail_config", &self.mail_config)
            .field("ses_config", &self.ses_config)
            .finish()
    }
}

impl SesMailer {
    pub fn new(mail_config: MailConfig, ses_config: SesConfig) -> Result<Self, MailError> {
        let region = ses_config.region.trim().to_owned();
        if region.is_empty() {
            return Err(MailError::Config("SES region must not be empty".into()));
        }
        let access_key_id = ses_config.access_key_id.trim().to_owned();
        if access_key_id.is_empty() {
            return Err(MailError::Config("SES access key ID must not be empty".into()));
        }
        if ses_config.secret_access_key.is_empty() {
            return Err(MailError::Config("SES secret access key must not be empty".into()));
        }
        let endpoint = match ses_config.endpoint.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(raw) => {
                let parsed =
                    Url::parse(raw).map_err(|e| MailError::Config(format!("invalid SES endpoint URL: {e}")))?;
                if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
                    return Err(MailError::Config(
                        "SES endpoint must use http or https with a host".into(),
                    ));
                }
                Some(raw.to_owned())
            }
            None => None,
        };
        if mail_config.from_email.trim().is_empty() {
            return Err(MailError::Config("mail from_email must not be empty".into()));
        }

        Ok(Self {
            mail_config,
            ses_config: SesConfig {
                region,
                access_key_id,
                secret_access_key: ses_config.secret_access_key,
                endpoint,
            },
        })
    }

    pub fn region(&self) -> &str {
        &self.ses_config.region
    }

    pub fn endpoint(&self) -> Option<&str> {
        self.ses_config.endpoint.as_deref()
    }
}

impl Mailer for SesMailer {
    fn send<'a>(&'a self, _email: &'a OutboundEmail) -> BoxFuture<'a, Result<MailReceipt, MailError>> {
        Box::pin(async move {
            // SEAM(#72-ses): Build raw MIME message (including PDF attachments
            // and X-VisiBooks-Invoice-Id / X-SES-CONFIGURATION-SET headers) and
            // submit via AWS SESv2 SendEmail (SigV4 signed).
            Err(MailError::NotImplemented(
                "SEAM(#72-ses): live AWS SES transport is not wired yet; configure --mail-backend=recording for dev/test"
                    .into(),
            ))
        })
    }

    fn config(&self) -> &MailConfig {
        &self.mail_config
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_email() -> OutboundEmail {
        OutboundEmail {
            kind: EmailKind::InvoicePosted,
            from: "Acme via VisiBooks <hello@visibooks.app>".into(),
            to: vec!["billing@example.test".into()],
            cc: Vec::new(),
            bcc: Vec::new(),
            reply_to: None,
            subject: "Invoice INV-00001 from Acme".into(),
            text_body: "Invoice body".into(),
            html_body: Some("<p>Invoice body</p>".into()),
            headers: BTreeMap::new(),
            attachments: Vec::new(),
        }
    }

    #[tokio::test]
    async fn recording_mailer_records_and_supports_failure_injection() {
        let mailer = RecordingMailer::default();
        assert_eq!(mailer.count(), 0);

        let receipt = mailer.send(&sample_email()).await.unwrap();
        assert!(receipt.message_id.starts_with("recording-"));
        assert_eq!(mailer.count(), 1);
        assert_eq!(mailer.sent()[0].subject, "Invoice INV-00001 from Acme");

        mailer.fail_next("simulated smtp timeout");
        let err = mailer.send(&sample_email()).await.unwrap_err();
        assert_eq!(err, MailError::Transport("simulated smtp timeout".into()));
        assert_eq!(mailer.count(), 1);

        // Next call succeeds after one-shot failure is consumed.
        mailer.send(&sample_email()).await.unwrap();
        assert_eq!(mailer.count(), 2);

        mailer.clear();
        assert_eq!(mailer.count(), 0);
    }

    #[tokio::test]
    async fn ses_mailer_validates_config_redacts_secrets_and_stops_at_seam() {
        let secret = "super-secret-ses-key-never-log";
        let cfg = SesConfig {
            region: "us-east-1".into(),
            access_key_id: "AKIAEXAMPLE".into(),
            secret_access_key: secret.into(),
            endpoint: Some("https://email.us-east-1.amazonaws.com".into()),
        };
        assert!(!format!("{cfg:?}").contains(secret));

        let mailer = SesMailer::new(MailConfig::default(), cfg).unwrap();
        assert!(!format!("{mailer:?}").contains(secret));
        assert_eq!(mailer.region(), "us-east-1");

        let err = mailer.send(&sample_email()).await.unwrap_err();
        assert!(matches!(err, MailError::NotImplemented(ref msg) if msg.contains("SEAM(#72-ses)")));

        // Rejects empty region or bad endpoint.
        assert!(
            SesMailer::new(
                MailConfig::default(),
                SesConfig {
                    region: "".into(),
                    access_key_id: "k".into(),
                    secret_access_key: "s".into(),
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
                    endpoint: Some("ftp://bad.example".into()),
                },
            )
            .is_err()
        );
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
