//! Object storage for attachments and other binary blobs.
//!
//! Two [`BlobStore`] implementations are provided:
//! - [`LocalBlobStore`]: stores blobs on the local filesystem (default for
//!   self-hosting and tests) and mints HMAC-SHA256 signed, expiring download
//!   URLs served by `/api/blobs/download`.
//! - [`S3BlobStore`]: talks to any S3-compatible bucket (including Cloudflare
//!   R2) using `rusty-s3` SigV4 signing and `reqwest`. Credentials are never
//!   logged.

use std::fmt;
use std::future::Future;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};
use std::pin::Pin;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::{DateTime, Utc};
use hmac::{Hmac, Mac};
use jiff::Timestamp;
use rusty_s3::{Bucket, Credentials, S3Action, UrlStyle};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use subtle::ConstantTimeEq;
use url::Url;
use uuid::Uuid;
use visibooks_domain::attachment::{AllowedContentType, sanitize_content_disposition_filename};

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

type HmacSha256 = Hmac<Sha256>;

const DOWNLOAD_TOKEN_DOMAIN: &[u8] = b"visibooks-download-token-v1\0";
const S3_REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
const S3_INTERNAL_SIGN_TTL: Duration = Duration::from_secs(300);

/// Errors returned by [`BlobStore`] operations.
#[derive(Debug, thiserror::Error)]
pub enum BlobError {
    #[error("invalid blob storage configuration: {0}")]
    Config(String),
    #[error("invalid blob key: {0}")]
    InvalidKey(String),
    #[error("blob storage I/O error: {0}")]
    Io(String),
    #[error("blob storage HTTP request failed: {0}")]
    Http(String),
    #[error("blob storage returned unexpected status {status}")]
    UnexpectedStatus { status: u16 },
}

/// Errors returned when validating a local signed download token.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DownloadTokenError {
    #[error("local blob downloads are not enabled for this storage backend")]
    Unsupported,
    #[error("malformed download token")]
    Malformed,
    #[error("download token has expired")]
    Expired,
    #[error("invalid download token signature")]
    InvalidSignature,
}

impl DownloadTokenError {
    pub const fn code(&self) -> &'static str {
        match self {
            DownloadTokenError::Unsupported => "unsupported",
            DownloadTokenError::Malformed => "invalid_download_token",
            DownloadTokenError::Expired => "download_token_expired",
            DownloadTokenError::InvalidSignature => "invalid_download_token",
        }
    }
}

/// Parameters for generating a presigned download URL.
#[derive(Debug, Clone, Copy)]
pub struct SignedDownloadRequest<'a> {
    pub key: &'a str,
    pub filename: &'a str,
    pub content_type: &'a str,
    pub now: DateTime<Utc>,
    pub expires_in: Duration,
}

/// Verified claims extracted from a local download token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedDownload {
    pub key: String,
    pub filename: String,
    pub content_type: String,
    pub expires_at: DateTime<Utc>,
}

/// Object storage abstraction used by commands and HTTP download routes.
pub trait BlobStore: Send + Sync {
    fn put<'a>(&'a self, key: &'a str, bytes: &'a [u8], content_type: &'a str) -> BoxFuture<'a, Result<(), BlobError>>;

    fn get<'a>(&'a self, key: &'a str) -> BoxFuture<'a, Result<Option<Vec<u8>>, BlobError>>;

    /// Deletes a blob. Must succeed (`Ok(())`) if the blob is already absent.
    fn delete<'a>(&'a self, key: &'a str) -> BoxFuture<'a, Result<(), BlobError>>;

    fn signed_download_url<'a>(&'a self, req: SignedDownloadRequest<'a>) -> BoxFuture<'a, Result<String, BlobError>>;

    /// Verifies a download token minted by a local store. Remote object stores
    /// (such as S3/R2) serve presigned URLs directly and return
    /// [`DownloadTokenError::Unsupported`].
    fn verify_download_token(&self, _token: &str, _now: DateTime<Utc>) -> Result<VerifiedDownload, DownloadTokenError> {
        Err(DownloadTokenError::Unsupported)
    }
}

/// Validates that a blob key is a clean relative POSIX path with no traversal
/// segments, backslashes, or control characters.
pub fn validate_blob_key(key: &str) -> Result<(), BlobError> {
    if key.is_empty() || key.starts_with('/') || key.ends_with('/') {
        return Err(BlobError::InvalidKey(
            "blob key must be a non-empty relative path".into(),
        ));
    }
    if key.chars().any(|c| c == '\\' || c.is_control()) {
        return Err(BlobError::InvalidKey(
            "blob key cannot contain backslashes or control characters".into(),
        ));
    }
    for segment in key.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return Err(BlobError::InvalidKey(
                "blob key contains empty or relative path segments".into(),
            ));
        }
    }
    for comp in Path::new(key).components() {
        if !matches!(comp, Component::Normal(_)) {
            return Err(BlobError::InvalidKey(
                "blob key must contain only normal path components".into(),
            ));
        }
    }
    Ok(())
}

/// Secret key used to sign and verify local blob download tokens.
#[derive(Clone)]
pub struct DownloadSigningKey(Vec<u8>);

impl fmt::Debug for DownloadSigningKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("DownloadSigningKey(<redacted>)")
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct DownloadClaims {
    k: String,
    f: String,
    ct: String,
    exp: i64,
}

impl DownloadSigningKey {
    pub fn new(secret: &[u8]) -> Result<Self, BlobError> {
        if secret.len() < 32 {
            return Err(BlobError::Config(
                "download signing key must be at least 32 bytes".into(),
            ));
        }
        Ok(Self(secret.to_vec()))
    }

    pub fn from_subkey(subkey: [u8; 32]) -> Self {
        Self(subkey.to_vec())
    }

    fn sign_payload(&self, payload_b64: &str) -> String {
        let mut mac = HmacSha256::new_from_slice(&self.0).expect("hmac key");
        mac.update(DOWNLOAD_TOKEN_DOMAIN);
        mac.update(payload_b64.as_bytes());
        hex::encode(mac.finalize().into_bytes())
    }

    pub fn issue(&self, req: SignedDownloadRequest<'_>) -> Result<String, BlobError> {
        validate_blob_key(req.key)?;
        let ttl_secs = i64::try_from(req.expires_in.as_secs())
            .map_err(|_| BlobError::Config("download URL expiry overflow".into()))?;
        let exp = req.now.timestamp().saturating_add(ttl_secs);
        let claims = DownloadClaims {
            k: req.key.to_owned(),
            f: req.filename.to_owned(),
            ct: req.content_type.to_owned(),
            exp,
        };
        let raw = serde_json::to_vec(&claims).map_err(|e| BlobError::Io(e.to_string()))?;
        let payload_b64 = URL_SAFE_NO_PAD.encode(raw);
        let mac = self.sign_payload(&payload_b64);
        Ok(format!("{payload_b64}.{mac}"))
    }

    pub fn verify(&self, token: &str, now: DateTime<Utc>) -> Result<VerifiedDownload, DownloadTokenError> {
        let (payload_b64, sig) = token.split_once('.').ok_or(DownloadTokenError::Malformed)?;
        if payload_b64.is_empty() || sig.is_empty() || sig.contains('.') {
            return Err(DownloadTokenError::Malformed);
        }
        let want = self.sign_payload(payload_b64);
        if !bool::from(want.as_bytes().ct_eq(sig.as_bytes())) {
            return Err(DownloadTokenError::InvalidSignature);
        }
        let raw = URL_SAFE_NO_PAD
            .decode(payload_b64)
            .map_err(|_| DownloadTokenError::Malformed)?;
        let claims: DownloadClaims = serde_json::from_slice(&raw).map_err(|_| DownloadTokenError::Malformed)?;
        validate_blob_key(&claims.k).map_err(|_| DownloadTokenError::Malformed)?;
        if AllowedContentType::parse(&claims.ct).is_none()
            && !matches!(
                claims.ct.as_str(),
                "application/zip" | "text/csv" | "application/json" | "text/plain; charset=utf-8"
            )
        {
            return Err(DownloadTokenError::Malformed);
        }
        if now.timestamp() > claims.exp {
            return Err(DownloadTokenError::Expired);
        }
        let expires_at = DateTime::<Utc>::from_timestamp(claims.exp, 0).ok_or(DownloadTokenError::Malformed)?;
        Ok(VerifiedDownload {
            key: claims.k,
            filename: claims.f,
            content_type: claims.ct,
            expires_at,
        })
    }
}

/// Filesystem-backed blob store for self-hosting and tests.
#[derive(Debug, Clone)]
pub struct LocalBlobStore {
    root: PathBuf,
    signing_key: DownloadSigningKey,
    public_origin: Option<String>,
}

impl LocalBlobStore {
    pub fn new(root: impl Into<PathBuf>, signing_key: DownloadSigningKey) -> Self {
        Self {
            root: root.into(),
            signing_key,
            public_origin: None,
        }
    }

    /// Sets the optional `scheme://host[:port]` prefix used when formatting
    /// signed download URLs. When unset, URLs are server-relative
    /// (`/api/blobs/download?token=...`).
    pub fn with_public_origin(mut self, origin: Option<String>) -> Self {
        self.public_origin = origin
            .map(|o| o.trim().trim_end_matches('/').to_owned())
            .filter(|o| !o.is_empty());
        self
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    fn path_for(&self, key: &str) -> Result<PathBuf, BlobError> {
        validate_blob_key(key)?;
        Ok(self.root.join(key))
    }
}

impl BlobStore for LocalBlobStore {
    fn put<'a>(
        &'a self,
        key: &'a str,
        bytes: &'a [u8],
        _content_type: &'a str,
    ) -> BoxFuture<'a, Result<(), BlobError>> {
        Box::pin(async move {
            let path = self.path_for(key)?;
            let parent = path
                .parent()
                .ok_or_else(|| BlobError::InvalidKey("blob path has no parent directory".into()))?;
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| BlobError::Io(e.to_string()))?;

            let tmp_name = format!(".tmp-{}.part", Uuid::now_v7());
            let tmp_path = parent.join(tmp_name);
            if let Err(e) = tokio::fs::write(&tmp_path, bytes).await {
                let _ = tokio::fs::remove_file(&tmp_path).await;
                return Err(BlobError::Io(e.to_string()));
            }
            if let Err(e) = tokio::fs::rename(&tmp_path, &path).await {
                let _ = tokio::fs::remove_file(&tmp_path).await;
                return Err(BlobError::Io(e.to_string()));
            }
            Ok(())
        })
    }

    fn get<'a>(&'a self, key: &'a str) -> BoxFuture<'a, Result<Option<Vec<u8>>, BlobError>> {
        Box::pin(async move {
            let path = self.path_for(key)?;
            match tokio::fs::read(&path).await {
                Ok(bytes) => Ok(Some(bytes)),
                Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
                Err(e) => Err(BlobError::Io(e.to_string())),
            }
        })
    }

    fn delete<'a>(&'a self, key: &'a str) -> BoxFuture<'a, Result<(), BlobError>> {
        Box::pin(async move {
            let path = self.path_for(key)?;
            match tokio::fs::remove_file(&path).await {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
                Err(e) => Err(BlobError::Io(e.to_string())),
            }
        })
    }

    fn signed_download_url<'a>(&'a self, req: SignedDownloadRequest<'a>) -> BoxFuture<'a, Result<String, BlobError>> {
        Box::pin(async move {
            let token = self.signing_key.issue(req)?;
            let url = match &self.public_origin {
                Some(origin) => format!("{origin}/api/blobs/download?token={token}"),
                None => format!("/api/blobs/download?token={token}"),
            };
            Ok(url)
        })
    }

    fn verify_download_token(&self, token: &str, now: DateTime<Utc>) -> Result<VerifiedDownload, DownloadTokenError> {
        self.signing_key.verify(token, now)
    }
}

/// Configuration for [`S3BlobStore`] (compatible with Cloudflare R2, AWS S3,
/// and MinIO).
#[derive(Clone)]
pub struct S3Config {
    pub endpoint: String,
    pub bucket: String,
    pub region: String,
    pub access_key_id: String,
    pub secret_access_key: String,
    pub path_style: bool,
}

impl fmt::Debug for S3Config {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("S3Config")
            .field("endpoint", &self.endpoint)
            .field("bucket", &self.bucket)
            .field("region", &self.region)
            .field("access_key_id", &self.access_key_id)
            .field("secret_access_key", &"<redacted>")
            .field("path_style", &self.path_style)
            .finish()
    }
}

/// S3-compatible object store backed by `rusty-s3` SigV4 signing and `reqwest`.
#[derive(Clone)]
pub struct S3BlobStore {
    bucket: Bucket,
    credentials: Credentials,
    http: reqwest::Client,
}

impl fmt::Debug for S3BlobStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("S3BlobStore")
            .field("base_url", &self.bucket.base_url().as_str())
            .field("bucket", &self.bucket.name())
            .field("region", &self.bucket.region())
            .field("access_key_id", &self.credentials.key())
            .field("secret_access_key", &"<redacted>")
            .finish()
    }
}

impl S3BlobStore {
    pub fn new(cfg: S3Config) -> Result<Self, BlobError> {
        let endpoint =
            Url::parse(cfg.endpoint.trim()).map_err(|e| BlobError::Config(format!("invalid S3 endpoint URL: {e}")))?;
        if !matches!(endpoint.scheme(), "http" | "https") || endpoint.host_str().is_none() {
            return Err(BlobError::Config(
                "S3 endpoint must use http or https with a host".into(),
            ));
        }
        let bucket_name = cfg.bucket.trim().to_owned();
        if bucket_name.is_empty() {
            return Err(BlobError::Config("S3 bucket name must not be empty".into()));
        }
        let region = cfg.region.trim().to_owned();
        if region.is_empty() {
            return Err(BlobError::Config("S3 region must not be empty".into()));
        }
        let access_key_id = cfg.access_key_id.trim().to_owned();
        if access_key_id.is_empty() {
            return Err(BlobError::Config("S3 access key ID must not be empty".into()));
        }
        if cfg.secret_access_key.is_empty() {
            return Err(BlobError::Config("S3 secret access key must not be empty".into()));
        }

        let style = if cfg.path_style {
            UrlStyle::Path
        } else {
            UrlStyle::VirtualHost
        };
        let bucket = Bucket::new(endpoint, style, bucket_name, region)
            .map_err(|e| BlobError::Config(format!("invalid S3 bucket configuration: {e}")))?;
        let credentials = Credentials::new(access_key_id, cfg.secret_access_key);
        let http = reqwest::Client::builder()
            .timeout(S3_REQUEST_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| BlobError::Config(format!("failed to build S3 HTTP client: {e}")))?;

        Ok(Self {
            bucket,
            credentials,
            http,
        })
    }

    pub fn bucket_name(&self) -> &str {
        self.bucket.name()
    }

    pub fn region(&self) -> &str {
        self.bucket.region()
    }

    pub fn base_url(&self) -> &str {
        self.bucket.base_url().as_str()
    }

    /// Generates an S3 SigV4 presigned `GET` URL for `req` using `req.now`
    /// without making any network request.
    pub fn presign_get(&self, req: SignedDownloadRequest<'_>) -> Result<Url, BlobError> {
        validate_blob_key(req.key)?;
        let ts = Timestamp::from_second(req.now.timestamp())
            .map_err(|e| BlobError::Config(format!("invalid timestamp: {e}")))?;
        let mut action = self.bucket.get_object(Some(&self.credentials), req.key);
        let disposition = format!(
            "attachment; filename=\"{}\"",
            sanitize_content_disposition_filename(req.filename)
        );
        action.query_mut().insert("response-content-disposition", disposition);
        if !req.content_type.is_empty() {
            action.query_mut().insert("response-content-type", req.content_type);
        }
        Ok(action.sign_with_time(req.expires_in, &ts))
    }
}

impl BlobStore for S3BlobStore {
    fn put<'a>(&'a self, key: &'a str, bytes: &'a [u8], content_type: &'a str) -> BoxFuture<'a, Result<(), BlobError>> {
        Box::pin(async move {
            validate_blob_key(key)?;
            let mut action = self.bucket.put_object(Some(&self.credentials), key);
            action.headers_mut().insert("content-type", content_type);
            let url = action.sign(S3_INTERNAL_SIGN_TTL);
            let resp = self
                .http
                .put(url)
                .header(reqwest::header::CONTENT_TYPE, content_type)
                .body(bytes.to_vec())
                .send()
                .await
                .map_err(|e| BlobError::Http(e.without_url().to_string()))?;
            if !resp.status().is_success() {
                return Err(BlobError::UnexpectedStatus {
                    status: resp.status().as_u16(),
                });
            }
            Ok(())
        })
    }

    fn get<'a>(&'a self, key: &'a str) -> BoxFuture<'a, Result<Option<Vec<u8>>, BlobError>> {
        Box::pin(async move {
            validate_blob_key(key)?;
            let action = self.bucket.get_object(Some(&self.credentials), key);
            let url = action.sign(S3_INTERNAL_SIGN_TTL);
            let resp = self
                .http
                .get(url)
                .send()
                .await
                .map_err(|e| BlobError::Http(e.without_url().to_string()))?;
            if resp.status() == reqwest::StatusCode::NOT_FOUND {
                return Ok(None);
            }
            if !resp.status().is_success() {
                return Err(BlobError::UnexpectedStatus {
                    status: resp.status().as_u16(),
                });
            }
            let bytes = resp
                .bytes()
                .await
                .map_err(|e| BlobError::Http(e.without_url().to_string()))?;
            Ok(Some(bytes.to_vec()))
        })
    }

    fn delete<'a>(&'a self, key: &'a str) -> BoxFuture<'a, Result<(), BlobError>> {
        Box::pin(async move {
            validate_blob_key(key)?;
            let action = self.bucket.delete_object(Some(&self.credentials), key);
            let url = action.sign(S3_INTERNAL_SIGN_TTL);
            let resp = self
                .http
                .delete(url)
                .send()
                .await
                .map_err(|e| BlobError::Http(e.without_url().to_string()))?;
            if resp.status() == reqwest::StatusCode::NOT_FOUND || resp.status().is_success() {
                return Ok(());
            }
            Err(BlobError::UnexpectedStatus {
                status: resp.status().as_u16(),
            })
        })
    }

    fn signed_download_url<'a>(&'a self, req: SignedDownloadRequest<'a>) -> BoxFuture<'a, Result<String, BlobError>> {
        Box::pin(async move { Ok(self.presign_get(req)?.to_string()) })
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use chrono::TimeZone;

    use super::*;

    fn fixed_now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 5, 10, 14, 30, 0).unwrap()
    }

    #[test]
    fn blob_key_validation_blocks_traversal_and_bad_chars() {
        assert!(validate_blob_key("companies/123/attachments/journal_entry/456/789.pdf").is_ok());
        assert!(validate_blob_key("").is_err());
        assert!(validate_blob_key("/leading/slash.pdf").is_err());
        assert!(validate_blob_key("trailing/slash/").is_err());
        assert!(validate_blob_key("../escape.pdf").is_err());
        assert!(validate_blob_key("a/../b.pdf").is_err());
        assert!(validate_blob_key("a/./b.pdf").is_err());
        assert!(validate_blob_key("a//b.pdf").is_err());
        assert!(validate_blob_key("a\\b.pdf").is_err());
        assert!(validate_blob_key("a\0b.pdf").is_err());
    }

    #[test]
    fn download_token_binds_claims_and_enforces_expiry() {
        let key = DownloadSigningKey::new(&[9u8; 32]).unwrap();
        let now = fixed_now();
        let token = key
            .issue(SignedDownloadRequest {
                key: "companies/c1/attachments/journal_entry/j1/a1.pdf",
                filename: "receipt.pdf",
                content_type: "application/pdf",
                now,
                expires_in: Duration::from_secs(3600),
            })
            .unwrap();

        let verified = key.verify(&token, now + chrono::Duration::seconds(3600)).unwrap();
        assert_eq!(verified.key, "companies/c1/attachments/journal_entry/j1/a1.pdf");
        assert_eq!(verified.filename, "receipt.pdf");
        assert_eq!(verified.content_type, "application/pdf");
        assert_eq!(verified.expires_at, now + chrono::Duration::seconds(3600));

        // 1 second past expiry -> Expired.
        assert_eq!(
            key.verify(&token, now + chrono::Duration::seconds(3601)).unwrap_err(),
            DownloadTokenError::Expired
        );

        // Wrong signing key -> InvalidSignature.
        let other_key = DownloadSigningKey::new(&[8u8; 32]).unwrap();
        assert_eq!(
            other_key.verify(&token, now).unwrap_err(),
            DownloadTokenError::InvalidSignature
        );

        // Tampered signature -> InvalidSignature.
        let (p, sig) = token.split_once('.').unwrap();
        let mut bad_sig = sig.as_bytes().to_vec();
        bad_sig[0] = if bad_sig[0] == b'a' { b'b' } else { b'a' };
        let tampered = format!("{p}.{}", String::from_utf8(bad_sig).unwrap());
        assert_eq!(
            key.verify(&tampered, now).unwrap_err(),
            DownloadTokenError::InvalidSignature
        );

        // Malformed token -> Malformed.
        assert_eq!(
            key.verify("no-dot-here", now).unwrap_err(),
            DownloadTokenError::Malformed
        );

        // ZIP ledger exports are permitted as signed downloads; unsafe types like text/html are not.
        let zip_token = key
            .issue(SignedDownloadRequest {
                key: "companies/c1/ledger_exports/e1.zip",
                filename: "visibooks-ledger-c1-2026-05-10.zip",
                content_type: "application/zip",
                now,
                expires_in: Duration::from_secs(3600),
            })
            .unwrap();
        let verified_zip = key.verify(&zip_token, now).unwrap();
        assert_eq!(verified_zip.content_type, "application/zip");

        let html_token = key
            .issue(SignedDownloadRequest {
                key: "companies/c1/bad.html",
                filename: "bad.html",
                content_type: "text/html",
                now,
                expires_in: Duration::from_secs(3600),
            })
            .unwrap();
        assert_eq!(key.verify(&html_token, now).unwrap_err(), DownloadTokenError::Malformed);

        // Debug never exposes raw secret bytes.
        assert_eq!(format!("{key:?}"), "DownloadSigningKey(<redacted>)");
    }

    #[tokio::test]
    async fn local_blob_store_put_get_delete_and_missing_delete() {
        let dir = tempfile::tempdir().unwrap();
        let store = LocalBlobStore::new(dir.path(), DownloadSigningKey::new(&[5u8; 32]).unwrap())
            .with_public_origin(Some("https://books.example/".into()));

        let key = "companies/01900000-0000-7000-8000-000000000001/attachments/journal_entry/01900000-0000-7000-8000-000000000002/01900000-0000-7000-8000-000000000003.pdf";
        assert_eq!(store.get(key).await.unwrap(), None);

        store.put(key, b"%PDF-1.7 test", "application/pdf").await.unwrap();
        assert_eq!(store.get(key).await.unwrap(), Some(b"%PDF-1.7 test".to_vec()));

        let url = store
            .signed_download_url(SignedDownloadRequest {
                key,
                filename: "invoice.pdf",
                content_type: "application/pdf",
                now: fixed_now(),
                expires_in: Duration::from_secs(3600),
            })
            .await
            .unwrap();
        assert!(url.starts_with("https://books.example/api/blobs/download?token="));
        let token = url.split_once("token=").unwrap().1;
        let verified = store.verify_download_token(token, fixed_now()).unwrap();
        assert_eq!(verified.key, key);
        assert_eq!(verified.filename, "invoice.pdf");

        store.delete(key).await.unwrap();
        assert_eq!(store.get(key).await.unwrap(), None);

        // Deleting an already-missing blob succeeds cleanly.
        store.delete(key).await.unwrap();
    }

    #[test]
    fn s3_blob_store_signs_r2_path_style_urls_without_leaking_secret() {
        let secret = "super-secret-r2-signing-key-never-log-me";
        let cfg = S3Config {
            endpoint: "https://acct123.r2.cloudflarestorage.com".into(),
            bucket: "visibooks-blobs".into(),
            region: "auto".into(),
            access_key_id: "AKIAEXAMPLE123".into(),
            secret_access_key: secret.into(),
            path_style: true,
        };
        assert!(!format!("{cfg:?}").contains(secret));

        let store = S3BlobStore::new(cfg).unwrap();
        assert!(!format!("{store:?}").contains(secret));

        let key = "companies/c1/attachments/journal_entry/j1/a1.pdf";
        let signed = store
            .presign_get(SignedDownloadRequest {
                key,
                filename: "march-receipt.pdf",
                content_type: "application/pdf",
                now: fixed_now(),
                expires_in: Duration::from_secs(3600),
            })
            .unwrap();

        let url_str = signed.as_str();
        assert!(!url_str.contains(secret), "secret must never appear in signed URL");
        assert_eq!(signed.scheme(), "https");
        assert_eq!(signed.host_str(), Some("acct123.r2.cloudflarestorage.com"));
        assert_eq!(signed.path(), format!("/visibooks-blobs/{key}"));

        let params: HashMap<String, String> = signed
            .query_pairs()
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        assert_eq!(
            params.get("X-Amz-Algorithm").map(String::as_str),
            Some("AWS4-HMAC-SHA256")
        );
        assert_eq!(
            params.get("X-Amz-Credential").map(String::as_str),
            Some("AKIAEXAMPLE123/20260510/auto/s3/aws4_request")
        );
        assert_eq!(params.get("X-Amz-Date").map(String::as_str), Some("20260510T143000Z"));
        assert_eq!(params.get("X-Amz-Expires").map(String::as_str), Some("3600"));
        assert_eq!(params.get("X-Amz-SignedHeaders").map(String::as_str), Some("host"));
        assert_eq!(
            params.get("response-content-type").map(String::as_str),
            Some("application/pdf")
        );
        assert_eq!(
            params.get("response-content-disposition").map(String::as_str),
            Some("attachment; filename=\"march-receipt.pdf\"")
        );
        let sig = params.get("X-Amz-Signature").expect("X-Amz-Signature present");
        assert_eq!(sig.len(), 64);
        assert!(sig.bytes().all(|b| b.is_ascii_hexdigit()));

        // Local download token verification is unsupported on S3.
        assert_eq!(
            store.verify_download_token("a.b", fixed_now()).unwrap_err(),
            DownloadTokenError::Unsupported
        );
    }

    #[test]
    fn s3_blob_store_supports_virtual_host_style_and_rejects_bad_config() {
        let store = S3BlobStore::new(S3Config {
            endpoint: "https://s3.us-east-1.amazonaws.com".into(),
            bucket: "my-books-bucket".into(),
            region: "us-east-1".into(),
            access_key_id: "AKIAEXAMPLE123".into(),
            secret_access_key: "secret-value".into(),
            path_style: false,
        })
        .unwrap();

        let signed = store
            .presign_get(SignedDownloadRequest {
                key: "companies/c1/attachments/journal_entry/j1/a1.png",
                filename: "scan.png",
                content_type: "image/png",
                now: fixed_now(),
                expires_in: Duration::from_secs(3600),
            })
            .unwrap();
        assert_eq!(signed.host_str(), Some("my-books-bucket.s3.us-east-1.amazonaws.com"));
        assert_eq!(signed.path(), "/companies/c1/attachments/journal_entry/j1/a1.png");

        // Invalid endpoint or empty fields are rejected.
        assert!(
            S3BlobStore::new(S3Config {
                endpoint: "ftp://bad-scheme.example".into(),
                bucket: "b".into(),
                region: "auto".into(),
                access_key_id: "k".into(),
                secret_access_key: "s".into(),
                path_style: true,
            })
            .is_err()
        );
        assert!(
            S3BlobStore::new(S3Config {
                endpoint: "https://r2.example".into(),
                bucket: "".into(),
                region: "auto".into(),
                access_key_id: "k".into(),
                secret_access_key: "s".into(),
                path_style: true,
            })
            .is_err()
        );
    }
}
