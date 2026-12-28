//! Verified AWS SNS webhook endpoint (`POST /webhooks/ses`) for AWS SES
//! delivery, bounce, complaint, open, click, and reject notifications.
//!
//! Security properties:
//! - Every SNS message (`SubscriptionConfirmation`, `Notification`,
//!   `UnsubscribeConfirmation`) MUST have a valid `SigningCertURL` on an HTTPS
//!   `sns.<region>.amazonaws.com` host (no HTTP, no other domain, no custom
//!   port, no userinfo, no redirects).
//! - The X.509 PEM certificate's validity window (`notBefore <= now <= notAfter`)
//!   is checked against the server clock, and the RSA PKCS#1 v1.5 signature
//!   (`SignatureVersion: "1"` SHA-1 or `"2"` SHA-256) is cryptographically
//!   verified over the canonical SNS string-to-sign BEFORE any confirmation
//!   call or database write.
//! - `SubscribeURL` is likewise restricted to HTTPS `sns.<region>.amazonaws.com`
//!   with redirects disabled.
//! - Optional `allowed_topic_arns` pins the expected SNS topic ARN(s).
//! - Installation-wide bounce/complaint suppression only applies when either
//!   the SES `messageId` matches an `email_outbox` row sent by this VisiBooks
//!   instance OR `allowed_topic_arns` is explicitly pinned, preventing an
//!   attacker's own AWS SNS topic from suppressing arbitrary recipients.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use axum::Json;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use chrono::{DateTime, TimeZone, Utc};
use der::asn1::{GeneralizedTime, UtcTime};
use der::{AnyRef, Decode, Reader, SliceReader, Tag, TagNumber};
use serde_json::{Value, json};
use spki::{ObjectIdentifier, SubjectPublicKeyInfoRef};
use sqlx::Row;
use visibooks_domain::mail::{EmailKind, HEADER_STATEMENT_SEND_EVENT_ID};
use visibooks_domain::ses_sns::{
    SesEventNotification, SnsEnvelope, SnsSignatureAlgorithm, validate_sns_cert_url, validate_sns_subscribe_url,
};
use visibooks_store::events::{self, ActorKind, NewEvent};
use visibooks_store::{invoices, mail as mail_store};

use crate::AppState;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

pub const SES_WEBHOOK_PATH: &str = "/webhooks/ses";
pub const MAX_SES_WEBHOOK_BODY_BYTES: usize = 512 * 1024;
const MAX_CERT_BODY_BYTES: usize = 64 * 1024;
const MAX_CACHED_CERTS: usize = 32;
const SNS_HTTP_TIMEOUT: Duration = Duration::from_secs(10);

/// `rsaEncryption` OID (`1.2.840.113549.1.1.1`).
const OID_RSA_ENCRYPTION: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.2.840.113549.1.1.1");

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SnsHttpError {
    #[error("invalid SNS URL: {0}")]
    InvalidUrl(String),
    #[error("SNS HTTP request failed: {0}")]
    Request(String),
    #[error("SNS endpoint returned unexpected HTTP status {status}")]
    UnexpectedStatus { status: u16 },
    #[error("SNS signing certificate response exceeded size limit")]
    CertTooLarge,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SnsVerifyError {
    #[error("invalid PEM certificate: {0}")]
    InvalidPem(String),
    #[error("invalid X.509 certificate: {0}")]
    InvalidCert(String),
    #[error("signing certificate is not valid at current time")]
    CertExpiredOrNotYetValid,
    #[error("unsupported public key algorithm (expected rsaEncryption)")]
    UnsupportedKeyAlgorithm,
    #[error("invalid base64 signature")]
    InvalidSignatureEncoding,
    #[error("SNS signature verification failed")]
    SignatureMismatch,
}

/// Trait seam for fetching AWS SNS signing certificates and confirming SNS
/// subscriptions without real network calls in tests.
pub trait SnsHttpClient: Send + Sync {
    fn fetch_signing_cert<'a>(&'a self, cert_url: &'a str) -> BoxFuture<'a, Result<String, SnsHttpError>>;

    fn confirm_subscription<'a>(&'a self, subscribe_url: &'a str) -> BoxFuture<'a, Result<(), SnsHttpError>>;
}

/// Production [`SnsHttpClient`] backed by `reqwest` with redirects disabled
/// and an in-memory bounded cache of fetched signing certificates.
pub struct ReqwestSnsHttpClient {
    http: reqwest::Client,
    cert_cache: RwLock<HashMap<String, String>>,
}

impl Default for ReqwestSnsHttpClient {
    fn default() -> Self {
        Self::new()
    }
}

impl ReqwestSnsHttpClient {
    pub fn new() -> Self {
        let http = reqwest::Client::builder()
            .timeout(SNS_HTTP_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("build SNS reqwest client");
        Self {
            http,
            cert_cache: RwLock::new(HashMap::new()),
        }
    }
}

impl SnsHttpClient for ReqwestSnsHttpClient {
    fn fetch_signing_cert<'a>(&'a self, cert_url: &'a str) -> BoxFuture<'a, Result<String, SnsHttpError>> {
        Box::pin(async move {
            let validated = validate_sns_cert_url(cert_url).map_err(|e| SnsHttpError::InvalidUrl(e.to_string()))?;
            let key = validated.as_str().to_owned();

            if let Some(cached) = self
                .cert_cache
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .get(&key)
                .cloned()
            {
                return Ok(cached);
            }

            let resp = self
                .http
                .get(validated)
                .send()
                .await
                .map_err(|e| SnsHttpError::Request(e.to_string()))?;
            let status = resp.status().as_u16();
            if status != 200 {
                return Err(SnsHttpError::UnexpectedStatus { status });
            }
            if resp.content_length().is_some_and(|n| n as usize > MAX_CERT_BODY_BYTES) {
                return Err(SnsHttpError::CertTooLarge);
            }
            let bytes = resp.bytes().await.map_err(|e| SnsHttpError::Request(e.to_string()))?;
            if bytes.len() > MAX_CERT_BODY_BYTES {
                return Err(SnsHttpError::CertTooLarge);
            }
            let pem = String::from_utf8(bytes.to_vec())
                .map_err(|e| SnsHttpError::Request(format!("non-UTF-8 certificate body: {e}")))?;

            let mut cache = self.cert_cache.write().unwrap_or_else(|e| e.into_inner());
            if cache.len() >= MAX_CACHED_CERTS {
                cache.clear();
            }
            cache.insert(key, pem.clone());
            Ok(pem)
        })
    }

    fn confirm_subscription<'a>(&'a self, subscribe_url: &'a str) -> BoxFuture<'a, Result<(), SnsHttpError>> {
        Box::pin(async move {
            let validated =
                validate_sns_subscribe_url(subscribe_url).map_err(|e| SnsHttpError::InvalidUrl(e.to_string()))?;
            let resp = self
                .http
                .get(validated)
                .send()
                .await
                .map_err(|e| SnsHttpError::Request(e.to_string()))?;
            let status = resp.status().as_u16();
            if !(200..300).contains(&status) {
                return Err(SnsHttpError::UnexpectedStatus { status });
            }
            Ok(())
        })
    }
}

/// Pure in-memory fake [`SnsHttpClient`] for unit and integration tests.
#[derive(Default)]
pub struct FakeSnsHttpClient {
    certs: Mutex<HashMap<String, String>>,
    confirmed_urls: Mutex<Vec<String>>,
}

impl FakeSnsHttpClient {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert_cert(&self, url: impl Into<String>, pem: impl Into<String>) {
        self.certs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(url.into(), pem.into());
    }

    pub fn confirmed_urls(&self) -> Vec<String> {
        self.confirmed_urls.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

impl SnsHttpClient for FakeSnsHttpClient {
    fn fetch_signing_cert<'a>(&'a self, cert_url: &'a str) -> BoxFuture<'a, Result<String, SnsHttpError>> {
        Box::pin(async move {
            let validated = validate_sns_cert_url(cert_url).map_err(|e| SnsHttpError::InvalidUrl(e.to_string()))?;
            self.certs
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(validated.as_str())
                .cloned()
                .ok_or(SnsHttpError::UnexpectedStatus { status: 404 })
        })
    }

    fn confirm_subscription<'a>(&'a self, subscribe_url: &'a str) -> BoxFuture<'a, Result<(), SnsHttpError>> {
        Box::pin(async move {
            let validated =
                validate_sns_subscribe_url(subscribe_url).map_err(|e| SnsHttpError::InvalidUrl(e.to_string()))?;
            self.confirmed_urls
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(validated.to_string());
            Ok(())
        })
    }
}

/// [`SnsHttpClient`] used when `VISIBOOKS_OUTBOUND=off`.
///
/// Never constructs a `reqwest::Client` and refuses certificate fetches and
/// SNS subscription confirmations without making any network calls.
#[derive(Debug, Default, Clone, Copy)]
pub struct DisabledSnsHttpClient;

impl SnsHttpClient for DisabledSnsHttpClient {
    fn fetch_signing_cert<'a>(&'a self, _cert_url: &'a str) -> BoxFuture<'a, Result<String, SnsHttpError>> {
        Box::pin(async {
            Err(SnsHttpError::Request(
                "outbound network delivery is disabled (VISIBOOKS_OUTBOUND=off)".into(),
            ))
        })
    }

    fn confirm_subscription<'a>(&'a self, _subscribe_url: &'a str) -> BoxFuture<'a, Result<(), SnsHttpError>> {
        Box::pin(async {
            Err(SnsHttpError::Request(
                "outbound network delivery is disabled (VISIBOOKS_OUTBOUND=off)".into(),
            ))
        })
    }
}

/// Configuration for the inbound SES SNS webhook endpoint.
#[derive(Clone)]
pub struct SesWebhookConfig {
    pub sns_client: Arc<dyn SnsHttpClient>,
    /// Optional allowlist of AWS SNS Topic ARNs permitted to post events.
    pub allowed_topic_arns: Vec<String>,
}

impl SesWebhookConfig {
    /// Returns a configuration whose SNS HTTP client never touches the network.
    pub fn disabled() -> Self {
        Self {
            sns_client: Arc::new(DisabledSnsHttpClient),
            allowed_topic_arns: Vec::new(),
        }
    }
}

impl Default for SesWebhookConfig {
    fn default() -> Self {
        Self::disabled()
    }
}

// ── X.509 PEM Parsing & RSA Signature Verification ────────────────────────────

struct ParsedCert {
    not_before: DateTime<Utc>,
    not_after: DateTime<Utc>,
    rsa_public_key_der: Vec<u8>,
}

fn decode_pem_certificate(pem: &str) -> Result<Vec<u8>, SnsVerifyError> {
    const BEGIN: &str = "-----BEGIN CERTIFICATE-----";
    const END: &str = "-----END CERTIFICATE-----";
    let start = pem
        .find(BEGIN)
        .ok_or_else(|| SnsVerifyError::InvalidPem("missing BEGIN CERTIFICATE header".into()))?;
    let after_begin = &pem[start + BEGIN.len()..];
    let end = after_begin
        .find(END)
        .ok_or_else(|| SnsVerifyError::InvalidPem("missing END CERTIFICATE footer".into()))?;
    let body: String = after_begin[..end].chars().filter(|c| !c.is_whitespace()).collect();
    BASE64_STANDARD
        .decode(body.as_bytes())
        .map_err(|e| SnsVerifyError::InvalidPem(format!("invalid base64: {e}")))
}

fn decode_x509_time<'a, R: Reader<'a>>(reader: &mut R) -> Result<DateTime<Utc>, SnsVerifyError> {
    let header = reader
        .peek_header()
        .map_err(|e| SnsVerifyError::InvalidCert(format!("validity time header: {e}")))?;
    let unix_secs: i64 = match header.tag {
        Tag::UtcTime => {
            let t =
                UtcTime::decode(reader).map_err(|e| SnsVerifyError::InvalidCert(format!("invalid UTCTime: {e}")))?;
            i64::try_from(t.to_unix_duration().as_secs())
                .map_err(|_| SnsVerifyError::InvalidCert("UTCTime overflow".into()))?
        }
        Tag::GeneralizedTime => {
            let t = GeneralizedTime::decode(reader)
                .map_err(|e| SnsVerifyError::InvalidCert(format!("invalid GeneralizedTime: {e}")))?;
            i64::try_from(t.to_unix_duration().as_secs())
                .map_err(|_| SnsVerifyError::InvalidCert("GeneralizedTime overflow".into()))?
        }
        other => {
            return Err(SnsVerifyError::InvalidCert(format!(
                "unexpected ASN.1 tag for validity time: {other}"
            )));
        }
    };
    Utc.timestamp_opt(unix_secs, 0)
        .single()
        .ok_or_else(|| SnsVerifyError::InvalidCert("out-of-range X.509 timestamp".into()))
}

fn parse_x509_rsa_cert(pem: &str) -> Result<ParsedCert, SnsVerifyError> {
    let der_bytes = decode_pem_certificate(pem)?;
    let mut reader = SliceReader::new(&der_bytes).map_err(|e| SnsVerifyError::InvalidCert(e.to_string()))?;

    // Certificate ::= SEQUENCE { tbsCertificate, signatureAlgorithm, signatureValue }
    reader
        .sequence(|cert| {
            // TBSCertificate ::= SEQUENCE { version [0] OPTIONAL, serialNumber, signature, issuer, validity, subject, subjectPublicKeyInfo, ... }
            let parsed = cert.sequence(|tbs| {
                if let Ok(hdr) = tbs.peek_header()
                    && hdr.tag
                        == (Tag::ContextSpecific {
                            number: TagNumber::N0,
                            constructed: true,
                        })
                {
                    let _version: AnyRef<'_> = tbs.decode()?;
                }
                let _serial: AnyRef<'_> = tbs.decode()?;
                let _sig_alg: AnyRef<'_> = tbs.decode()?;
                let _issuer: AnyRef<'_> = tbs.decode()?;
                let (not_before, not_after) = tbs.sequence(|val| {
                    let nb = decode_x509_time(val).map_err(|_| der::ErrorKind::Value { tag: Tag::UtcTime })?;
                    let na = decode_x509_time(val).map_err(|_| der::ErrorKind::Value { tag: Tag::UtcTime })?;
                    Ok((nb, na))
                })?;
                let _subject: AnyRef<'_> = tbs.decode()?;
                let spki: SubjectPublicKeyInfoRef<'_> = tbs.decode()?;
                // Drain any optional extensions/unique IDs remaining in TBSCertificate.
                while !tbs.is_finished() {
                    let _ext: AnyRef<'_> = tbs.decode()?;
                }
                Ok((
                    not_before,
                    not_after,
                    spki.algorithm.oid,
                    spki.subject_public_key.raw_bytes().to_vec(),
                ))
            })?;
            // Drain outer signatureAlgorithm and signatureValue.
            while !cert.is_finished() {
                let _rest: AnyRef<'_> = cert.decode()?;
            }
            Ok(parsed)
        })
        .map_err(|e| SnsVerifyError::InvalidCert(e.to_string()))
        .and_then(|(not_before, not_after, oid, rsa_public_key_der)| {
            if oid != OID_RSA_ENCRYPTION {
                return Err(SnsVerifyError::UnsupportedKeyAlgorithm);
            }
            Ok(ParsedCert {
                not_before,
                not_after,
                rsa_public_key_der,
            })
        })
}

/// Cryptographically verifies an SNS message signature against an X.509 PEM
/// certificate and checks the certificate validity window against `now`.
pub fn verify_sns_signature(
    pem_cert: &str,
    canonical_string: &str,
    signature_b64: &str,
    algorithm: SnsSignatureAlgorithm,
    now: DateTime<Utc>,
) -> Result<(), SnsVerifyError> {
    let cert = parse_x509_rsa_cert(pem_cert)?;
    if now < cert.not_before || now > cert.not_after {
        return Err(SnsVerifyError::CertExpiredOrNotYetValid);
    }

    let sig_bytes = BASE64_STANDARD
        .decode(signature_b64.trim().as_bytes())
        .map_err(|_| SnsVerifyError::InvalidSignatureEncoding)?;

    let alg: &'static dyn ring::signature::VerificationAlgorithm = match algorithm {
        SnsSignatureAlgorithm::Sha1WithRsa => &ring::signature::RSA_PKCS1_1024_8192_SHA1_FOR_LEGACY_USE_ONLY,
        SnsSignatureAlgorithm::Sha256WithRsa => &ring::signature::RSA_PKCS1_2048_8192_SHA256,
    };
    let pubkey = ring::signature::UnparsedPublicKey::new(alg, &cert.rsa_public_key_der);
    pubkey
        .verify(canonical_string.as_bytes(), &sig_bytes)
        .map_err(|_| SnsVerifyError::SignatureMismatch)
}

// ── Axum Webhook Handler ──────────────────────────────────────────────────────

pub async fn handle_webhook(State(state): State<AppState>, body: Bytes) -> Response {
    let envelope: SnsEnvelope = match serde_json::from_slice(&body) {
        Ok(env) => env,
        Err(err) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": { "code": "invalid_payload", "message": format!("invalid SNS JSON: {err}") } })),
            )
                .into_response();
        }
    };

    if let Err(err) = validate_sns_cert_url(&envelope.signing_cert_url) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": { "code": "invalid_signing_cert_url", "message": err.to_string() } })),
        )
            .into_response();
    }

    let algorithm = match envelope.signature_algorithm() {
        Ok(a) => a,
        Err(err) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": { "code": "invalid_signature_version", "message": err.to_string() } })),
            )
                .into_response();
        }
    };

    let canonical = match envelope.canonical_string_to_sign() {
        Ok(s) => s,
        Err(err) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": { "code": "invalid_sns_message", "message": err.to_string() } })),
            )
                .into_response();
        }
    };

    let allowed_topics = &state.ses_webhook.allowed_topic_arns;
    if !allowed_topics.is_empty() && !allowed_topics.iter().any(|t| t == &envelope.topic_arn) {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({ "error": { "code": "untrusted_topic", "message": "SNS TopicArn is not allowed" } })),
        )
            .into_response();
    }

    let pem_cert = match state
        .ses_webhook
        .sns_client
        .fetch_signing_cert(&envelope.signing_cert_url)
        .await
    {
        Ok(pem) => pem,
        Err(err) => {
            tracing::warn!(error = %err, "failed to fetch SNS signing certificate");
            return (
                StatusCode::BAD_GATEWAY,
                Json(json!({ "error": { "code": "cert_fetch_failed", "message": "failed to fetch SNS signing certificate" } })),
            )
                .into_response();
        }
    };

    let now = (state.clock)();
    if let Err(err) = verify_sns_signature(&pem_cert, &canonical, &envelope.signature, algorithm, now) {
        tracing::warn!(error = %err, message_id = %envelope.message_id, "rejected SNS webhook with invalid signature");
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": { "code": "invalid_signature", "message": err.to_string() } })),
        )
            .into_response();
    }

    match envelope.message_type.as_str() {
        "SubscriptionConfirmation" => {
            let Some(ref subscribe_url) = envelope.subscribe_url else {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "error": { "code": "missing_subscribe_url", "message": "missing SubscribeURL" } })),
                )
                    .into_response();
            };
            if let Err(err) = validate_sns_subscribe_url(subscribe_url) {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "error": { "code": "invalid_subscribe_url", "message": err.to_string() } })),
                )
                    .into_response();
            }
            if let Err(err) = state.ses_webhook.sns_client.confirm_subscription(subscribe_url).await {
                tracing::error!(error = %err, topic_arn = %envelope.topic_arn, "failed to confirm SNS subscription");
                return (
                    StatusCode::BAD_GATEWAY,
                    Json(json!({ "error": { "code": "confirm_failed", "message": "failed to confirm SNS subscription" } })),
                )
                    .into_response();
            }
            tracing::info!(topic_arn = %envelope.topic_arn, "confirmed AWS SES SNS subscription");
            (
                StatusCode::OK,
                Json(json!({
                    "ok": true,
                    "type": "SubscriptionConfirmation",
                    "confirmed": true,
                    "topic_arn": envelope.topic_arn,
                })),
            )
                .into_response()
        }
        "UnsubscribeConfirmation" => (
            StatusCode::OK,
            Json(json!({
                "ok": true,
                "type": "UnsubscribeConfirmation",
                "topic_arn": envelope.topic_arn,
            })),
        )
            .into_response(),
        "Notification" => handle_ses_notification(&state, &envelope, now).await,
        _ => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": { "code": "unsupported_type", "message": "unsupported SNS message type" } })),
        )
            .into_response(),
    }
}

async fn handle_ses_notification(state: &AppState, envelope: &SnsEnvelope, now: DateTime<Utc>) -> Response {
    let ses_event: SesEventNotification = match serde_json::from_str(&envelope.message) {
        Ok(ev) => ev,
        Err(err) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": { "code": "invalid_ses_message", "message": format!("invalid SES notification JSON: {err}") } })),
            )
                .into_response();
        }
    };

    let mut tx = match state.store.begin_unscoped().await {
        Ok(tx) => tx,
        Err(err) => {
            tracing::error!(error = ?err, "failed to begin tx for SES webhook");
            return internal_error_response();
        }
    };

    let is_new = match mail_store::record_processed_sns_event(
        &mut tx,
        &envelope.message_id,
        Some(&envelope.topic_arn),
        &envelope.message_type,
        now,
    )
    .await
    {
        Ok(v) => v,
        Err(err) => {
            tx.rollback().await.ok();
            tracing::error!(error = ?err, message_id = %envelope.message_id, "failed to dedupe SNS message");
            return internal_error_response();
        }
    };
    if !is_new {
        tx.rollback().await.ok();
        return (
            StatusCode::OK,
            Json(json!({
                "ok": true,
                "duplicate": true,
                "sns_message_id": envelope.message_id,
            })),
        )
            .into_response();
    }

    let outbox = match mail_store::find_outbox_by_provider_message_id(&mut tx, &ses_event.mail.message_id).await {
        Ok(row) => row,
        Err(err) => {
            tx.rollback().await.ok();
            tracing::error!(error = ?err, provider_message_id = %ses_event.mail.message_id, "failed to lookup outbox by provider_message_id");
            return internal_error_response();
        }
    };

    let event_type = ses_event.kind().unwrap_or("Unknown");
    let event_ts_raw = event_timestamp_str(&ses_event);
    let event_at = event_ts_raw
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| dt.with_timezone(&Utc))
        .unwrap_or(now);

    let mut updated_outbox_id = None;
    let mut recorded_event_kind: Option<&'static str> = None;

    if let Some(ref row) = outbox {
        let apply_res: anyhow::Result<Option<&'static str>> = async {
            sqlx::query("SELECT set_config('visibooks.company_id', $1, true)")
                .bind(row.company_id.to_string())
                .execute(&mut *tx)
                .await?;

            let diag = ses_event.diagnostic_summary();
            mail_store::record_delivery_event(
                &mut tx,
                row.id,
                event_type,
                ses_event.delivery_status_update(),
                diag.as_deref(),
                event_at,
                now,
            )
            .await?;

            let emitted_kind = append_ses_tracking_event(&mut tx, row, &ses_event, now).await?;

            sqlx::query("SELECT set_config('visibooks.company_id', '', true)")
                .execute(&mut *tx)
                .await?;
            Ok(emitted_kind)
        }
        .await;

        match apply_res {
            Ok(emitted) => {
                updated_outbox_id = Some(row.id);
                recorded_event_kind = emitted;
            }
            Err(err) => {
                tx.rollback().await.ok();
                tracing::error!(error = ?err, outbox_id = %row.id, "failed to apply SES event to outbox");
                return internal_error_response();
            }
        }
    }

    // Suppress hard bounces and complaints when the message belongs to our
    // outbox OR the operator pinned `allowed_topic_arns`.
    let mut suppressed_emails = Vec::new();
    let trusted_for_suppression = outbox.is_some() || !state.ses_webhook.allowed_topic_arns.is_empty();
    if trusted_for_suppression {
        // When the event matched one of our outbox rows, only that row's own
        // recipients may be suppressed. The SES message id is visible to the
        // recipient (it is the Message-ID local part), so without a pinned
        // topic a recipient could otherwise forge a signed bounce from their
        // own SNS topic listing arbitrary addresses.
        let allowed_recipients: Option<Vec<String>> = outbox
            .as_ref()
            .map(|row| row.recipients.iter().map(|r| r.trim().to_ascii_lowercase()).collect());
        for target in ses_event.suppression_targets().into_iter().filter(|t| {
            allowed_recipients
                .as_ref()
                .is_none_or(|allowed| allowed.iter().any(|a| a == &t.email_lower))
        }) {
            match mail_store::upsert_suppression(
                &mut tx,
                &target.email_lower,
                target.reason,
                target.bounce_type.as_deref(),
                target.bounce_subtype.as_deref(),
                target.complaint_type.as_deref(),
                Some(&ses_event.mail.message_id),
                now,
            )
            .await
            {
                Ok(sup) => suppressed_emails.push(sup.email_lower),
                Err(err) => {
                    tx.rollback().await.ok();
                    tracing::error!(error = ?err, "failed to upsert email suppression");
                    return internal_error_response();
                }
            }
        }
    }

    if let Err(err) = tx.commit().await {
        tracing::error!(error = ?err, message_id = %envelope.message_id, "failed to commit SES webhook tx");
        return internal_error_response();
    }

    (
        StatusCode::OK,
        Json(json!({
            "ok": true,
            "duplicate": false,
            "sns_message_id": envelope.message_id,
            "ses_message_id": ses_event.mail.message_id,
            "event_type": event_type,
            "outbox_id": updated_outbox_id,
            "recorded_event": recorded_event_kind,
            "suppressed": suppressed_emails,
        })),
    )
        .into_response()
}

fn event_timestamp_str(ev: &SesEventNotification) -> Option<&str> {
    match ev.kind()? {
        "Delivery" => ev.delivery.as_ref()?.timestamp.as_deref(),
        "Bounce" => ev.bounce.as_ref()?.timestamp.as_deref(),
        "Complaint" => ev.complaint.as_ref()?.timestamp.as_deref(),
        "Open" => ev.open.as_ref()?.timestamp.as_deref(),
        "Click" => ev.click.as_ref()?.timestamp.as_deref(),
        _ => None,
    }
}

async fn append_ses_tracking_event(
    tx: &mut visibooks_store::Tx,
    row: &mail_store::EmailOutboxRow,
    ev: &SesEventNotification,
    now: DateTime<Utc>,
) -> anyhow::Result<Option<&'static str>> {
    let recipient = ev.primary_recipient();
    let ses_message_id = &ev.mail.message_id;

    if row.related_record_type.as_deref() == Some("invoice")
        && let Some(inv_id) = row.related_record_id
    {
        let inv_number = invoices::get_by_id(tx, inv_id)
            .await?
            .and_then(|found| found.invoice.invoice_number);

        let (kind, mut payload) = match ev.kind() {
            Some("Delivery") => (
                "email_delivered",
                json!({
                    "timestamp": ev.delivery.as_ref().and_then(|d| d.timestamp.as_deref()),
                }),
            ),
            Some("Open") => (
                "email_opened",
                json!({
                    "ip_address": ev.open.as_ref().and_then(|o| o.ip_address.as_deref()),
                    "user_agent": ev.open.as_ref().and_then(|o| o.user_agent.as_deref()),
                    "timestamp": ev.open.as_ref().and_then(|o| o.timestamp.as_deref()),
                }),
            ),
            Some("Click") => (
                "email_link_clicked",
                json!({
                    "link": ev.click.as_ref().and_then(|c| c.link.as_deref()),
                    "timestamp": ev.click.as_ref().and_then(|c| c.timestamp.as_deref()),
                }),
            ),
            Some("Bounce") => (
                "email_bounced",
                json!({
                    "bounce_type": ev.bounce.as_ref().and_then(|b| b.bounce_type.as_deref()),
                    "bounce_subtype": ev.bounce.as_ref().and_then(|b| b.bounce_sub_type.as_deref()),
                    "timestamp": ev.bounce.as_ref().and_then(|b| b.timestamp.as_deref()),
                }),
            ),
            Some("Complaint") => (
                "email_complaint",
                json!({
                    "complaint_type": ev.complaint.as_ref().and_then(|c| c.complaint_feedback_type.as_deref()),
                    "timestamp": ev.complaint.as_ref().and_then(|c| c.timestamp.as_deref()),
                }),
            ),
            _ => return Ok(None),
        };

        if let Some(obj) = payload.as_object_mut() {
            obj.insert("invoice_id".into(), json!(inv_id));
            obj.insert("invoice_number".into(), json!(inv_number));
            obj.insert("outbox_id".into(), json!(row.id));
            obj.insert("recipient".into(), json!(recipient));
            obj.insert("ses_message_id".into(), json!(ses_message_id));
        }

        events::append(
            tx,
            NewEvent {
                company_id: row.company_id,
                kind,
                entity_id: Some(inv_id),
                actor_kind: ActorKind::System,
                actor_id: None,
                command: None,
                mutation_decision_id: None,
                run_id: None,
                payload: &payload,
                at: now,
            },
        )
        .await?;
        return Ok(Some(kind));
    }

    if row.kind == EmailKind::ContactStatement {
        let statement_event_id = ev
            .mail
            .header(HEADER_STATEMENT_SEND_EVENT_ID)
            .and_then(|s| s.trim().parse::<i64>().ok());

        let orig_payload: Option<Value> = match statement_event_id {
            Some(eid) => {
                sqlx::query("SELECT payload FROM events WHERE id = $1 AND kind = 'contact_statement_email_sent'")
                    .bind(eid)
                    .fetch_optional(&mut **tx)
                    .await?
                    .map(|r| r.get("payload"))
            }
            None => None,
        };

        let (kind, mut payload) = match ev.kind() {
            Some("Delivery") => (
                "statement_email_delivered",
                json!({
                    "timestamp": ev.delivery.as_ref().and_then(|d| d.timestamp.as_deref()),
                }),
            ),
            Some("Open") => (
                "statement_email_opened",
                json!({
                    "ip_address": ev.open.as_ref().and_then(|o| o.ip_address.as_deref()),
                    "user_agent": ev.open.as_ref().and_then(|o| o.user_agent.as_deref()),
                    "timestamp": ev.open.as_ref().and_then(|o| o.timestamp.as_deref()),
                }),
            ),
            Some("Click") => (
                "statement_email_link_clicked",
                json!({
                    "link": ev.click.as_ref().and_then(|c| c.link.as_deref()),
                    "timestamp": ev.click.as_ref().and_then(|c| c.timestamp.as_deref()),
                }),
            ),
            Some("Bounce") => (
                "statement_email_bounced",
                json!({
                    "bounce_type": ev.bounce.as_ref().and_then(|b| b.bounce_type.as_deref()),
                    "bounce_subtype": ev.bounce.as_ref().and_then(|b| b.bounce_sub_type.as_deref()),
                    "timestamp": ev.bounce.as_ref().and_then(|b| b.timestamp.as_deref()),
                }),
            ),
            Some("Complaint") => (
                "statement_email_complaint",
                json!({
                    "complaint_type": ev.complaint.as_ref().and_then(|c| c.complaint_feedback_type.as_deref()),
                    "timestamp": ev.complaint.as_ref().and_then(|c| c.timestamp.as_deref()),
                }),
            ),
            _ => return Ok(None),
        };

        if let Some(obj) = payload.as_object_mut() {
            obj.insert("outbox_id".into(), json!(row.id));
            obj.insert("recipient".into(), json!(recipient));
            obj.insert("ses_message_id".into(), json!(ses_message_id));
            if let Some(eid) = statement_event_id {
                obj.insert("statement_send_event_id".into(), json!(eid));
            }
            if let Some(cid) = row.related_record_id {
                obj.insert("contact_id".into(), json!(cid));
            }
            if let Some(ref orig) = orig_payload {
                for field in ["contact_name", "source", "schedule_id", "schedule_run_key"] {
                    if let Some(v) = orig.get(field) {
                        obj.insert(field.into(), v.clone());
                    }
                }
            }
        }

        events::append(
            tx,
            NewEvent {
                company_id: row.company_id,
                kind,
                entity_id: row.related_record_id,
                actor_kind: ActorKind::System,
                actor_id: None,
                command: None,
                mutation_decision_id: None,
                run_id: None,
                payload: &payload,
                at: now,
            },
        )
        .await?;
        return Ok(Some(kind));
    }

    Ok(None)
}

fn internal_error_response() -> Response {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({ "error": { "code": "internal", "message": "internal error" } })),
    )
        .into_response()
}
