//! Receipt text extraction, image preprocessing, and cloud OCR adapters
//! (issue #105).
//!
//! All external/I/O operations sit behind traits with deterministic fakes for
//! tests (zero network, zero external binaries required):
//! - [`PdfText`]: extracts the PDF text layer and page count. Defaults to pure-
//!   Rust [`LopdfPdfText`]; an opt-in [`PdftotextCliPdfText`] shells out to
//!   `pdftotext -layout` / `pdfinfo` only when explicitly enabled and present.
//! - [`ImagePreprocessor`]: auto-rotates, flattens alpha onto white, scales
//!   to max 2,200 px width, converts to greyscale, sharpens, and encodes PNG.
//!   Always fails open (`applied = false`) so preprocessing never aborts OCR.
//! - [`Ocr`]: cloud document OCR (Google Document AI when configured,
//!   [`UnconfiguredOcr`] by default). Failing or unconfigured OCR ALWAYS
//!   returns [`OcrOutput::empty()`], never an error.
//!
//! For PDF OCR fallback, we avoid external PDF rasterizer dependencies
//! (`pdftoppm` / poppler) by trimming multi-page PDFs to at most the first 3
//! pages in memory with `lopdf` and sending the PDF bytes directly to [`Ocr`]
//! (Google Document AI accepts `application/pdf` natively).
//!
//! All field parsing, money-to-`Cents` conversion, date validation, scoring,
//! and fallback decisions live in pure [`visibooks_domain::receipt_extract`].

use std::collections::VecDeque;
use std::io::Cursor;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine;
use base64::engine::general_purpose::{STANDARD as BASE64_STANDARD, URL_SAFE_NO_PAD as BASE64_URL};
use image::imageops::FilterType;
use image::{DynamicImage, ImageDecoder, ImageFormat, ImageReader, Rgb, RgbImage};
use ring::rand::SystemRandom;
use ring::signature::{RSA_PKCS1_SHA256, RsaKeyPair};
use serde::Deserialize;
use serde_json::{Value, json};
use visibooks_domain::attachment::AllowedContentType;
use visibooks_domain::receipt_extract::{
    ExtractionCandidate, ExtractionOutcome, build_candidate, build_hint_text, finalize_extraction, pdf_ocr_page_limit,
    should_ocr_pdf, should_try_preprocessed_image_ocr,
};

use crate::mailer::BoxFuture;

pub const DEFAULT_DOCUMENT_AI_LOCATION: &str = "us";
pub const DEFAULT_GOOGLE_TOKEN_URI: &str = "https://oauth2.googleapis.com/token";
const GOOGLE_CLOUD_SCOPE: &str = "https://www.googleapis.com/auth/cloud-platform";
const MAX_PREPROCESSED_WIDTH: u32 = 2_200;
const OCR_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const OCR_REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

// ── PdfText trait & implementations ──────────────────────────────────────────

/// Result of extracting the text layer from a PDF document.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PdfTextOutput {
    pub text: String,
    pub page_count: Option<u32>,
    /// Method name recorded in extraction attempts (e.g. `"lopdf"` or `"pdftotext"`).
    pub method: String,
}

/// Extracts text and page count from raw PDF bytes.
pub trait PdfText: Send + Sync {
    fn extract<'a>(&'a self, pdf_bytes: &'a [u8]) -> BoxFuture<'a, PdfTextOutput>;
}

/// Pure-Rust PDF text-layer extractor backed by `lopdf` (default; no external
/// binaries required).
#[derive(Debug, Default, Clone, Copy)]
pub struct LopdfPdfText;

const MAX_PDF_DECOMPRESSED_BYTES: usize = 16 * 1024 * 1024;

impl LopdfPdfText {
    pub fn extract_sync(pdf_bytes: &[u8]) -> PdfTextOutput {
        let Ok(doc) = lopdf::Document::load_mem(pdf_bytes) else {
            return PdfTextOutput {
                text: String::new(),
                page_count: None,
                method: "lopdf".into(),
            };
        };
        let pages = doc.get_pages();
        let mut page_numbers: Vec<u32> = pages.keys().copied().collect();
        page_numbers.sort_unstable();
        let page_count = u32::try_from(page_numbers.len()).ok().filter(|&n| n > 0);
        let mut out = String::new();
        for page_num in &page_numbers {
            if let Some(&page_id) = pages.get(page_num)
                && let Some(page_text) = extract_lopdf_page_text(&doc, page_id)
                && !page_text.is_empty()
            {
                if !out.is_empty() && !out.ends_with('\n') {
                    out.push('\n');
                }
                out.push_str(&page_text);
            }
        }
        PdfTextOutput {
            text: out,
            page_count,
            method: "lopdf".into(),
        }
    }
}

fn operand_as_f64(obj: &lopdf::Object) -> Option<f64> {
    match obj {
        lopdf::Object::Real(v) => Some(*v),
        lopdf::Object::Integer(v) => Some(*v as f64),
        _ => None,
    }
}

fn append_decoded_operands(out: &mut String, encoding: &lopdf::Encoding<'_>, operands: &[lopdf::Object]) {
    for operand in operands {
        match operand {
            lopdf::Object::String(bytes, _) => {
                if let Ok(decoded) = lopdf::Document::decode_text(encoding, bytes) {
                    out.push_str(&decoded);
                }
            }
            lopdf::Object::Array(items) => {
                for item in items {
                    match item {
                        lopdf::Object::String(bytes, _) => {
                            if let Ok(decoded) = lopdf::Document::decode_text(encoding, bytes) {
                                out.push_str(&decoded);
                            }
                        }
                        lopdf::Object::Real(v) if *v < -180.0 && !out.is_empty() && !out.ends_with([' ', '\n']) => {
                            out.push(' ');
                        }
                        lopdf::Object::Integer(v) if *v < -180 && !out.is_empty() && !out.ends_with([' ', '\n']) => {
                            out.push(' ');
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
}

/// Line-aware PDF text extractor over `lopdf` content streams. Unlike
/// `lopdf::Document::extract_text` (which ignores `Td`/`TD`/`Tm` positioning),
/// this preserves line breaks when text moves vertically and spaces when text
/// jumps horizontally across columns.
fn extract_lopdf_page_text(doc: &lopdf::Document, page_id: lopdf::ObjectId) -> Option<String> {
    let fonts = doc.get_page_fonts(page_id).ok()?;
    let mut encodings = std::collections::BTreeMap::new();
    for (name, font) in fonts {
        if let Ok(enc) = font.get_font_encoding_with_limit(doc, MAX_PDF_DECOMPRESSED_BYTES) {
            encodings.insert(name, enc);
        }
    }
    let content_data = doc
        .get_page_content_with_limit(page_id, MAX_PDF_DECOMPRESSED_BYTES)
        .ok()?;
    let content = lopdf::content::Content::decode(&content_data).ok()?;

    let mut out = String::new();
    let mut current_encoding = None;
    let mut last_tm_y: Option<f64> = None;

    for op in &content.operations {
        match op.operator.as_ref() {
            "BT" => {
                last_tm_y = None;
            }
            "Tf" => {
                if let Some(Ok(font_name)) = op.operands.first().map(lopdf::Object::as_name) {
                    current_encoding = encodings.get(font_name);
                }
            }
            "Td" | "TD" => {
                let dx = op.operands.first().and_then(operand_as_f64).unwrap_or(0.0);
                let dy = op.operands.get(1).and_then(operand_as_f64).unwrap_or(0.0);
                if dy.abs() > 1.0 {
                    if !out.is_empty() && !out.ends_with('\n') {
                        out.push('\n');
                    }
                } else if dx.abs() > 1.0 && !out.is_empty() && !out.ends_with([' ', '\n']) {
                    out.push(' ');
                }
                if let Some(prev_y) = last_tm_y {
                    last_tm_y = Some(prev_y + dy);
                }
            }
            "Tm" => {
                if let Some(y) = op.operands.get(5).and_then(operand_as_f64) {
                    if let Some(prev_y) = last_tm_y {
                        if (y - prev_y).abs() > 1.0 {
                            if !out.is_empty() && !out.ends_with('\n') {
                                out.push('\n');
                            }
                        } else if !out.is_empty() && !out.ends_with([' ', '\n']) {
                            out.push(' ');
                        }
                    }
                    last_tm_y = Some(y);
                }
            }
            "T*" | "ET" => {
                if !out.is_empty() && !out.ends_with('\n') {
                    out.push('\n');
                }
            }
            "Tj" | "TJ" => {
                if let Some(enc) = current_encoding {
                    append_decoded_operands(&mut out, enc, &op.operands);
                }
            }
            "'" => {
                if !out.is_empty() && !out.ends_with('\n') {
                    out.push('\n');
                }
                if let Some(enc) = current_encoding {
                    append_decoded_operands(&mut out, enc, &op.operands);
                }
            }
            "\"" => {
                if !out.is_empty() && !out.ends_with('\n') {
                    out.push('\n');
                }
                if let Some(enc) = current_encoding
                    && let Some(str_op) = op.operands.get(2)
                {
                    append_decoded_operands(&mut out, enc, std::slice::from_ref(str_op));
                }
            }
            _ => {}
        }
    }

    Some(out)
}

impl PdfText for LopdfPdfText {
    fn extract<'a>(&'a self, pdf_bytes: &'a [u8]) -> BoxFuture<'a, PdfTextOutput> {
        let owned = pdf_bytes.to_vec();
        Box::pin(async move {
            tokio::task::spawn_blocking(move || Self::extract_sync(&owned))
                .await
                .unwrap_or_else(|_| PdfTextOutput {
                    text: String::new(),
                    page_count: None,
                    method: "lopdf".into(),
                })
        })
    }
}

/// Opt-in PDF text-layer extractor that shells out to `pdftotext -layout` and
/// `pdfinfo` when present, falling back to pure-Rust [`LopdfPdfText`] if the
/// binary is absent or exits non-zero. Never required.
#[derive(Debug, Default, Clone, Copy)]
pub struct PdftotextCliPdfText;

struct TempFileGuard(std::path::PathBuf);
impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

impl PdftotextCliPdfText {
    fn extract_sync(pdf_bytes: &[u8]) -> PdfTextOutput {
        let path = std::env::temp_dir().join(format!("visibooks-receipt-{}.pdf", visibooks_store::new_id()));
        if std::fs::write(&path, pdf_bytes).is_err() {
            return LopdfPdfText::extract_sync(pdf_bytes);
        }
        let _guard = TempFileGuard(path.clone());

        let page_count = std::process::Command::new("pdfinfo")
            .arg(&path)
            .output()
            .ok()
            .filter(|out| out.status.success())
            .and_then(|out| parse_pdfinfo_page_count(&String::from_utf8_lossy(&out.stdout)));

        match std::process::Command::new("pdftotext")
            .args(["-layout"])
            .arg(&path)
            .arg("-")
            .output()
        {
            Ok(out) if out.status.success() => PdfTextOutput {
                text: String::from_utf8_lossy(&out.stdout).into_owned(),
                page_count: page_count.or_else(|| LopdfPdfText::extract_sync(pdf_bytes).page_count),
                method: "pdftotext".into(),
            },
            _ => {
                let mut fallback = LopdfPdfText::extract_sync(pdf_bytes);
                if fallback.page_count.is_none() {
                    fallback.page_count = page_count;
                }
                fallback
            }
        }
    }
}

fn parse_pdfinfo_page_count(stdout: &str) -> Option<u32> {
    for line in stdout.lines() {
        if let Some(rest) = line.strip_prefix("Pages:") {
            return rest.trim().parse::<u32>().ok().filter(|&n| n > 0);
        }
    }
    None
}

impl PdfText for PdftotextCliPdfText {
    fn extract<'a>(&'a self, pdf_bytes: &'a [u8]) -> BoxFuture<'a, PdfTextOutput> {
        let owned = pdf_bytes.to_vec();
        Box::pin(async move {
            tokio::task::spawn_blocking(move || Self::extract_sync(&owned))
                .await
                .unwrap_or_else(|_| PdfTextOutput {
                    text: String::new(),
                    page_count: None,
                    method: "pdftotext".into(),
                })
        })
    }
}

/// Deterministic in-memory fake [`PdfText`] for tests.
#[derive(Debug, Clone, Default)]
pub struct FakePdfText {
    default_output: Arc<Mutex<PdfTextOutput>>,
    queue: Arc<Mutex<VecDeque<PdfTextOutput>>>,
    calls: Arc<Mutex<Vec<usize>>>,
}

impl FakePdfText {
    pub fn with_output(output: PdfTextOutput) -> Self {
        Self {
            default_output: Arc::new(Mutex::new(output)),
            queue: Arc::new(Mutex::new(VecDeque::new())),
            calls: Arc::new(Mutex::new(Vec::new())),
        }
    }

    pub fn push_output(&self, output: PdfTextOutput) {
        self.queue.lock().unwrap_or_else(|e| e.into_inner()).push_back(output);
    }

    pub fn call_count(&self) -> usize {
        self.calls.lock().unwrap_or_else(|e| e.into_inner()).len()
    }
}

impl PdfText for FakePdfText {
    fn extract<'a>(&'a self, pdf_bytes: &'a [u8]) -> BoxFuture<'a, PdfTextOutput> {
        self.calls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(pdf_bytes.len());
        let next = self
            .queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pop_front()
            .unwrap_or_else(|| self.default_output.lock().unwrap_or_else(|e| e.into_inner()).clone());
        Box::pin(async move { next })
    }
}

// ── ImagePreprocessor trait & implementations ────────────────────────────────

/// Result of attempting receipt image preprocessing before OCR.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreprocessedImage {
    pub bytes: Vec<u8>,
    pub content_type: String,
    pub applied: bool,
}

/// Pure-image preprocessing hook (auto-rotate, flatten alpha onto white,
/// scale to max 2,200 px width, greyscale, sharpen, encode PNG).
pub trait ImagePreprocessor: Send + Sync {
    fn preprocess(&self, bytes: &[u8], content_type: &str) -> PreprocessedImage;
}

/// Pure-Rust image preprocessor backed by the `image` crate (default).
/// Fails open (`applied: false`) on unsupported/corrupt inputs so OCR still
/// runs on the original bytes.
#[derive(Debug, Default, Clone, Copy)]
pub struct RustImagePreprocessor;

impl ImagePreprocessor for RustImagePreprocessor {
    fn preprocess(&self, bytes: &[u8], content_type: &str) -> PreprocessedImage {
        if !matches!(content_type, "image/png" | "image/jpeg" | "image/gif" | "image/webp") {
            return PreprocessedImage {
                bytes: bytes.to_vec(),
                content_type: content_type.to_owned(),
                applied: false,
            };
        }

        match preprocess_image_bytes(bytes) {
            Ok(png_bytes) => PreprocessedImage {
                bytes: png_bytes,
                content_type: "image/png".into(),
                applied: true,
            },
            Err(err) => {
                tracing::warn!(content_type = %content_type, error = %err, "receipt image preprocessing skipped");
                PreprocessedImage {
                    bytes: bytes.to_vec(),
                    content_type: content_type.to_owned(),
                    applied: false,
                }
            }
        }
    }
}

fn preprocess_image_bytes(bytes: &[u8]) -> anyhow::Result<Vec<u8>> {
    let reader = ImageReader::new(Cursor::new(bytes)).with_guessed_format()?;
    let mut decoder = reader.into_decoder()?;
    let orientation = decoder.orientation().ok();
    let mut img = DynamicImage::from_decoder(decoder)?;

    if let Some(orient) = orientation {
        img.apply_orientation(orient);
    }

    if img.color().has_alpha() {
        img = flatten_alpha_on_white(&img);
    }

    if img.width() > MAX_PREPROCESSED_WIDTH {
        img = img.resize(MAX_PREPROCESSED_WIDTH, u32::MAX, FilterType::Lanczos3);
    }

    let grey = img.grayscale();
    let sharpened = grey.unsharpen(1.0, 1);

    let mut out = Vec::new();
    sharpened.write_to(&mut Cursor::new(&mut out), ImageFormat::Png)?;
    Ok(out)
}

fn flatten_alpha_on_white(img: &DynamicImage) -> DynamicImage {
    let rgba = img.to_rgba8();
    let (w, h) = rgba.dimensions();
    let mut rgb = RgbImage::new(w, h);
    for (x, y, px) in rgba.enumerate_pixels() {
        let a = u16::from(px[3]);
        let inv_a = 255u16 - a;
        let r = ((u16::from(px[0]) * a + 255 * inv_a + 127) / 255) as u8;
        let g = ((u16::from(px[1]) * a + 255 * inv_a + 127) / 255) as u8;
        let b = ((u16::from(px[2]) * a + 255 * inv_a + 127) / 255) as u8;
        rgb.put_pixel(x, y, Rgb([r, g, b]));
    }
    DynamicImage::ImageRgb8(rgb)
}

/// No-op preprocessor (always returns `applied: false`).
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopImagePreprocessor;

impl ImagePreprocessor for NoopImagePreprocessor {
    fn preprocess(&self, bytes: &[u8], content_type: &str) -> PreprocessedImage {
        PreprocessedImage {
            bytes: bytes.to_vec(),
            content_type: content_type.to_owned(),
            applied: false,
        }
    }
}

/// Deterministic test fake for [`ImagePreprocessor`].
#[derive(Debug, Clone)]
pub struct FakeImagePreprocessor {
    applied: bool,
    output_bytes: Vec<u8>,
    output_content_type: String,
    calls: Arc<Mutex<Vec<String>>>,
}

impl FakeImagePreprocessor {
    pub fn applied_png(output_bytes: Vec<u8>) -> Self {
        Self {
            applied: true,
            output_bytes,
            output_content_type: "image/png".into(),
            calls: Arc::new(Mutex::new(Vec::new())),
        }
    }

    pub fn not_applied() -> Self {
        Self {
            applied: false,
            output_bytes: Vec::new(),
            output_content_type: "image/png".into(),
            calls: Arc::new(Mutex::new(Vec::new())),
        }
    }

    pub fn call_count(&self) -> usize {
        self.calls.lock().unwrap_or_else(|e| e.into_inner()).len()
    }
}

impl ImagePreprocessor for FakeImagePreprocessor {
    fn preprocess(&self, bytes: &[u8], content_type: &str) -> PreprocessedImage {
        self.calls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(content_type.to_owned());
        if self.applied {
            PreprocessedImage {
                bytes: self.output_bytes.clone(),
                content_type: self.output_content_type.clone(),
                applied: true,
            }
        } else {
            PreprocessedImage {
                bytes: bytes.to_vec(),
                content_type: content_type.to_owned(),
                applied: false,
            }
        }
    }
}

// ── Ocr trait & implementations ──────────────────────────────────────────────

/// Request passed to an [`Ocr`] adapter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OcrRequest {
    pub bytes: Vec<u8>,
    pub content_type: String,
}

/// Result returned by an [`Ocr`] adapter. Unconfigured or failing OCR always
/// returns [`OcrOutput::empty()`], never an error.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OcrOutput {
    pub success: bool,
    pub text: Option<String>,
    pub page_count: Option<u32>,
    pub method: Option<String>,
}

impl OcrOutput {
    pub fn empty() -> Self {
        Self::default()
    }

    pub fn ok(text: impl Into<String>, page_count: Option<u32>, method: impl Into<String>) -> Self {
        let text = text.into();
        let non_empty = !text.trim().is_empty();
        Self {
            success: non_empty,
            text: non_empty.then_some(text),
            page_count,
            method: non_empty.then(|| method.into()),
        }
    }
}

/// Cloud document OCR adapter trait. Unconfigured or failing implementations
/// must return [`OcrOutput::empty()`] and never raise an error.
pub trait Ocr: Send + Sync {
    fn recognize<'a>(&'a self, req: &'a OcrRequest) -> BoxFuture<'a, OcrOutput>;
}

/// Default OCR adapter when no cloud OCR provider is configured. Always
/// returns no text with zero network activity.
#[derive(Debug, Default, Clone, Copy)]
pub struct UnconfiguredOcr;

impl Ocr for UnconfiguredOcr {
    fn recognize<'a>(&'a self, _req: &'a OcrRequest) -> BoxFuture<'a, OcrOutput> {
        Box::pin(async { OcrOutput::empty() })
    }
}

/// Configuration for [`DocumentAiOcr`] (Google Cloud Document AI).
#[derive(Clone)]
pub struct DocumentAiConfig {
    pub project_id: String,
    pub processor_id: String,
    pub location: String,
    /// Raw Google service account JSON key (never logged).
    pub credentials_json: Option<String>,
    /// Optional explicit endpoint override (for local HTTP tests).
    pub endpoint_override: Option<String>,
    /// Optional static bearer token override (for local HTTP tests).
    pub bearer_token_override: Option<String>,
}

impl std::fmt::Debug for DocumentAiConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DocumentAiConfig")
            .field("project_id", &self.project_id)
            .field("processor_id", &self.processor_id)
            .field("location", &self.location)
            .field("has_credentials", &self.credentials_json.is_some())
            .field("endpoint_override", &self.endpoint_override)
            .finish()
    }
}

#[derive(Deserialize)]
struct ServiceAccountKey {
    client_email: String,
    private_key: String,
    token_uri: Option<String>,
}

struct CachedAccessToken {
    token: String,
    expires_at: Instant,
}

/// Live Google Cloud Document AI OCR adapter. Never returns an error: any
/// auth, transport, HTTP, or response failure logs a warning and returns
/// [`OcrOutput::empty()`].
pub struct DocumentAiOcr {
    client: reqwest::Client,
    endpoint: String,
    service_account: Option<ParsedServiceAccount>,
    static_bearer: Option<String>,
    cached_token: tokio::sync::Mutex<Option<CachedAccessToken>>,
}

struct ParsedServiceAccount {
    client_email: String,
    token_uri: String,
    key_pair: RsaKeyPair,
}

impl DocumentAiOcr {
    pub fn new(config: DocumentAiConfig) -> anyhow::Result<Self> {
        let project_id = config.project_id.trim();
        let processor_id = config.processor_id.trim();
        let location = if config.location.trim().is_empty() {
            DEFAULT_DOCUMENT_AI_LOCATION
        } else {
            config.location.trim()
        };
        if config.endpoint_override.is_none() && (project_id.is_empty() || processor_id.is_empty()) {
            anyhow::bail!("Google Document AI project_id and processor_id must not be empty");
        }
        let endpoint = config.endpoint_override.unwrap_or_else(|| {
            format!(
                "https://{location}-documentai.googleapis.com/v1/projects/{project_id}/locations/{location}/processors/{processor_id}:process"
            )
        });
        let service_account = match config.credentials_json.as_deref() {
            Some(raw) => {
                let parsed: ServiceAccountKey = serde_json::from_str(raw)
                    .map_err(|_| anyhow::anyhow!("invalid Google Cloud service account credentials JSON"))?;
                let der = decode_pkcs8_pem(&parsed.private_key)?;
                let key_pair = RsaKeyPair::from_pkcs8(&der)
                    .map_err(|_| anyhow::anyhow!("invalid PKCS#8 RSA private key in Google Cloud credentials"))?;
                let token_uri = parsed
                    .token_uri
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| DEFAULT_GOOGLE_TOKEN_URI.to_owned());
                Some(ParsedServiceAccount {
                    client_email: parsed.client_email,
                    token_uri,
                    key_pair,
                })
            }
            None => None,
        };
        if service_account.is_none() && config.bearer_token_override.is_none() {
            anyhow::bail!("Google Document AI requires credentials_json");
        }
        let client = reqwest::Client::builder()
            .connect_timeout(OCR_CONNECT_TIMEOUT)
            .timeout(OCR_REQUEST_TIMEOUT)
            .build()?;
        Ok(Self {
            client,
            endpoint,
            service_account,
            static_bearer: config.bearer_token_override,
            cached_token: tokio::sync::Mutex::new(None),
        })
    }

    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    async fn bearer_token(&self) -> anyhow::Result<String> {
        if let Some(ref static_tok) = self.static_bearer {
            return Ok(static_tok.clone());
        }
        let Some(ref sa) = self.service_account else {
            anyhow::bail!("no Google Cloud credentials configured");
        };

        let mut guard = self.cached_token.lock().await;
        if let Some(ref cached) = *guard
            && Instant::now() < cached.expires_at
        {
            return Ok(cached.token.clone());
        }

        let assertion = build_google_jwt_assertion(sa)?;
        let resp = self
            .client
            .post(&sa.token_uri)
            .form(&[
                ("grant_type", "urn:ietf:params:oauth:grant-type:jwt-bearer"),
                ("assertion", assertion.as_str()),
            ])
            .send()
            .await?;
        if !resp.status().is_success() {
            anyhow::bail!("Google OAuth token exchange returned HTTP {}", resp.status().as_u16());
        }
        let body: Value = resp.json().await?;
        let token = body["access_token"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow::anyhow!("Google OAuth token response missing access_token"))?
            .to_owned();
        let expires_in = body["expires_in"].as_u64().unwrap_or(3600).saturating_sub(60).max(30);
        *guard = Some(CachedAccessToken {
            token: token.clone(),
            expires_at: Instant::now() + Duration::from_secs(expires_in),
        });
        Ok(token)
    }

    async fn recognize_inner(&self, req: &OcrRequest) -> anyhow::Result<OcrOutput> {
        let token = self.bearer_token().await?;
        let mime_type = normalize_ocr_mime_type(&req.content_type);
        let content = BASE64_STANDARD.encode(&req.bytes);
        let payload = json!({
            "rawDocument": {
                "content": content,
                "mimeType": mime_type,
            }
        });

        let resp = self
            .client
            .post(&self.endpoint)
            .bearer_auth(token)
            .json(&payload)
            .send()
            .await?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            let snippet: String = body.chars().take(200).collect();
            anyhow::bail!("Document AI API error {}: {}", status.as_u16(), snippet);
        }
        let data: Value = resp.json().await?;
        let document = &data["document"];
        let text = document["text"].as_str().unwrap_or("").to_owned();
        let page_count = document["pages"]
            .as_array()
            .and_then(|arr| u32::try_from(arr.len()).ok())
            .filter(|&n| n > 0);
        Ok(OcrOutput::ok(text, page_count, "document_ai_ocr"))
    }
}

impl Ocr for DocumentAiOcr {
    fn recognize<'a>(&'a self, req: &'a OcrRequest) -> BoxFuture<'a, OcrOutput> {
        Box::pin(async move {
            match self.recognize_inner(req).await {
                Ok(out) => out,
                Err(err) => {
                    tracing::warn!(error = %err, "receipt OCR call failed; falling back without OCR text");
                    OcrOutput::empty()
                }
            }
        })
    }
}

fn normalize_ocr_mime_type(ct: &str) -> &str {
    if ct.eq_ignore_ascii_case("image/jpg") {
        "image/jpeg"
    } else {
        ct
    }
}

fn decode_pkcs8_pem(pem: &str) -> anyhow::Result<Vec<u8>> {
    let mut b64 = String::new();
    let mut in_body = false;
    for line in pem.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("-----BEGIN ") {
            in_body = true;
            continue;
        }
        if trimmed.starts_with("-----END ") {
            break;
        }
        if in_body {
            b64.push_str(trimmed);
        }
    }
    if b64.is_empty() {
        anyhow::bail!("PEM private key contains no body");
    }
    BASE64_STANDARD
        .decode(&b64)
        .map_err(|_| anyhow::anyhow!("invalid base64 in PEM private key"))
}

fn build_google_jwt_assertion(sa: &ParsedServiceAccount) -> anyhow::Result<String> {
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    let header = BASE64_URL.encode(br#"{"alg":"RS256","typ":"JWT"}"#);
    let claims = json!({
        "iss": sa.client_email,
        "scope": GOOGLE_CLOUD_SCOPE,
        "aud": sa.token_uri,
        "iat": now,
        "exp": now + 3600,
    });
    let payload = BASE64_URL.encode(serde_json::to_vec(&claims)?);
    let signing_input = format!("{header}.{payload}");
    let rng = SystemRandom::new();
    let mut sig = vec![0u8; sa.key_pair.public().modulus_len()];
    sa.key_pair
        .sign(&RSA_PKCS1_SHA256, &rng, signing_input.as_bytes(), &mut sig)
        .map_err(|_| anyhow::anyhow!("failed signing Google service account JWT"))?;
    let sig_b64 = BASE64_URL.encode(&sig);
    Ok(format!("{signing_input}.{sig_b64}"))
}

/// Deterministic in-memory fake [`Ocr`] for tests (zero network).
#[derive(Debug, Clone, Default)]
pub struct FakeOcr {
    default_output: Arc<Mutex<OcrOutput>>,
    queue: Arc<Mutex<VecDeque<OcrOutput>>>,
    calls: Arc<Mutex<Vec<OcrRequest>>>,
}

impl FakeOcr {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_default(output: OcrOutput) -> Self {
        Self {
            default_output: Arc::new(Mutex::new(output)),
            queue: Arc::new(Mutex::new(VecDeque::new())),
            calls: Arc::new(Mutex::new(Vec::new())),
        }
    }

    pub fn push_output(&self, output: OcrOutput) {
        self.queue.lock().unwrap_or_else(|e| e.into_inner()).push_back(output);
    }

    pub fn calls(&self) -> Vec<OcrRequest> {
        self.calls.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn call_count(&self) -> usize {
        self.calls.lock().unwrap_or_else(|e| e.into_inner()).len()
    }
}

impl Ocr for FakeOcr {
    fn recognize<'a>(&'a self, req: &'a OcrRequest) -> BoxFuture<'a, OcrOutput> {
        self.calls.lock().unwrap_or_else(|e| e.into_inner()).push(req.clone());
        let next = self
            .queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pop_front()
            .unwrap_or_else(|| self.default_output.lock().unwrap_or_else(|e| e.into_inner()).clone());
        Box::pin(async move { next })
    }
}

// ── PDF trimming helper (max 3 pages, zero system dependencies) ──────────────

/// Trims a PDF in memory to at most `max_pages` pages using `lopdf`. If the
/// input has `<= max_pages` pages or is not parseable by `lopdf`, returns the
/// original bytes unchanged so the OCR adapter still receives them.
pub fn trim_pdf_to_max_pages(pdf_bytes: &[u8], max_pages: u32) -> Vec<u8> {
    let Ok(mut doc) = lopdf::Document::load_mem(pdf_bytes) else {
        return pdf_bytes.to_vec();
    };
    let mut page_numbers: Vec<u32> = doc.get_pages().keys().copied().collect();
    page_numbers.sort_unstable();
    let total = u32::try_from(page_numbers.len()).unwrap_or(0);
    if total <= max_pages {
        return pdf_bytes.to_vec();
    }
    let to_delete: Vec<u32> = page_numbers.into_iter().skip(max_pages as usize).collect();
    doc.delete_pages(&to_delete);
    let mut out = Vec::new();
    match doc.save_to(&mut out) {
        Ok(()) if !out.is_empty() => out,
        _ => pdf_bytes.to_vec(),
    }
}

// ── Receipt extraction orchestrator ──────────────────────────────────────────

/// Input metadata and bytes for extracting one receipt document.
pub struct ReceiptExtractInput<'a> {
    pub bytes: &'a [u8],
    pub content_type: AllowedContentType,
    pub filename: Option<&'a str>,
    pub email_subject: Option<&'a str>,
}

/// Runs the full receipt extraction pipeline (PDF text + optional OCR fallback,
/// or image OCR + optional preprocessed image OCR fallback, plus metadata
/// candidate) and returns the pure scored [`ExtractionOutcome`].
pub async fn extract_receipt(
    input: ReceiptExtractInput<'_>,
    pdf_text: &Arc<dyn PdfText>,
    ocr: &Arc<dyn Ocr>,
    preprocessor: &Arc<dyn ImagePreprocessor>,
) -> ExtractionOutcome {
    let started = Instant::now();
    let hint_text = build_hint_text(input.filename, input.email_subject);

    let (mut candidates, page_count) = if input.content_type == AllowedContentType::Pdf {
        build_pdf_candidates(input.bytes, &hint_text, pdf_text, ocr).await
    } else {
        let candidates =
            build_image_candidates(input.bytes, input.content_type.as_str(), &hint_text, ocr, preprocessor).await;
        (candidates, Some(1))
    };

    candidates.push(build_candidate(None, "metadata", page_count, &hint_text, "metadata"));

    let duration_ms = i32::try_from(started.elapsed().as_millis()).unwrap_or(i32::MAX);
    finalize_extraction(&candidates, page_count, duration_ms)
}

async fn build_pdf_candidates(
    pdf_bytes: &[u8],
    hint_text: &str,
    pdf_text: &Arc<dyn PdfText>,
    ocr: &Arc<dyn Ocr>,
) -> (Vec<ExtractionCandidate>, Option<u32>) {
    let pdf_out = pdf_text.extract(pdf_bytes).await;
    let page_count = pdf_out.page_count;
    let text_method = if pdf_out.method.trim().is_empty() {
        "pdftotext".to_owned()
    } else {
        pdf_out.method
    };

    let text_candidate = build_candidate(
        Some(pdf_out.text.as_str()),
        text_method,
        page_count,
        hint_text,
        "pdf_text",
    );

    let mut candidates = vec![text_candidate];
    if should_ocr_pdf(&pdf_out.text, &candidates[0]) {
        let max_pages = pdf_ocr_page_limit(page_count);
        let owned_pdf = pdf_bytes.to_vec();
        let trimmed = tokio::task::spawn_blocking(move || trim_pdf_to_max_pages(&owned_pdf, max_pages))
            .await
            .unwrap_or_else(|_| pdf_bytes.to_vec());

        let ocr_req = OcrRequest {
            bytes: trimmed,
            content_type: "application/pdf".into(),
        };
        let ocr_out = ocr.recognize(&ocr_req).await;
        if ocr_out.success
            && let Some(ref text) = ocr_out.text
            && !text.trim().is_empty()
        {
            let ocr_method = match ocr_out.method.as_deref() {
                None | Some("") | Some("document_ai_ocr") => "document_ai_ocr_pdf".to_owned(),
                Some(other) => other.to_owned(),
            };
            candidates.push(build_candidate(
                Some(text.as_str()),
                ocr_method,
                page_count.or(ocr_out.page_count),
                hint_text,
                "pdf_ocr",
            ));
        }
    }

    (candidates, page_count)
}

async fn build_image_candidates(
    image_bytes: &[u8],
    content_type: &str,
    hint_text: &str,
    ocr: &Arc<dyn Ocr>,
    preprocessor: &Arc<dyn ImagePreprocessor>,
) -> Vec<ExtractionCandidate> {
    let mut candidates = Vec::new();

    let orig_req = OcrRequest {
        bytes: image_bytes.to_vec(),
        content_type: content_type.to_owned(),
    };
    let orig_ocr = ocr.recognize(&orig_req).await;
    if orig_ocr.success
        && let Some(ref text) = orig_ocr.text
        && !text.trim().is_empty()
    {
        let method = orig_ocr
            .method
            .filter(|m| !m.trim().is_empty())
            .unwrap_or_else(|| "document_ai_ocr".into());
        candidates.push(build_candidate(
            Some(text.as_str()),
            method,
            orig_ocr.page_count.or(Some(1)),
            hint_text,
            "image_ocr_original",
        ));
    }

    let original_candidate = candidates.first();
    let owned_bytes = image_bytes.to_vec();
    let owned_ct = content_type.to_owned();
    let preprocessor_clone = Arc::clone(preprocessor);
    let preprocessed = tokio::task::spawn_blocking(move || preprocessor_clone.preprocess(&owned_bytes, &owned_ct))
        .await
        .unwrap_or_else(|_| PreprocessedImage {
            bytes: image_bytes.to_vec(),
            content_type: content_type.to_owned(),
            applied: false,
        });

    if should_try_preprocessed_image_ocr(original_candidate, preprocessed.applied) {
        let pre_req = OcrRequest {
            bytes: preprocessed.bytes,
            content_type: preprocessed.content_type,
        };
        let pre_ocr = ocr.recognize(&pre_req).await;
        if pre_ocr.success
            && let Some(ref text) = pre_ocr.text
            && !text.trim().is_empty()
        {
            let method = match pre_ocr.method.as_deref() {
                None | Some("") | Some("document_ai_ocr") => "document_ai_ocr_preprocessed".to_owned(),
                Some(other) => other.to_owned(),
            };
            candidates.push(build_candidate(
                Some(text.as_str()),
                method,
                pre_ocr.page_count.or(Some(1)),
                hint_text,
                "image_ocr_preprocessed",
            ));
        }
    }

    candidates
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgba;
    use visibooks_domain::receipt_extract::ConfidenceLevel;

    fn make_rgba_png(width: u32, height: u32) -> Vec<u8> {
        let mut img = image::RgbaImage::new(width, height);
        for (x, y, px) in img.enumerate_pixels_mut() {
            *px = if (x + y) % 2 == 0 {
                Rgba([20, 40, 60, 128])
            } else {
                Rgba([0, 0, 0, 0])
            };
        }
        let mut out = Vec::new();
        DynamicImage::ImageRgba8(img)
            .write_to(&mut Cursor::new(&mut out), ImageFormat::Png)
            .unwrap();
        out
    }

    #[test]
    fn rust_image_preprocessor_flattens_resizes_greyscales_and_encodes_png() {
        let wide_rgba = make_rgba_png(2_600, 1_300);
        let res = RustImagePreprocessor.preprocess(&wide_rgba, "image/png");
        assert!(res.applied);
        assert_eq!(res.content_type, "image/png");
        let decoded = image::load_from_memory(&res.bytes).unwrap();
        assert_eq!(decoded.width(), MAX_PREPROCESSED_WIDTH);
        assert_eq!(decoded.height(), 1_100);
        assert!(!decoded.color().has_alpha());
        assert_eq!(decoded.color().channel_count(), 1, "expected greyscale output");
    }

    #[test]
    fn rust_image_preprocessor_fails_open_on_invalid_or_non_image_bytes() {
        let res = RustImagePreprocessor.preprocess(b"not a real png", "image/png");
        assert!(!res.applied);
        assert_eq!(res.bytes, b"not a real png");

        let pdf = RustImagePreprocessor.preprocess(b"%PDF-1.7", "application/pdf");
        assert!(!pdf.applied);
    }

    #[tokio::test]
    async fn extracts_image_receipt_via_ocr_matching_rails_spec() {
        let pdf_text: Arc<dyn PdfText> = Arc::new(LopdfPdfText);
        let ocr = Arc::new(FakeOcr::with_default(OcrOutput::ok(
            "NORTHWIND SUPPLY\n06/26/2026\nTOTAL $364.18\nCARD ENDING 4821\n",
            Some(1),
            "document_ai_ocr",
        )));
        let ocr_dyn: Arc<dyn Ocr> = ocr.clone();
        let pre: Arc<dyn ImagePreprocessor> = Arc::new(FakeImagePreprocessor::not_applied());

        let outcome = extract_receipt(
            ReceiptExtractInput {
                bytes: b"fake image content",
                content_type: AllowedContentType::Png,
                filename: Some("receipt.png"),
                email_subject: Some("Northwind receipt"),
            },
            &pdf_text,
            &ocr_dyn,
            &pre,
        )
        .await;

        assert!(outcome.success);
        assert_eq!(outcome.method, "document_ai_ocr");
        assert_eq!(outcome.confidence_level, ConfidenceLevel::High);
        assert_eq!(outcome.fields.merchant_name.unwrap().value, "NORTHWIND SUPPLY");
        assert_eq!(outcome.fields.total.unwrap().value.0, 36_418);
        assert_eq!(outcome.fields.transaction_date.unwrap().value.to_string(), "2026-06-26");
        assert_eq!(outcome.fields.card_last4.unwrap().value, "4821");
        assert_eq!(ocr.call_count(), 1);
    }

    #[tokio::test]
    async fn prefers_preprocessed_image_ocr_when_original_ocr_is_weak() {
        let pdf_text: Arc<dyn PdfText> = Arc::new(LopdfPdfText);
        let ocr = Arc::new(FakeOcr::new());
        ocr.push_output(OcrOutput::ok("TOTAL $364.18\n", Some(1), "document_ai_ocr"));
        ocr.push_output(OcrOutput::ok(
            "NORTHWIND SUPPLY\n06/26/2026\nTOTAL $364.18\nCARD ENDING 4821\n",
            Some(1),
            "document_ai_ocr",
        ));
        let ocr_dyn: Arc<dyn Ocr> = ocr.clone();
        let pre: Arc<dyn ImagePreprocessor> = Arc::new(FakeImagePreprocessor::applied_png(b"preprocessed".to_vec()));

        let outcome = extract_receipt(
            ReceiptExtractInput {
                bytes: b"fake image content",
                content_type: AllowedContentType::Png,
                filename: Some("receipt.png"),
                email_subject: Some("Northwind receipt"),
            },
            &pdf_text,
            &ocr_dyn,
            &pre,
        )
        .await;

        assert!(outcome.success);
        assert_eq!(outcome.method, "document_ai_ocr_preprocessed");
        assert_eq!(outcome.fields.merchant_name.unwrap().value, "NORTHWIND SUPPLY");
        assert_eq!(
            outcome.extraction_result["_meta"]["attempts"].as_array().unwrap().len(),
            3
        );
        assert_eq!(ocr.call_count(), 2);
        assert_eq!(ocr.calls()[1].bytes, b"preprocessed");
        assert_eq!(ocr.calls()[1].content_type, "image/png");
    }

    #[tokio::test]
    async fn falls_back_to_ocr_for_weak_text_pdf() {
        let pdf_text: Arc<dyn PdfText> = Arc::new(FakePdfText::with_output(PdfTextOutput {
            text: String::new(),
            page_count: Some(1),
            method: "pdftotext".into(),
        }));
        let ocr = Arc::new(FakeOcr::with_default(OcrOutput::ok(
            "CASCADE LUMBER\n06/27/2026\nTOTAL $123.45\n",
            Some(1),
            "document_ai_ocr",
        )));
        let ocr_dyn: Arc<dyn Ocr> = ocr.clone();
        let pre: Arc<dyn ImagePreprocessor> = Arc::new(NoopImagePreprocessor);

        let outcome = extract_receipt(
            ReceiptExtractInput {
                bytes: b"%PDF-1.7 fake",
                content_type: AllowedContentType::Pdf,
                filename: Some("receipt.pdf"),
                email_subject: Some("Receipt PDF"),
            },
            &pdf_text,
            &ocr_dyn,
            &pre,
        )
        .await;

        assert!(outcome.success);
        assert_eq!(outcome.method, "document_ai_ocr_pdf");
        assert_eq!(outcome.confidence_level, ConfidenceLevel::High);
        assert_eq!(outcome.fields.merchant_name.unwrap().value, "CASCADE LUMBER");
        assert_eq!(outcome.fields.total.unwrap().value.0, 12_345);
        assert_eq!(outcome.fields.transaction_date.unwrap().value.to_string(), "2026-06-27");
        assert_eq!(ocr.call_count(), 1);
        assert_eq!(ocr.calls()[0].content_type, "application/pdf");
    }

    #[tokio::test]
    async fn keeps_pdf_text_path_without_calling_ocr_when_strong() {
        let pdf_text: Arc<dyn PdfText> = Arc::new(FakePdfText::with_output(PdfTextOutput {
            text: "PINES HARDWARE STORE\n06/28/2026\nSUBTOTAL $69.40\nTAX $7.00\nTOTAL $76.40\n".into(),
            page_count: Some(1),
            method: "pdftotext".into(),
        }));
        let ocr = Arc::new(FakeOcr::new());
        let ocr_dyn: Arc<dyn Ocr> = ocr.clone();
        let pre: Arc<dyn ImagePreprocessor> = Arc::new(NoopImagePreprocessor);

        let outcome = extract_receipt(
            ReceiptExtractInput {
                bytes: b"%PDF-1.7 fake",
                content_type: AllowedContentType::Pdf,
                filename: Some("receipt.pdf"),
                email_subject: Some("Receipt PDF"),
            },
            &pdf_text,
            &ocr_dyn,
            &pre,
        )
        .await;

        assert!(outcome.success);
        assert_eq!(outcome.method, "pdftotext");
        assert_eq!(ocr.call_count(), 0, "OCR must not be called for strong PDF text");
        let attempts: Vec<&str> = outcome.extraction_result["_meta"]["attempts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a["attempt"].as_str().unwrap())
            .collect();
        assert_eq!(attempts, vec!["pdf_text", "metadata"]);
        assert_eq!(outcome.fields.merchant_name.unwrap().value, "PINES HARDWARE STORE");
        assert_eq!(outcome.fields.total.unwrap().value.0, 7_640);
        assert_eq!(outcome.fields.tax.unwrap().value.0, 700);
    }

    #[tokio::test]
    async fn falls_back_to_metadata_when_image_ocr_unavailable() {
        let pdf_text: Arc<dyn PdfText> = Arc::new(LopdfPdfText);
        let ocr: Arc<dyn Ocr> = Arc::new(UnconfiguredOcr);
        let pre: Arc<dyn ImagePreprocessor> = Arc::new(FakeImagePreprocessor::not_applied());

        let outcome = extract_receipt(
            ReceiptExtractInput {
                bytes: b"fake image content",
                content_type: AllowedContentType::Png,
                filename: Some("northwind-receipt.png"),
                email_subject: Some("Receipt from Northwind"),
            },
            &pdf_text,
            &ocr,
            &pre,
        )
        .await;

        assert!(outcome.success);
        assert_eq!(outcome.method, "metadata");
        assert_eq!(outcome.extraction_result["merchant_name"]["source"], "metadata");
    }
}
