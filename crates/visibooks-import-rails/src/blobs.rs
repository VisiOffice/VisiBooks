//! Object storage clients and verified blob copier for `visibooks-import-rails`.
//!
//! Legacy Rails stored attachments and uploaded CSV files in S3-compatible
//! object storage (Cloudflare R2 for hot blobs, Backblaze B2 for archived
//! blobs). This module provides:
//! - [`BlobSource`] and [`BlobTarget`] traits so tests can inject in-memory
//!   fakes without touching the network.
//! - [`S3BlobClient`], backed by `rusty-s3` SigV4 signing and `reqwest`,
//!   implementing both [`BlobSource`] and [`BlobTarget`] for R2, B2, S3, and
//!   MinIO. Credentials are never logged or included in `Debug` output.
//! - [`LocalBlobTarget`], writing blobs atomically to the same directory layout
//!   as `visibooks-server`'s `LocalBlobStore`.
//! - [`VerifiedBlobCopier`], implementing [`BlobCopier`]: fetches from primary
//!   and optional archive sources (with cross-fallback because Rails
//!   `archived_at` was not always populated when blobs moved R2 -> B2),
//!   verifies maximum size, exact byte size (when known), and SHA-256 checksum
//!   before writing to the target store.

use std::fmt;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use jiff::Timestamp;
use rusty_s3::{Bucket, Credentials, S3Action, UrlStyle};
use sha2::{Digest, Sha256};
use url::Url;
use uuid::Uuid;

use crate::importers::BoxFuture;

const S3_REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
const S3_INTERNAL_SIGN_TTL: Duration = Duration::from_secs(300);

/// Low-level errors returned by [`BlobSource`] and [`BlobTarget`] operations.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BlobStorageError {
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

/// Parameters passed to [`BlobCopier::copy_blob`].
#[derive(Debug, Clone, Copy)]
pub struct CopyBlobRequest<'a> {
    /// Original Rails blob key (`books_attachments.blob_key` or `books_csv_uploads.csv_blob_key`).
    pub source_key: &'a str,
    /// `true` when Rails `archived_at` was set (hints that the object may reside
    /// in cold archive storage such as Backblaze B2 rather than hot R2).
    pub archived: bool,
    /// Target VisiBooks id-keyed blob key.
    pub dest_key: &'a str,
    /// Validated MIME type for the destination object.
    pub content_type: &'a str,
    /// Expected lowercase 64-char hex SHA-256 of the blob bytes.
    pub expected_sha256: &'a str,
    /// Expected exact byte size when recorded in Rails (present on attachments;
    /// absent on Rails `books_csv_uploads`).
    pub expected_byte_size: Option<u64>,
    /// Maximum permitted object size in bytes.
    pub max_bytes: Option<usize>,
}

/// Metadata returned after a blob has been verified and written to the target store.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CopiedBlob {
    pub byte_size: u64,
}

/// Errors returned when copying and verifying one legacy blob.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BlobCopyError {
    NotFound(String),
    SizeMismatch { expected: u64, actual: u64 },
    TooLarge { max_bytes: usize, actual: u64 },
    ChecksumMismatch { expected: String, actual: String },
    Storage(String),
}

impl fmt::Display for BlobCopyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BlobCopyError::NotFound(key) => write!(f, "source blob not found: {key}"),
            BlobCopyError::SizeMismatch { expected, actual } => {
                write!(f, "byte size mismatch (expected {expected}, got {actual})")
            }
            BlobCopyError::TooLarge { max_bytes, actual } => {
                write!(f, "blob exceeds maximum size of {max_bytes} bytes (got {actual})")
            }
            BlobCopyError::ChecksumMismatch { expected, actual } => {
                write!(f, "checksum mismatch (expected {expected}, got {actual})")
            }
            BlobCopyError::Storage(msg) => write!(f, "blob storage error: {msg}"),
        }
    }
}

impl std::error::Error for BlobCopyError {}

/// Copies a blob from the legacy Rails object store to the target VisiBooks
/// object store, verifying integrity before writing.
pub trait BlobCopier: Send + Sync {
    fn copy_blob<'a>(&'a self, req: CopyBlobRequest<'a>) -> BoxFuture<'a, Result<CopiedBlob, BlobCopyError>>;

    /// Best-effort cleanup of a target blob when the enclosing database
    /// transaction or savepoint rolls back.
    fn delete_blob<'a>(&'a self, _dest_key: &'a str) -> BoxFuture<'a, Result<(), BlobCopyError>> {
        Box::pin(async { Ok(()) })
    }
}

/// Read-only view of a legacy Rails object store bucket.
pub trait BlobSource: Send + Sync {
    /// Fetches object bytes for `key`, returning `Ok(None)` if the object does not exist.
    fn get<'a>(&'a self, key: &'a str) -> BoxFuture<'a, Result<Option<Vec<u8>>, BlobStorageError>>;
}

/// Write/delete interface to the target VisiBooks object store.
pub trait BlobTarget: Send + Sync {
    fn put<'a>(
        &'a self,
        key: &'a str,
        bytes: &'a [u8],
        content_type: &'a str,
    ) -> BoxFuture<'a, Result<(), BlobStorageError>>;

    /// Deletes a blob. Must succeed (`Ok(())`) if the blob is already absent.
    fn delete<'a>(&'a self, key: &'a str) -> BoxFuture<'a, Result<(), BlobStorageError>>;
}

/// Validates that a blob key is a clean relative POSIX path with no traversal
/// segments, backslashes, or control characters.
pub fn validate_blob_key(key: &str) -> Result<(), BlobStorageError> {
    if key.is_empty() || key.starts_with('/') || key.ends_with('/') {
        return Err(BlobStorageError::InvalidKey(
            "blob key must be a non-empty relative path".into(),
        ));
    }
    if key.chars().any(|c| c == '\\' || c.is_control()) {
        return Err(BlobStorageError::InvalidKey(
            "blob key cannot contain backslashes or control characters".into(),
        ));
    }
    for segment in key.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return Err(BlobStorageError::InvalidKey(
                "blob key contains empty or relative path segments".into(),
            ));
        }
    }
    for comp in Path::new(key).components() {
        if !matches!(comp, Component::Normal(_)) {
            return Err(BlobStorageError::InvalidKey(
                "blob key must contain only normal path components".into(),
            ));
        }
    }
    Ok(())
}

/// Filesystem-backed target matching `visibooks-server`'s `LocalBlobStore` layout.
#[derive(Debug, Clone)]
pub struct LocalBlobTarget {
    root: PathBuf,
}

impl LocalBlobTarget {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    fn path_for(&self, key: &str) -> Result<PathBuf, BlobStorageError> {
        validate_blob_key(key)?;
        Ok(self.root.join(key))
    }
}

impl BlobTarget for LocalBlobTarget {
    fn put<'a>(
        &'a self,
        key: &'a str,
        bytes: &'a [u8],
        _content_type: &'a str,
    ) -> BoxFuture<'a, Result<(), BlobStorageError>> {
        Box::pin(async move {
            let path = self.path_for(key)?;
            let parent = path
                .parent()
                .ok_or_else(|| BlobStorageError::InvalidKey("blob path has no parent directory".into()))?;
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| BlobStorageError::Io(e.to_string()))?;

            let tmp_name = format!(".tmp-{}.part", Uuid::now_v7());
            let tmp_path = parent.join(tmp_name);
            if let Err(e) = tokio::fs::write(&tmp_path, bytes).await {
                let _ = tokio::fs::remove_file(&tmp_path).await;
                return Err(BlobStorageError::Io(e.to_string()));
            }
            if let Err(e) = tokio::fs::rename(&tmp_path, &path).await {
                let _ = tokio::fs::remove_file(&tmp_path).await;
                return Err(BlobStorageError::Io(e.to_string()));
            }
            Ok(())
        })
    }

    fn delete<'a>(&'a self, key: &'a str) -> BoxFuture<'a, Result<(), BlobStorageError>> {
        Box::pin(async move {
            let path = self.path_for(key)?;
            match tokio::fs::remove_file(&path).await {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
                Err(e) => Err(BlobStorageError::Io(e.to_string())),
            }
        })
    }
}

/// Configuration for [`S3BlobClient`] (compatible with Cloudflare R2, Backblaze
/// B2, AWS S3, and MinIO).
///
/// Credentials are redacted from [`fmt::Debug`] so they are never logged.
#[derive(Clone)]
pub struct S3ClientConfig {
    pub endpoint: String,
    pub bucket: String,
    pub region: String,
    pub access_key_id: String,
    pub secret_access_key: String,
    pub path_style: bool,
}

impl fmt::Debug for S3ClientConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("S3ClientConfig")
            .field("endpoint", &self.endpoint)
            .field("bucket", &self.bucket)
            .field("region", &self.region)
            .field("access_key_id", &"<redacted>")
            .field("secret_access_key", &"<redacted>")
            .field("path_style", &self.path_style)
            .finish()
    }
}

/// S3-compatible object storage client backed by `rusty-s3` SigV4 signing and
/// `reqwest`. Implements both [`BlobSource`] (GET) and [`BlobTarget`] (PUT/DELETE).
#[derive(Clone)]
pub struct S3BlobClient {
    bucket: Bucket,
    credentials: Credentials,
    http: reqwest::Client,
}

impl fmt::Debug for S3BlobClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("S3BlobClient")
            .field("base_url", &self.bucket.base_url().as_str())
            .field("bucket", &self.bucket.name())
            .field("region", &self.bucket.region())
            .field("access_key_id", &"<redacted>")
            .field("secret_access_key", &"<redacted>")
            .finish()
    }
}

impl S3BlobClient {
    pub fn new(cfg: S3ClientConfig) -> Result<Self, BlobStorageError> {
        let endpoint = Url::parse(cfg.endpoint.trim())
            .map_err(|e| BlobStorageError::Config(format!("invalid S3 endpoint URL: {e}")))?;
        if !matches!(endpoint.scheme(), "http" | "https") || endpoint.host_str().is_none() {
            return Err(BlobStorageError::Config(
                "S3 endpoint must use http or https with a host".into(),
            ));
        }
        let bucket_name = cfg.bucket.trim().to_owned();
        if bucket_name.is_empty() {
            return Err(BlobStorageError::Config("S3 bucket name must not be empty".into()));
        }
        let region = cfg.region.trim().to_owned();
        if region.is_empty() {
            return Err(BlobStorageError::Config("S3 region must not be empty".into()));
        }
        let access_key_id = cfg.access_key_id.trim().to_owned();
        if access_key_id.is_empty() {
            return Err(BlobStorageError::Config("S3 access key ID must not be empty".into()));
        }
        if cfg.secret_access_key.is_empty() {
            return Err(BlobStorageError::Config(
                "S3 secret access key must not be empty".into(),
            ));
        }

        let style = if cfg.path_style {
            UrlStyle::Path
        } else {
            UrlStyle::VirtualHost
        };
        let bucket = Bucket::new(endpoint, style, bucket_name, region)
            .map_err(|e| BlobStorageError::Config(format!("invalid S3 bucket configuration: {e}")))?;
        let credentials = Credentials::new(access_key_id, cfg.secret_access_key);
        let http = reqwest::Client::builder()
            .timeout(S3_REQUEST_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| BlobStorageError::Config(format!("failed to build S3 HTTP client: {e}")))?;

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

    /// Generates a deterministic SigV4-signed `GET` URL for `key` at `now`
    /// without making any network request.
    pub fn sign_get_at(&self, key: &str, now: DateTime<Utc>, expires_in: Duration) -> Result<Url, BlobStorageError> {
        validate_blob_key(key)?;
        let ts = Timestamp::from_second(now.timestamp())
            .map_err(|e| BlobStorageError::Config(format!("invalid timestamp: {e}")))?;
        let action = self.bucket.get_object(Some(&self.credentials), key);
        Ok(action.sign_with_time(expires_in, &ts))
    }
}

impl BlobSource for S3BlobClient {
    fn get<'a>(&'a self, key: &'a str) -> BoxFuture<'a, Result<Option<Vec<u8>>, BlobStorageError>> {
        Box::pin(async move {
            validate_blob_key(key)?;
            let action = self.bucket.get_object(Some(&self.credentials), key);
            let url = action.sign(S3_INTERNAL_SIGN_TTL);
            let resp = self
                .http
                .get(url)
                .send()
                .await
                .map_err(|e| BlobStorageError::Http(e.without_url().to_string()))?;
            if resp.status() == reqwest::StatusCode::NOT_FOUND {
                return Ok(None);
            }
            if !resp.status().is_success() {
                return Err(BlobStorageError::UnexpectedStatus {
                    status: resp.status().as_u16(),
                });
            }
            let bytes = resp
                .bytes()
                .await
                .map_err(|e| BlobStorageError::Http(e.without_url().to_string()))?;
            Ok(Some(bytes.to_vec()))
        })
    }
}

impl BlobTarget for S3BlobClient {
    fn put<'a>(
        &'a self,
        key: &'a str,
        bytes: &'a [u8],
        content_type: &'a str,
    ) -> BoxFuture<'a, Result<(), BlobStorageError>> {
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
                .map_err(|e| BlobStorageError::Http(e.without_url().to_string()))?;
            if !resp.status().is_success() {
                return Err(BlobStorageError::UnexpectedStatus {
                    status: resp.status().as_u16(),
                });
            }
            Ok(())
        })
    }

    fn delete<'a>(&'a self, key: &'a str) -> BoxFuture<'a, Result<(), BlobStorageError>> {
        Box::pin(async move {
            validate_blob_key(key)?;
            let action = self.bucket.delete_object(Some(&self.credentials), key);
            let url = action.sign(S3_INTERNAL_SIGN_TTL);
            let resp = self
                .http
                .delete(url)
                .send()
                .await
                .map_err(|e| BlobStorageError::Http(e.without_url().to_string()))?;
            if resp.status() == reqwest::StatusCode::NOT_FOUND || resp.status().is_success() {
                return Ok(());
            }
            Err(BlobStorageError::UnexpectedStatus {
                status: resp.status().as_u16(),
            })
        })
    }
}

/// Real [`BlobCopier`] implementation that fetches bytes from a [`BlobSource`]
/// (with optional cold-archive fallback), verifies size and SHA-256 checksum,
/// and writes to a [`BlobTarget`].
pub struct VerifiedBlobCopier {
    primary: Arc<dyn BlobSource>,
    archive: Option<Arc<dyn BlobSource>>,
    target: Arc<dyn BlobTarget>,
}

impl VerifiedBlobCopier {
    pub fn new(primary: Arc<dyn BlobSource>, target: Arc<dyn BlobTarget>) -> Self {
        Self {
            primary,
            archive: None,
            target,
        }
    }

    /// Configures an optional secondary cold-archive bucket (e.g. Backblaze B2).
    ///
    /// When `req.archived` is `true`, the archive bucket is checked first and
    /// primary is used as fallback. When `req.archived` is `false`, primary is
    /// checked first and archive is used as fallback (because Rails did not
    /// always set `archived_at` when moving blobs from R2 to B2).
    pub fn with_archive(mut self, archive: Arc<dyn BlobSource>) -> Self {
        self.archive = Some(archive);
        self
    }

    async fn fetch_source(&self, key: &str, archived: bool) -> Result<Option<Vec<u8>>, BlobCopyError> {
        let (first, second): (&dyn BlobSource, Option<&dyn BlobSource>) = match (archived, self.archive.as_deref()) {
            (true, Some(arch)) => (arch, Some(self.primary.as_ref())),
            (false, Some(arch)) => (self.primary.as_ref(), Some(arch)),
            (_, None) => (self.primary.as_ref(), None),
        };

        if let Some(bytes) = first
            .get(key)
            .await
            .map_err(|e| BlobCopyError::Storage(e.to_string()))?
        {
            return Ok(Some(bytes));
        }
        if let Some(fallback) = second
            && let Some(bytes) = fallback
                .get(key)
                .await
                .map_err(|e| BlobCopyError::Storage(e.to_string()))?
        {
            return Ok(Some(bytes));
        }
        Ok(None)
    }
}

impl BlobCopier for VerifiedBlobCopier {
    fn copy_blob<'a>(&'a self, req: CopyBlobRequest<'a>) -> BoxFuture<'a, Result<CopiedBlob, BlobCopyError>> {
        Box::pin(async move {
            validate_blob_key(req.source_key).map_err(|e| BlobCopyError::Storage(e.to_string()))?;
            validate_blob_key(req.dest_key).map_err(|e| BlobCopyError::Storage(e.to_string()))?;

            let bytes = self
                .fetch_source(req.source_key, req.archived)
                .await?
                .ok_or_else(|| BlobCopyError::NotFound(req.source_key.to_owned()))?;

            let actual_len = bytes.len();
            let actual_u64 = actual_len as u64;

            if let Some(max_bytes) = req.max_bytes
                && actual_len > max_bytes
            {
                return Err(BlobCopyError::TooLarge {
                    max_bytes,
                    actual: actual_u64,
                });
            }

            if let Some(expected) = req.expected_byte_size
                && actual_u64 != expected
            {
                return Err(BlobCopyError::SizeMismatch {
                    expected,
                    actual: actual_u64,
                });
            }

            let expected_sha = req.expected_sha256.trim().to_ascii_lowercase();
            let actual_sha = hex::encode(Sha256::digest(&bytes));
            if actual_sha != expected_sha {
                return Err(BlobCopyError::ChecksumMismatch {
                    expected: expected_sha,
                    actual: actual_sha,
                });
            }

            self.target
                .put(req.dest_key, &bytes, req.content_type)
                .await
                .map_err(|e| BlobCopyError::Storage(e.to_string()))?;

            Ok(CopiedBlob { byte_size: actual_u64 })
        })
    }

    fn delete_blob<'a>(&'a self, dest_key: &'a str) -> BoxFuture<'a, Result<(), BlobCopyError>> {
        Box::pin(async move {
            self.target
                .delete(dest_key)
                .await
                .map_err(|e| BlobCopyError::Storage(e.to_string()))
        })
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Mutex;

    use chrono::TimeZone;

    use super::*;

    fn fixed_now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 5, 10, 14, 30, 0).unwrap()
    }

    #[derive(Default)]
    struct InMemorySource {
        objects: Mutex<HashMap<String, Vec<u8>>>,
        reads: Mutex<Vec<String>>,
    }

    impl InMemorySource {
        fn insert(&self, key: &str, bytes: &[u8]) {
            self.objects.lock().unwrap().insert(key.to_owned(), bytes.to_vec());
        }

        fn reads(&self) -> Vec<String> {
            self.reads.lock().unwrap().clone()
        }
    }

    impl BlobSource for InMemorySource {
        fn get<'a>(&'a self, key: &'a str) -> BoxFuture<'a, Result<Option<Vec<u8>>, BlobStorageError>> {
            let key = key.to_owned();
            Box::pin(async move {
                self.reads.lock().unwrap().push(key.clone());
                Ok(self.objects.lock().unwrap().get(&key).cloned())
            })
        }
    }

    #[derive(Default)]
    struct InMemoryTarget {
        objects: Mutex<HashMap<String, (Vec<u8>, String)>>,
    }

    impl InMemoryTarget {
        fn get(&self, key: &str) -> Option<(Vec<u8>, String)> {
            self.objects.lock().unwrap().get(key).cloned()
        }

        fn len(&self) -> usize {
            self.objects.lock().unwrap().len()
        }
    }

    impl BlobTarget for InMemoryTarget {
        fn put<'a>(
            &'a self,
            key: &'a str,
            bytes: &'a [u8],
            content_type: &'a str,
        ) -> BoxFuture<'a, Result<(), BlobStorageError>> {
            let key = key.to_owned();
            let bytes = bytes.to_vec();
            let content_type = content_type.to_owned();
            Box::pin(async move {
                self.objects.lock().unwrap().insert(key, (bytes, content_type));
                Ok(())
            })
        }

        fn delete<'a>(&'a self, key: &'a str) -> BoxFuture<'a, Result<(), BlobStorageError>> {
            let key = key.to_owned();
            Box::pin(async move {
                self.objects.lock().unwrap().remove(&key);
                Ok(())
            })
        }
    }

    #[test]
    fn blob_key_validation_blocks_traversal_and_bad_chars() {
        assert!(validate_blob_key("books/attachments/team/1/journal_entry/2/abc.pdf").is_ok());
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

    #[tokio::test]
    async fn verified_copier_checks_size_and_sha256_and_supports_hot_cold_fallback() {
        let primary = Arc::new(InMemorySource::default());
        let archive = Arc::new(InMemorySource::default());
        let target = Arc::new(InMemoryTarget::default());

        let hot_bytes = b"%PDF-1.7 hot receipt";
        let hot_sha = hex::encode(Sha256::digest(hot_bytes));
        primary.insert("books/attachments/hot.pdf", hot_bytes);

        let cold_bytes = b"%PDF-1.7 archived receipt";
        let cold_sha = hex::encode(Sha256::digest(cold_bytes));
        archive.insert("books/attachments/cold.pdf", cold_bytes);

        let unflagged_cold_bytes = b"date,account,debit,credit\n2026-01-01,1000,10,0\n";
        let unflagged_cold_sha = hex::encode(Sha256::digest(unflagged_cold_bytes));
        archive.insert("books/csv_uploads/unflagged-cold.csv", unflagged_cold_bytes);

        let copier = VerifiedBlobCopier::new(primary.clone(), target.clone()).with_archive(archive.clone());

        // 1. Hot object succeeds and verifies exact size + sha256.
        let copied = copier
            .copy_blob(CopyBlobRequest {
                source_key: "books/attachments/hot.pdf",
                archived: false,
                dest_key: "companies/c1/attachments/journal_entry/j1/a1.pdf",
                content_type: "application/pdf",
                expected_sha256: &hot_sha.to_uppercase(),
                expected_byte_size: Some(hot_bytes.len() as u64),
                max_bytes: Some(1024),
            })
            .await
            .unwrap();
        assert_eq!(copied.byte_size, hot_bytes.len() as u64);
        assert_eq!(
            target.get("companies/c1/attachments/journal_entry/j1/a1.pdf"),
            Some((hot_bytes.to_vec(), "application/pdf".to_owned()))
        );

        // 2. Archived object reads archive first without touching primary.
        let copied_cold = copier
            .copy_blob(CopyBlobRequest {
                source_key: "books/attachments/cold.pdf",
                archived: true,
                dest_key: "companies/c1/attachments/journal_entry/j1/a2.pdf",
                content_type: "application/pdf",
                expected_sha256: &cold_sha,
                expected_byte_size: Some(cold_bytes.len() as u64),
                max_bytes: Some(1024),
            })
            .await
            .unwrap();
        assert_eq!(copied_cold.byte_size, cold_bytes.len() as u64);
        assert!(!primary.reads().contains(&"books/attachments/cold.pdf".to_owned()));

        // 3. Unflagged archived blob (archived=false, missing from R2, present in B2) falls back to archive.
        let copied_fallback = copier
            .copy_blob(CopyBlobRequest {
                source_key: "books/csv_uploads/unflagged-cold.csv",
                archived: false,
                dest_key: "companies/c1/csv_uploads/u1.csv",
                content_type: "text/csv",
                expected_sha256: &unflagged_cold_sha,
                expected_byte_size: None,
                max_bytes: Some(1024),
            })
            .await
            .unwrap();
        assert_eq!(copied_fallback.byte_size, unflagged_cold_bytes.len() as u64);
        assert_eq!(
            target.get("companies/c1/csv_uploads/u1.csv"),
            Some((unflagged_cold_bytes.to_vec(), "text/csv".to_owned()))
        );

        // 4. Missing object returns NotFound without touching target.
        let count_before = target.len();
        let err = copier
            .copy_blob(CopyBlobRequest {
                source_key: "books/attachments/missing.pdf",
                archived: false,
                dest_key: "companies/c1/attachments/journal_entry/j1/missing.pdf",
                content_type: "application/pdf",
                expected_sha256: &hot_sha,
                expected_byte_size: Some(10),
                max_bytes: Some(1024),
            })
            .await
            .unwrap_err();
        assert_eq!(err, BlobCopyError::NotFound("books/attachments/missing.pdf".into()));
        assert_eq!(target.len(), count_before);

        // 5. Byte size mismatch is rejected before writing to target.
        let err = copier
            .copy_blob(CopyBlobRequest {
                source_key: "books/attachments/hot.pdf",
                archived: false,
                dest_key: "companies/c1/attachments/journal_entry/j1/bad-size.pdf",
                content_type: "application/pdf",
                expected_sha256: &hot_sha,
                expected_byte_size: Some(9999),
                max_bytes: Some(1024),
            })
            .await
            .unwrap_err();
        assert_eq!(
            err,
            BlobCopyError::SizeMismatch {
                expected: 9999,
                actual: hot_bytes.len() as u64
            }
        );
        assert_eq!(target.len(), count_before);

        // 6. Checksum mismatch is rejected before writing to target.
        let wrong_sha = "0".repeat(64);
        let err = copier
            .copy_blob(CopyBlobRequest {
                source_key: "books/attachments/hot.pdf",
                archived: false,
                dest_key: "companies/c1/attachments/journal_entry/j1/bad-sha.pdf",
                content_type: "application/pdf",
                expected_sha256: &wrong_sha,
                expected_byte_size: Some(hot_bytes.len() as u64),
                max_bytes: Some(1024),
            })
            .await
            .unwrap_err();
        assert_eq!(
            err,
            BlobCopyError::ChecksumMismatch {
                expected: wrong_sha,
                actual: hot_sha.clone()
            }
        );
        assert_eq!(target.len(), count_before);

        // 7. Oversized object is rejected before writing to target.
        let err = copier
            .copy_blob(CopyBlobRequest {
                source_key: "books/attachments/hot.pdf",
                archived: false,
                dest_key: "companies/c1/attachments/journal_entry/j1/too-big.pdf",
                content_type: "application/pdf",
                expected_sha256: &hot_sha,
                expected_byte_size: Some(hot_bytes.len() as u64),
                max_bytes: Some(4),
            })
            .await
            .unwrap_err();
        assert_eq!(
            err,
            BlobCopyError::TooLarge {
                max_bytes: 4,
                actual: hot_bytes.len() as u64
            }
        );
        assert_eq!(target.len(), count_before);

        // 8. delete_blob removes an already-written object cleanly.
        copier
            .delete_blob("companies/c1/attachments/journal_entry/j1/a1.pdf")
            .await
            .unwrap();
        assert!(target.get("companies/c1/attachments/journal_entry/j1/a1.pdf").is_none());
    }

    #[tokio::test]
    async fn local_blob_target_writes_reads_deletes_and_blocks_traversal() {
        let dir = tempfile::tempdir().unwrap();
        let target = LocalBlobTarget::new(dir.path());
        let key = "companies/c1/csv_uploads/u1.csv";

        target.put(key, b"date,account\n", "text/csv").await.unwrap();
        let disk_bytes = tokio::fs::read(dir.path().join(key)).await.unwrap();
        assert_eq!(disk_bytes, b"date,account\n");

        target.delete(key).await.unwrap();
        assert!(!dir.path().join(key).exists());
        // Deleting a missing blob is idempotent.
        target.delete(key).await.unwrap();

        assert!(target.put("../escape.csv", b"x", "text/csv").await.is_err());
    }

    #[test]
    fn s3_client_signs_r2_and_b2_urls_and_redacts_credentials_in_debug() {
        let key_id = "AKIA-NEVER-LOG-THIS-KEY-ID";
        let secret = "super-secret-r2-key-never-log-me";
        let cfg = S3ClientConfig {
            endpoint: "https://acct123.r2.cloudflarestorage.com".into(),
            bucket: "rails-books-hot".into(),
            region: "auto".into(),
            access_key_id: key_id.into(),
            secret_access_key: secret.into(),
            path_style: true,
        };
        let cfg_dbg = format!("{cfg:?}");
        assert!(!cfg_dbg.contains(key_id));
        assert!(!cfg_dbg.contains(secret));

        let client = S3BlobClient::new(cfg).unwrap();
        let client_dbg = format!("{client:?}");
        assert!(!client_dbg.contains(key_id));
        assert!(!client_dbg.contains(secret));

        let signed = client
            .sign_get_at(
                "books/attachments/team/1/journal_entry/2/abc.pdf",
                fixed_now(),
                Duration::from_secs(300),
            )
            .unwrap();
        assert!(!signed.as_str().contains(secret));
        assert_eq!(signed.host_str(), Some("acct123.r2.cloudflarestorage.com"));
        assert_eq!(
            signed.path(),
            "/rails-books-hot/books/attachments/team/1/journal_entry/2/abc.pdf"
        );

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
            Some("AKIA-NEVER-LOG-THIS-KEY-ID/20260510/auto/s3/aws4_request")
        );

        // Backblaze B2 S3-compatible endpoint with explicit region.
        let b2 = S3BlobClient::new(S3ClientConfig {
            endpoint: "https://s3.us-west-004.backblazeb2.com".into(),
            bucket: "rails-books-cold".into(),
            region: "us-west-004".into(),
            access_key_id: "b2key".into(),
            secret_access_key: "b2secret".into(),
            path_style: true,
        })
        .unwrap();
        let b2_signed = b2
            .sign_get_at(
                "books/csv_uploads/team/1/deadbeef.csv",
                fixed_now(),
                Duration::from_secs(300),
            )
            .unwrap();
        assert_eq!(b2_signed.host_str(), Some("s3.us-west-004.backblazeb2.com"));
        assert_eq!(
            b2_signed.path(),
            "/rails-books-cold/books/csv_uploads/team/1/deadbeef.csv"
        );
        assert!(b2_signed.as_str().contains("us-west-004"));
        assert!(!b2_signed.as_str().contains("b2secret"));

        // Invalid endpoints and blank fields are rejected.
        assert!(
            S3BlobClient::new(S3ClientConfig {
                endpoint: "ftp://bad.example".into(),
                bucket: "b".into(),
                region: "auto".into(),
                access_key_id: "k".into(),
                secret_access_key: "s".into(),
                path_style: true,
            })
            .is_err()
        );
        assert!(
            S3BlobClient::new(S3ClientConfig {
                endpoint: "https://r2.example".into(),
                bucket: "b".into(),
                region: "auto".into(),
                access_key_id: "k".into(),
                secret_access_key: "".into(),
                path_style: true,
            })
            .is_err()
        );
    }
}
