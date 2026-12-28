use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, bail};
use clap::{ArgAction, Parser, Subcommand};
use tracing_subscriber::EnvFilter;
use visibooks_server::auth::{self, SuiteAuthConfig};
use visibooks_server::email_ingest::EmailIngestConfig;
use visibooks_server::entitlement::SuiteEntitlement;
use visibooks_server::expo_push::{
    DEFAULT_EXPO_PUSH_ENDPOINT, DisabledExpoPush, ExpoPush, ExpoPushConfig, HttpExpoPush,
};
use visibooks_server::http_resilience::{DEFAULT_LONG_REQUEST_TIMEOUT, DEFAULT_REQUEST_TIMEOUT, HttpTimeouts};
use visibooks_server::mailer::{DisabledMailer, MailConfig, Mailer, RecordingMailer, SesConfig, SesMailer};
use visibooks_server::organisations::OrganisationsClient;
use visibooks_server::outbound::{LogFormat, OutboundMode, WorkerSpawnPlan};
use visibooks_server::outbox::OutboxRetryWorker;
use visibooks_server::push_outbox::PushOutboxWorker;
use visibooks_server::receipt_extraction_worker::ReceiptExtractionWorker;
use visibooks_server::receipt_extractor::{
    DEFAULT_DOCUMENT_AI_LOCATION, DocumentAiConfig, DocumentAiOcr, LopdfPdfText, Ocr, PdfText, PdftotextCliPdfText,
    UnconfiguredOcr,
};
use visibooks_server::ses_webhook::{DisabledSnsHttpClient, ReqwestSnsHttpClient, SnsHttpClient};
use visibooks_server::statement_scheduler::StatementScheduleWorker;
use visibooks_server::storage::{BlobStore, DownloadSigningKey, LocalBlobStore, S3BlobStore, S3Config};
use visibooks_server::stripe_connect::{
    DEFAULT_STRIPE_CONNECT_BASE_URL, HttpStripeConnect, StripeConnect, StripeConnectHttpConfig,
    StripeConnectWebhookConfig, UnconfiguredStripeConnect, validate_return_url,
};
use visibooks_server::stripe_payouts::{
    DEFAULT_STRIPE_API_BASE_URL, HttpStripePayouts, StripeHttpConfig, StripePayouts, UnconfiguredStripePayouts,
};
use visibooks_server::suite_membership::{MembershipReconciler, WebhookConfig};
use visibooks_server::webhook_client::{DisabledWebhookHttpClient, ReqwestWebhookHttpClient, WebhookHttpClient};
use visibooks_server::{AppState, confirm::ConfirmKey, router};
use visibooks_store::{DEFAULT_ACQUIRE_TIMEOUT, DEFAULT_MAX_CONNECTIONS, DEFAULT_STATEMENT_TIMEOUT, PoolConfig, Store};

const DEFAULT_CLIENT_SECRET_ENV: &str = "VISIBOOKS_AUTH_CLIENT_SECRET";
const DEFAULT_S3_SECRET_ENV: &str = "VISIBOOKS_S3_SECRET_ACCESS_KEY";
const DEFAULT_SES_SECRET_ENV: &str = "VISIBOOKS_SES_SECRET_ACCESS_KEY";
const DEFAULT_MEMBERSHIP_WEBHOOK_SECRET_ENV: &str = "VISIBOOKS_MEMBERSHIP_WEBHOOK_SECRET";
const DEFAULT_STRIPE_SECRET_KEY_ENV: &str = "VISIBOOKS_STRIPE_SECRET_KEY";
const DEFAULT_STRIPE_CONNECT_WEBHOOK_SECRET_ENV: &str = "VISIBOOKS_STRIPE_CONNECT_WEBHOOK_SECRET";
const DEFAULT_EMAIL_INGEST_SECRET_ENV: &str = "VISIBOOKS_EMAIL_INGEST_SECRET";
const DEFAULT_GOOGLE_CLOUD_CREDENTIALS_ENV: &str = "GOOGLE_CLOUD_CREDENTIALS";

#[derive(Subcommand, Debug, Clone, PartialEq, Eq)]
enum Command {
    /// Run pending database migrations (VisiBooks + webauth) and exit.
    Migrate,
}

#[derive(Parser)]
#[command(name = "visibooks", about = "VisiBooks server")]
struct Args {
    #[command(subcommand)]
    command: Option<Command>,
    #[arg(long, env = "DATABASE_URL", global = true)]
    database_url: Option<String>,
    #[arg(long, env = "BIND", default_value = "127.0.0.1:8090")]
    bind: String,
    /// Hex, at least 32 bytes. Random if unset (tokens then don't survive a restart).
    #[arg(long, env = "VISIBOOKS_CONFIRM_KEY")]
    confirm_key: Option<String>,
    /// Accept X-Dev-Person as sign-in. Local development only.
    #[arg(long, env = "VISIBOOKS_DEV_AUTH", default_value_t = false)]
    dev_auth: bool,

    /// OIDC issuer URL for suite browser sign-in. When unset (along with the
    /// other `--auth-*` options), the server runs without browser sign-in.
    #[arg(long, env = "VISIBOOKS_AUTH_ISSUER")]
    auth_issuer: Option<String>,
    /// OIDC client ID registered with the suite issuer.
    #[arg(long, env = "VISIBOOKS_AUTH_CLIENT_ID")]
    auth_client_id: Option<String>,
    /// Name of the environment variable holding the OIDC client secret.
    /// Defaults to `VISIBOOKS_AUTH_CLIENT_SECRET` when OIDC sign-in is enabled.
    #[arg(long, env = "VISIBOOKS_AUTH_CLIENT_SECRET_ENV")]
    auth_client_secret_env: Option<String>,
    /// Public origin (`scheme://host[:port]`) as the browser sees VisiBooks.
    #[arg(long, env = "VISIBOOKS_AUTH_PUBLIC_ORIGIN")]
    auth_public_origin: Option<String>,
    /// Require HTTPS end-to-end and `__Host-` `Secure` cookies. Automatically
    /// enabled when `--auth-public-origin` starts with `https://`.
    #[arg(long, env = "VISIBOOKS_AUTH_PRODUCTION", default_value_t = false)]
    auth_production: bool,
    /// Enable whole-suite sign-out via the issuer's `/oidc/signout`.
    #[arg(long, env = "VISIBOOKS_AUTH_SUITE_SIGN_OUT", default_value_t = false)]
    auth_suite_sign_out: bool,
    /// OIDC claim name listing the app keys the account may use.
    #[arg(long, env = "VISIBOOKS_AUTH_APP_ACCESS_CLAIM", default_value = auth::DEFAULT_APP_ACCESS_CLAIM)]
    auth_app_access_claim: String,
    /// App key required in the app-access claim to open VisiBooks.
    #[arg(long, env = "VISIBOOKS_AUTH_APP_KEY", default_value = auth::DEFAULT_APP_KEY)]
    auth_app_key: String,
    /// Admin console URL linked from the app-access refusal page.
    /// Defaults to `<issuer>/admin/apps` when unset.
    #[arg(long, env = "VISIBOOKS_AUTH_ADMIN_CONSOLE_URL")]
    auth_admin_console_url: Option<String>,

    /// Suite entitlement HTTP endpoint URL (e.g. `<issuer>/api/apps/entitlement`).
    /// Uses HTTP Basic with `--auth-client-id` and the secret named by
    /// `--auth-client-secret-env`. When unset, self-hosted `AlwaysEntitled` is used.
    #[arg(long, env = "VISIBOOKS_ENTITLEMENT_URL")]
    entitlement_url: Option<String>,

    /// Domain used for receipt inbox addresses (`receipts+<token>@<domain>`).
    #[arg(
        long,
        env = "VISIBOOKS_INBOX_DOMAIN",
        default_value = visibooks_domain::settings::DEFAULT_INBOX_DOMAIN
    )]
    inbox_domain: String,

    /// Blob storage backend: `local` (filesystem, default) or `s3` (S3/R2).
    #[arg(long, env = "VISIBOOKS_STORAGE_BACKEND", default_value = "local")]
    storage_backend: String,
    /// Directory for local filesystem blob storage (`--storage-backend=local`).
    #[arg(long, env = "VISIBOOKS_STORAGE_DIR", default_value = "./data/blobs")]
    storage_dir: String,
    /// Optional public origin (`scheme://host[:port]`) prepended to local signed
    /// download URLs. Falls back to `--auth-public-origin` when unset.
    #[arg(long, env = "VISIBOOKS_STORAGE_PUBLIC_ORIGIN")]
    storage_public_origin: Option<String>,
    /// Optional name of the env var holding a hex-encoded (>= 32 bytes) HMAC key
    /// for signing local download URLs. Defaults to a subkey derived from
    /// `--confirm-key`.
    #[arg(long, env = "VISIBOOKS_DOWNLOAD_SIGNING_KEY_ENV")]
    download_signing_key_env: Option<String>,
    /// S3-compatible endpoint URL (e.g. `https://<account>.r2.cloudflarestorage.com`).
    #[arg(long, env = "VISIBOOKS_S3_ENDPOINT")]
    s3_endpoint: Option<String>,
    /// S3 bucket name (`--storage-backend=s3`).
    #[arg(long, env = "VISIBOOKS_S3_BUCKET")]
    s3_bucket: Option<String>,
    /// S3 region (`auto` for Cloudflare R2).
    #[arg(long, env = "VISIBOOKS_S3_REGION", default_value = "auto")]
    s3_region: String,
    /// S3 access key ID (`--storage-backend=s3`).
    #[arg(long, env = "VISIBOOKS_S3_ACCESS_KEY_ID")]
    s3_access_key_id: Option<String>,
    /// Name of the environment variable holding the S3 secret access key.
    /// Defaults to `VISIBOOKS_S3_SECRET_ACCESS_KEY`. Never logged.
    #[arg(long, env = "VISIBOOKS_S3_SECRET_ACCESS_KEY_ENV")]
    s3_secret_access_key_env: Option<String>,
    /// Use path-style S3 URLs (`true` by default for R2/MinIO compatibility).
    #[arg(long, env = "VISIBOOKS_S3_PATH_STYLE", default_value_t = true)]
    s3_path_style: bool,

    /// Mail transport backend: `recording` (in-memory dev/test, default) or `ses`.
    #[arg(long, env = "VISIBOOKS_MAIL_BACKEND", default_value = "recording")]
    mail_backend: String,
    /// Sender email address used in outbound `From` headers.
    #[arg(
        long,
        env = "VISIBOOKS_MAIL_FROM",
        default_value = visibooks_domain::mail::DEFAULT_FROM_EMAIL
    )]
    mail_from: String,
    /// Public API origin used in outbound invoice view/pay links (falls back to `--auth-public-origin`).
    #[arg(long, env = "VISIBOOKS_MAIL_PUBLIC_ORIGIN")]
    mail_public_origin: Option<String>,
    /// Frontend app origin used in fallback invoice email links.
    #[arg(long, env = "VISIBOOKS_MAIL_APP_ORIGIN", default_value = "http://localhost:5174")]
    mail_app_origin: String,
    /// AWS SES region (`--mail-backend=ses`).
    #[arg(long, env = "VISIBOOKS_SES_REGION")]
    ses_region: Option<String>,
    /// AWS SES access key ID (`--mail-backend=ses`).
    #[arg(long, env = "VISIBOOKS_SES_ACCESS_KEY_ID")]
    ses_access_key_id: Option<String>,
    /// Name of the env var holding the AWS SES secret access key (defaults to `VISIBOOKS_SES_SECRET_ACCESS_KEY`).
    #[arg(long, env = "VISIBOOKS_SES_SECRET_ACCESS_KEY_ENV")]
    ses_secret_access_key_env: Option<String>,
    /// Optional SES configuration set name sent in `X-SES-CONFIGURATION-SET`.
    #[arg(
        long,
        env = "VISIBOOKS_SES_CONFIGURATION_SET",
        default_value = visibooks_domain::mail::DEFAULT_SES_CONFIGURATION_SET
    )]
    ses_configuration_set: String,
    /// Optional custom SES endpoint URL (`--mail-backend=ses`).
    #[arg(long, env = "VISIBOOKS_SES_ENDPOINT")]
    ses_endpoint: Option<String>,

    /// Optional base URL for the suite organisations API (`GET /api/apps/organisations`).
    /// Defaults to `--auth-issuer` when suite browser sign-in is configured.
    #[arg(long, env = "VISIBOOKS_ORGANISATIONS_URL")]
    organisations_url: Option<String>,
    /// Name of the environment variable holding the HMAC-SHA256 signing secret
    /// for inbound suite membership webhooks (`POST /hooks/visi`). Never logged.
    /// Defaults to `VISIBOOKS_MEMBERSHIP_WEBHOOK_SECRET` when set in hosted mode.
    #[arg(long, env = "VISIBOOKS_MEMBERSHIP_WEBHOOK_SECRET_ENV")]
    membership_webhook_secret_env: Option<String>,
    /// Optional name of the environment variable holding the previous signing
    /// secret during zero-downtime webhook secret rotation. Never logged.
    #[arg(long, env = "VISIBOOKS_MEMBERSHIP_WEBHOOK_PREVIOUS_SECRET_ENV")]
    membership_webhook_previous_secret_env: Option<String>,

    /// Optional base URL for the Stripe REST API (defaults to `https://api.stripe.com`
    /// when Stripe payout settlement is enabled).
    #[arg(long, env = "VISIBOOKS_STRIPE_API_BASE_URL")]
    stripe_api_base_url: Option<String>,
    /// Name of the env var holding the Stripe platform secret key (defaults to
    /// `VISIBOOKS_STRIPE_SECRET_KEY` when Stripe payout settlement is configured).
    /// Never logged.
    #[arg(long, env = "VISIBOOKS_STRIPE_SECRET_KEY_ENV")]
    stripe_secret_key_env: Option<String>,
    /// Optional base URL for Stripe Connect OAuth endpoints (defaults to
    /// `https://connect.stripe.com`, used for `/oauth/deauthorize`).
    #[arg(long, env = "VISIBOOKS_STRIPE_CONNECT_BASE_URL")]
    stripe_connect_base_url: Option<String>,
    /// Optional name of the env var holding the Stripe Connect OAuth client ID
    /// (`ca_...`) used to revoke our OAuth connection on disconnect. Never logged.
    #[arg(long, env = "VISIBOOKS_STRIPE_CONNECT_CLIENT_ID_ENV")]
    stripe_connect_client_id_env: Option<String>,
    /// Return/refresh URL for Stripe Connect Account Link onboarding (e.g.
    /// `https://books.example/settings/payments`). Falls back to
    /// `<--auth-public-origin>/settings/payments` when unset; never hard-coded.
    #[arg(long, env = "VISIBOOKS_STRIPE_CONNECT_RETURN_URL")]
    stripe_connect_return_url: Option<String>,
    /// Optional name of the env var holding the Stripe Connect webhook signing
    /// secret (`whsec_...`) for `POST /webhooks/stripe_connect`. Defaults to
    /// `VISIBOOKS_STRIPE_CONNECT_WEBHOOK_SECRET` when present. Never logged.
    #[arg(long, env = "VISIBOOKS_STRIPE_CONNECT_WEBHOOK_SECRET_ENV")]
    stripe_connect_webhook_secret_env: Option<String>,
    /// Optional name of the env var holding a previous Stripe Connect webhook
    /// signing secret during zero-downtime secret rotation. Never logged.
    #[arg(long, env = "VISIBOOKS_STRIPE_CONNECT_WEBHOOK_PREVIOUS_SECRET_ENV")]
    stripe_connect_webhook_previous_secret_env: Option<String>,
    /// Optional path to a secret file holding the AWS SES secret access key
    /// (alternative to `--ses-secret-access-key-env`). Never logged.
    #[arg(long, env = "VISIBOOKS_SES_SECRET_ACCESS_KEY_FILE")]
    ses_secret_access_key_file: Option<String>,
    /// Optional name of the env var holding a temporary AWS STS session token
    /// for `--mail-backend=ses`. Never logged.
    #[arg(long, env = "VISIBOOKS_SES_SESSION_TOKEN_ENV")]
    ses_session_token_env: Option<String>,
    /// Optional path to a secret file holding a temporary AWS STS session
    /// token for `--mail-backend=ses`. Never logged.
    #[arg(long, env = "VISIBOOKS_SES_SESSION_TOKEN_FILE")]
    ses_session_token_file: Option<String>,
    /// Optional comma-separated allowlist of AWS SNS Topic ARNs permitted on
    /// `POST /webhooks/ses`.
    #[arg(long, env = "VISIBOOKS_SES_SNS_TOPIC_ARN")]
    ses_sns_topic_arn: Option<String>,
    /// Domain permitted for company `payvy_inbound_address` values (e.g.
    /// `in.payvy.example`). Must be explicitly configured to enable switching
    /// vendors to Payvy AP ownership; never hard-coded.
    #[arg(long, env = "VISIBOOKS_PAYVY_INBOUND_DOMAIN")]
    payvy_inbound_domain: Option<String>,
    /// Enable live Expo mobile push delivery (disabled by default).
    #[arg(long, env = "VISIBOOKS_EXPO_PUSH_ENABLED", default_value_t = false)]
    expo_push_enabled: bool,
    /// Optional custom Expo Push API endpoint URL (defaults to
    /// `https://exp.host/--/api/v2/push/send` when enabled).
    #[arg(long, env = "VISIBOOKS_EXPO_PUSH_ENDPOINT")]
    expo_push_endpoint: Option<String>,
    /// Optional name of the env var holding an Expo Push access token
    /// (`Authorization: Bearer <token>`). Never logged.
    #[arg(long, env = "VISIBOOKS_EXPO_PUSH_ACCESS_TOKEN_ENV")]
    expo_push_access_token_env: Option<String>,
    /// Optional name of the env var holding the shared secret for
    /// `POST /webhooks/books/email_ingest/{token}` (`X-VisiBooks-Email-Secret`).
    /// Defaults to `VISIBOOKS_EMAIL_INGEST_SECRET` when set; endpoint is
    /// disabled when unset. Never logged.
    #[arg(long, env = "VISIBOOKS_EMAIL_INGEST_SECRET_ENV")]
    email_ingest_secret_env: Option<String>,
    /// Optional comma-separated list of VisiBooks' own sending domains ignored
    /// by the email ingest webhook. Defaults to `visibooks.app,e.visibooks.app,inbox.visibooks.app`.
    #[arg(long, env = "VISIBOOKS_EMAIL_INGEST_OWN_DOMAINS")]
    email_ingest_own_domains: Option<String>,
    /// Optional Google Cloud project ID for receipt Document AI OCR.
    #[arg(long, env = "GOOGLE_DOCUMENT_AI_PROJECT_ID")]
    google_document_ai_project_id: Option<String>,
    /// Optional Google Document AI receipt OCR processor ID.
    #[arg(long, env = "GOOGLE_DOCUMENT_AI_RECEIPT_OCR_PROCESSOR_ID")]
    google_document_ai_processor_id: Option<String>,
    /// Optional Google Document AI location (defaults to `us`).
    #[arg(long, env = "GOOGLE_DOCUMENT_AI_LOCATION", default_value = DEFAULT_DOCUMENT_AI_LOCATION)]
    google_document_ai_location: String,
    /// Optional name of the env var holding the Google Cloud service account
    /// JSON key (defaults to `GOOGLE_CLOUD_CREDENTIALS`). Never logged.
    #[arg(long, env = "VISIBOOKS_GOOGLE_CLOUD_CREDENTIALS_ENV")]
    google_cloud_credentials_env: Option<String>,
    /// Opt-in to shelling out to `pdftotext -layout` / `pdfinfo` when present
    /// for PDF receipt text extraction (falls back to pure-Rust `lopdf`).
    #[arg(long, env = "VISIBOOKS_RECEIPT_PDFTOTEXT_ENABLED", default_value_t = false)]
    receipt_pdftotext_enabled: bool,
    /// Run pending database migrations on startup. Enabled by default for local
    /// development; set `VISIBOOKS_MIGRATE_ON_BOOT=false` in deployed
    /// environments and run `visibooks-server migrate` as an explicit step.
    #[arg(
        long,
        env = "VISIBOOKS_MIGRATE_ON_BOOT",
        default_value_t = true,
        action = ArgAction::Set
    )]
    migrate_on_boot: bool,
    /// Master switch for outbound network delivery (`off` or `on`).
    /// When `off`, mail, push, webhooks, Stripe, SNS cert fetches, and cloud OCR
    /// use non-network disabled stubs and outbound-delivering workers do not spawn.
    #[arg(long, env = "VISIBOOKS_OUTBOUND", value_enum, default_value_t = OutboundMode::On)]
    outbound: OutboundMode,
    /// Log output format written to stdout (`text` or `json`).
    #[arg(
        long,
        env = "VISIBOOKS_LOG_FORMAT",
        value_enum,
        default_value_t = LogFormat::Text,
        global = true
    )]
    log_format: LogFormat,
    /// Maximum Postgres connections in the pool.
    #[arg(long, env = "VISIBOOKS_DB_MAX_CONNECTIONS", default_value_t = DEFAULT_MAX_CONNECTIONS)]
    db_max_connections: u32,
    /// Timeout in seconds when acquiring a Postgres connection from the pool.
    #[arg(
        long,
        env = "VISIBOOKS_DB_ACQUIRE_TIMEOUT_SECS",
        default_value_t = DEFAULT_ACQUIRE_TIMEOUT.as_secs()
    )]
    db_acquire_timeout_secs: u64,
    /// Postgres `statement_timeout` in milliseconds applied to request
    /// transactions (`0` disables).
    #[arg(
        long,
        env = "VISIBOOKS_DB_STATEMENT_TIMEOUT_MS",
        default_value_t = DEFAULT_STATEMENT_TIMEOUT.as_millis() as u64
    )]
    db_statement_timeout_ms: u64,
    /// Default HTTP request timeout in seconds (`0` disables).
    #[arg(
        long,
        env = "VISIBOOKS_REQUEST_TIMEOUT_SECS",
        default_value_t = DEFAULT_REQUEST_TIMEOUT.as_secs()
    )]
    request_timeout_secs: u64,
    /// HTTP request timeout in seconds for long-running endpoints such as
    /// ledger exports, CSV imports, and consolidations (`0` exempts them).
    #[arg(
        long,
        env = "VISIBOOKS_LONG_REQUEST_TIMEOUT_SECS",
        default_value_t = DEFAULT_LONG_REQUEST_TIMEOUT.as_secs()
    )]
    long_request_timeout_secs: u64,
    /// Retention window in days for command-dispatcher idempotency receipts (1-3650).
    #[arg(
        long,
        env = "VISIBOOKS_IDEMPOTENCY_RETENTION_DAYS",
        default_value_t = visibooks_domain::payvy::DEFAULT_COMMAND_IDEMPOTENCY_RETENTION_DAYS
    )]
    idempotency_retention_days: i64,
}

fn non_empty(v: Option<&str>) -> Option<String> {
    v.map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned)
}

fn parse_suite_auth_config(
    args: &Args,
    read_env: impl Fn(&str) -> Result<String, std::env::VarError>,
) -> anyhow::Result<Option<SuiteAuthConfig>> {
    let issuer = non_empty(args.auth_issuer.as_deref());
    let client_id = non_empty(args.auth_client_id.as_deref());
    let secret_env = non_empty(args.auth_client_secret_env.as_deref());
    let public_origin = non_empty(args.auth_public_origin.as_deref());

    if issuer.is_none() && client_id.is_none() && secret_env.is_none() && public_origin.is_none() {
        return Ok(None);
    }

    let issuer =
        issuer.context("--auth-issuer (VISIBOOKS_AUTH_ISSUER) is required when browser sign-in is configured")?;
    let client_id = client_id
        .context("--auth-client-id (VISIBOOKS_AUTH_CLIENT_ID) is required when browser sign-in is configured")?;
    let public_origin = public_origin.context(
        "--auth-public-origin (VISIBOOKS_AUTH_PUBLIC_ORIGIN) is required when browser sign-in is configured",
    )?;

    let secret_env_name = secret_env.as_deref().unwrap_or(DEFAULT_CLIENT_SECRET_ENV);
    let client_secret = read_env(secret_env_name)
        .with_context(|| format!("OIDC client secret env var {secret_env_name:?} is not set"))?;
    if client_secret.is_empty() {
        bail!("OIDC client secret env var {secret_env_name:?} must not be empty");
    }

    let production = args.auth_production || public_origin.starts_with("https://");
    let app_access_claim =
        non_empty(Some(&args.auth_app_access_claim)).unwrap_or_else(|| auth::DEFAULT_APP_ACCESS_CLAIM.to_owned());
    let app_key = non_empty(Some(&args.auth_app_key)).unwrap_or_else(|| auth::DEFAULT_APP_KEY.to_owned());
    let admin_console_url = non_empty(args.auth_admin_console_url.as_deref());
    // Validate admin console URL eagerly so bad config fails at startup.
    auth::resolve_admin_console_url(&issuer, admin_console_url.as_deref(), production)?;

    Ok(Some(SuiteAuthConfig {
        issuer,
        client_id,
        client_secret,
        public_origin,
        production,
        suite_sign_out: args.auth_suite_sign_out,
        app_access_claim,
        app_key,
        admin_console_url,
    }))
}

fn parse_entitlement(
    args: &Args,
    read_env: impl Fn(&str) -> Result<String, std::env::VarError>,
) -> anyhow::Result<Option<SuiteEntitlement>> {
    let Some(url) = non_empty(args.entitlement_url.as_deref()) else {
        return Ok(None);
    };
    let client_id = non_empty(args.auth_client_id.as_deref())
        .context("--auth-client-id (VISIBOOKS_AUTH_CLIENT_ID) is required when --entitlement-url is set")?;
    let secret_env = non_empty(args.auth_client_secret_env.as_deref());
    let secret_env_name = secret_env.as_deref().unwrap_or(DEFAULT_CLIENT_SECRET_ENV);
    let client_secret = read_env(secret_env_name)
        .with_context(|| format!("OIDC client secret env var {secret_env_name:?} is not set"))?;
    if client_secret.is_empty() {
        bail!("OIDC client secret env var {secret_env_name:?} must not be empty");
    }

    let client = SuiteEntitlement::new(url, client_id, client_secret)?;
    Ok(Some(client))
}

fn parse_blob_store(
    args: &Args,
    confirm: &ConfirmKey,
    read_env: impl Fn(&str) -> Result<String, std::env::VarError>,
) -> anyhow::Result<(Arc<dyn BlobStore>, String)> {
    match args.storage_backend.trim().to_ascii_lowercase().as_str() {
        "local" => {
            let dir = args.storage_dir.trim();
            if dir.is_empty() {
                bail!("--storage-dir (VISIBOOKS_STORAGE_DIR) must not be empty");
            }
            let signing_key = match non_empty(args.download_signing_key_env.as_deref()) {
                Some(env_name) => {
                    let raw_hex = read_env(&env_name)
                        .with_context(|| format!("download signing key env var {env_name:?} is not set"))?;
                    let bytes = hex::decode(raw_hex.trim())
                        .with_context(|| format!("download signing key env var {env_name:?} must be valid hex"))?;
                    DownloadSigningKey::new(&bytes)?
                }
                None => DownloadSigningKey::from_subkey(confirm.derive_subkey(b"visibooks-blob-download-v1")),
            };
            let public_origin = non_empty(args.storage_public_origin.as_deref())
                .or_else(|| non_empty(args.auth_public_origin.as_deref()));
            let store = LocalBlobStore::new(dir, signing_key).with_public_origin(public_origin);
            let summary = format!("local ({dir})");
            Ok((Arc::new(store), summary))
        }
        "s3" => {
            let endpoint = non_empty(args.s3_endpoint.as_deref())
                .context("--s3-endpoint (VISIBOOKS_S3_ENDPOINT) is required when --storage-backend=s3")?;
            let bucket = non_empty(args.s3_bucket.as_deref())
                .context("--s3-bucket (VISIBOOKS_S3_BUCKET) is required when --storage-backend=s3")?;
            let access_key_id = non_empty(args.s3_access_key_id.as_deref())
                .context("--s3-access-key-id (VISIBOOKS_S3_ACCESS_KEY_ID) is required when --storage-backend=s3")?;
            let secret_env_name =
                non_empty(args.s3_secret_access_key_env.as_deref()).unwrap_or_else(|| DEFAULT_S3_SECRET_ENV.to_owned());
            let secret_access_key = read_env(&secret_env_name)
                .with_context(|| format!("S3 secret access key env var {secret_env_name:?} is not set"))?;
            if secret_access_key.is_empty() {
                bail!("S3 secret access key env var {secret_env_name:?} must not be empty");
            }
            let store = S3BlobStore::new(S3Config {
                endpoint: endpoint.clone(),
                bucket: bucket.clone(),
                region: args.s3_region.clone(),
                access_key_id,
                secret_access_key,
                path_style: args.s3_path_style,
            })?;
            let summary = format!("s3 (bucket={}, region={})", store.bucket_name(), store.region());
            Ok((Arc::new(store), summary))
        }
        other => bail!("unsupported --storage-backend {other:?}; expected 'local' or 's3'"),
    }
}

fn build_mail_config(args: &Args) -> anyhow::Result<MailConfig> {
    let from_email = args.mail_from.trim();
    if from_email.is_empty() {
        bail!("--mail-from (VISIBOOKS_MAIL_FROM) must not be empty");
    }
    let public_origin = non_empty(args.mail_public_origin.as_deref())
        .or_else(|| non_empty(args.auth_public_origin.as_deref()))
        .unwrap_or_else(|| format!("http://{}", args.bind));
    let app_origin = args.mail_app_origin.trim().to_owned();
    let ses_configuration_set = non_empty(Some(&args.ses_configuration_set));
    Ok(MailConfig {
        from_email: from_email.to_owned(),
        public_origin,
        app_origin,
        ses_configuration_set,
    })
}

fn parse_mailer(
    args: &Args,
    production: bool,
    read_env: impl Fn(&str) -> Result<String, std::env::VarError>,
) -> anyhow::Result<(Arc<dyn Mailer>, String)> {
    let mail_config = build_mail_config(args)?;

    match args.mail_backend.trim().to_ascii_lowercase().as_str() {
        "recording" if production => {
            // The recording mailer would report every send as delivered while
            // nothing leaves the process; in production refuse sends instead.
            let summary = format!(
                "disabled (production without a mail transport; sends are refused, from={})",
                mail_config.from_email
            );
            Ok((Arc::new(DisabledMailer::new(mail_config)), summary))
        }
        "recording" => {
            let summary = format!("recording (from={})", mail_config.from_email);
            Ok((Arc::new(RecordingMailer::new(mail_config)), summary))
        }
        "ses" => {
            let region = non_empty(args.ses_region.as_deref())
                .context("--ses-region (VISIBOOKS_SES_REGION) is required when --mail-backend=ses")?;
            let access_key_id = non_empty(args.ses_access_key_id.as_deref())
                .context("--ses-access-key-id (VISIBOOKS_SES_ACCESS_KEY_ID) is required when --mail-backend=ses")?;
            let secret_file = non_empty(args.ses_secret_access_key_file.as_deref());
            let secret_env_override = non_empty(args.ses_secret_access_key_env.as_deref());
            if secret_file.is_some() && secret_env_override.is_some() {
                bail!("specify only one of --ses-secret-access-key-file or --ses-secret-access-key-env");
            }
            let secret_access_key = match secret_file {
                Some(path) => read_secret_file(&path, "SES secret access key")?,
                None => {
                    let secret_env_name = secret_env_override.unwrap_or_else(|| DEFAULT_SES_SECRET_ENV.to_owned());
                    let val = read_env(&secret_env_name)
                        .with_context(|| format!("SES secret access key env var {secret_env_name:?} is not set"))?;
                    if val.is_empty() {
                        bail!("SES secret access key env var {secret_env_name:?} must not be empty");
                    }
                    val
                }
            };
            let token_file = non_empty(args.ses_session_token_file.as_deref());
            let token_env = non_empty(args.ses_session_token_env.as_deref());
            if token_file.is_some() && token_env.is_some() {
                bail!("specify only one of --ses-session-token-file or --ses-session-token-env");
            }
            let session_token = match (token_file, token_env) {
                (Some(path), None) => Some(read_secret_file(&path, "SES session token")?),
                (None, Some(env_name)) => {
                    let val = read_env(&env_name)
                        .with_context(|| format!("SES session token env var {env_name:?} is not set"))?;
                    if val.is_empty() {
                        bail!("SES session token env var {env_name:?} must not be empty");
                    }
                    Some(val)
                }
                _ => None,
            };
            let mailer = SesMailer::new(
                mail_config,
                SesConfig {
                    region,
                    access_key_id,
                    secret_access_key,
                    session_token,
                    endpoint: non_empty(args.ses_endpoint.as_deref()),
                },
            )?;
            let summary = format!("ses (region={}, from={})", mailer.region(), mailer.config().from_email);
            Ok((Arc::new(mailer), summary))
        }
        other => bail!("unsupported --mail-backend {other:?}; expected 'recording' or 'ses'"),
    }
}

fn read_secret_file(path: &str, label: &str) -> anyhow::Result<String> {
    let raw = std::fs::read_to_string(path).with_context(|| format!("failed to read {label} file {path:?}"))?;
    let trimmed = raw.trim_end_matches(['\r', '\n']);
    if trimmed.is_empty() {
        bail!("{label} file {path:?} must not be empty");
    }
    Ok(trimmed.to_owned())
}

fn parse_ses_sns_topic_arns(args: &Args) -> Vec<String> {
    non_empty(args.ses_sns_topic_arn.as_deref())
        .map(|raw| {
            raw.split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

struct ResolvedOutbound {
    mailer: Arc<dyn Mailer>,
    mail_summary: String,
    expo_push: Arc<dyn ExpoPush>,
    expo_push_summary: String,
    webhook_http: Arc<dyn WebhookHttpClient>,
    webhook_summary: String,
    stripe_payouts: Arc<dyn StripePayouts>,
    stripe_payouts_summary: String,
    stripe_connect: Arc<dyn StripeConnect>,
    stripe_connect_summary: String,
    sns_client: Arc<dyn SnsHttpClient>,
    sns_summary: String,
    receipt_ocr: Arc<dyn Ocr>,
    receipt_ocr_summary: String,
}

fn resolve_outbound_transports(
    args: &Args,
    production: bool,
    read_env: impl Fn(&str) -> Result<String, std::env::VarError> + Copy,
) -> anyhow::Result<ResolvedOutbound> {
    if args.outbound.is_off() {
        let mail_config = build_mail_config(args)?;
        let from = mail_config.from_email.clone();
        return Ok(ResolvedOutbound {
            mailer: Arc::new(DisabledMailer::new(mail_config)),
            mail_summary: format!("disabled (VISIBOOKS_OUTBOUND=off, from={from})"),
            expo_push: Arc::new(DisabledExpoPush),
            expo_push_summary: "disabled (VISIBOOKS_OUTBOUND=off)".to_owned(),
            webhook_http: Arc::new(DisabledWebhookHttpClient),
            webhook_summary: "disabled (VISIBOOKS_OUTBOUND=off)".to_owned(),
            stripe_payouts: Arc::new(UnconfiguredStripePayouts),
            stripe_payouts_summary: "disabled (VISIBOOKS_OUTBOUND=off)".to_owned(),
            stripe_connect: Arc::new(UnconfiguredStripeConnect),
            stripe_connect_summary: "disabled (VISIBOOKS_OUTBOUND=off)".to_owned(),
            sns_client: Arc::new(DisabledSnsHttpClient),
            sns_summary: "disabled (VISIBOOKS_OUTBOUND=off)".to_owned(),
            receipt_ocr: Arc::new(UnconfiguredOcr),
            receipt_ocr_summary: "disabled (VISIBOOKS_OUTBOUND=off)".to_owned(),
        });
    }

    let (mailer, mail_summary) = parse_mailer(args, production, read_env)?;
    let (expo_push, expo_push_summary) = parse_expo_push(args, read_env)?;
    let (stripe_payouts, stripe_payouts_summary) = parse_stripe_payouts(args, read_env)?;
    let (stripe_connect, stripe_connect_summary) = parse_stripe_connect(args, read_env)?;
    let (receipt_ocr, receipt_ocr_summary) = parse_receipt_ocr(args, read_env)?;
    Ok(ResolvedOutbound {
        mailer,
        mail_summary,
        expo_push,
        expo_push_summary,
        webhook_http: Arc::new(ReqwestWebhookHttpClient::new()),
        webhook_summary: "http (SSRF-checked)".to_owned(),
        stripe_payouts,
        stripe_payouts_summary,
        stripe_connect,
        stripe_connect_summary,
        sns_client: Arc::new(ReqwestSnsHttpClient::new()),
        sns_summary: "http".to_owned(),
        receipt_ocr,
        receipt_ocr_summary,
    })
}

fn init_tracing(format: LogFormat) {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into());
    match format {
        LogFormat::Text => {
            tracing_subscriber::fmt().with_env_filter(filter).init();
        }
        LogFormat::Json => {
            tracing_subscriber::fmt()
                .json()
                .with_current_span(true)
                .with_span_list(false)
                .with_env_filter(filter)
                .init();
        }
    }
}

async fn run_migrations(database_url: &str) -> anyhow::Result<()> {
    let store = Store::connect_without_migrations(database_url).await?;
    tracing::info!("running VisiBooks database migrations");
    store.migrate().await?;
    tracing::info!("running webauth database migrations");
    webauth::migrate(store.pool()).await?;
    tracing::info!("database migrations completed");
    Ok(())
}

async fn shutdown_signal() {
    let ctrl_c = async {
        tokio::signal::ctrl_c().await.ok();
    };
    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sigterm) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            sigterm.recv().await;
        } else {
            std::future::pending::<()>().await;
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {}
        _ = terminate => {}
    }
}

fn require_database_url(args: &Args) -> anyhow::Result<&str> {
    args.database_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .context("--database-url (DATABASE_URL) is required")
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    init_tracing(args.log_format);
    let database_url = require_database_url(&args)?;

    if let Some(Command::Migrate) = args.command {
        return run_migrations(database_url).await;
    }

    let suite_cfg = parse_suite_auth_config(&args, |name| std::env::var(name))?;
    if args.dev_auth && suite_cfg.as_ref().is_some_and(|c| c.production) {
        bail!("refusing to start with --dev-auth enabled in production (HTTPS) mode");
    }
    let suite_entitlement = parse_entitlement(&args, |name| std::env::var(name))?;
    let suite_organisations = parse_organisations(&args, suite_cfg.as_ref())?;
    let membership_webhook = parse_membership_webhook(&args, suite_cfg.as_ref(), |name| std::env::var(name))?;

    let pool_config = parse_pool_config(&args)?;
    let http_timeouts = parse_http_timeouts(&args);
    let idempotency_retention_days =
        visibooks_domain::payvy::validate_command_idempotency_retention_days(args.idempotency_retention_days)
            .map_err(|msg| anyhow::anyhow!("--idempotency-retention-days: {msg}"))?;
    let store = if args.migrate_on_boot {
        Store::connect_with_config(database_url, pool_config).await?
    } else {
        tracing::info!(
            migrate_on_boot = false,
            "startup migrations disabled (VISIBOOKS_MIGRATE_ON_BOOT=false); run `visibooks-server migrate` explicitly"
        );
        Store::connect_with_config_without_migrations(database_url, pool_config).await?
    };
    tracing::info!(
        max_connections = pool_config.max_connections,
        acquire_timeout_secs = pool_config.acquire_timeout.as_secs(),
        statement_timeout_ms = pool_config.statement_timeout.map(|d| d.as_millis() as u64),
        request_timeout_secs = http_timeouts.default.map(|d| d.as_secs()),
        long_request_timeout_secs = http_timeouts.long_running.map(|d| d.as_secs()),
        "database pool and HTTP timeouts configured"
    );
    let confirm = match args.confirm_key.as_deref() {
        Some(hex_key) => ConfirmKey::new(&hex::decode(hex_key)?),
        None => ConfirmKey::random(),
    };
    let (blob_store, blob_summary) = parse_blob_store(&args, &confirm, |name| std::env::var(name))?;
    let production = args.auth_production || suite_cfg.as_ref().is_some_and(|c| c.production);
    let outbound = resolve_outbound_transports(&args, production, |name| std::env::var(name))?;
    let stripe_connect_return_url = parse_stripe_connect_return_url(&args)?;
    let stripe_connect_webhook = parse_stripe_connect_webhook(&args, |name| std::env::var(name))?;
    let payvy_inbound_domain = parse_payvy_inbound_domain(&args)?;
    let email_ingest = parse_email_ingest(&args, |name| std::env::var(name))?;
    let (receipt_pdf_text, receipt_pdf_text_summary) = parse_receipt_pdf_text(&args);
    let mut state = AppState::new(store.clone(), confirm);
    state.blobs = blob_store;
    state.mailer = outbound.mailer;
    state.expo_push = outbound.expo_push;
    state.email_ingest = email_ingest.map(Arc::new);
    state.receipt_ocr = outbound.receipt_ocr;
    state.receipt_pdf_text = receipt_pdf_text;
    state.stripe_payouts = outbound.stripe_payouts;
    state.stripe_connect = outbound.stripe_connect;
    state.stripe_connect_return_url = stripe_connect_return_url;
    state.stripe_connect_webhook = stripe_connect_webhook.map(Arc::new);
    state.ses_webhook.sns_client = outbound.sns_client;
    state.ses_webhook.allowed_topic_arns = parse_ses_sns_topic_arns(&args);
    state.webhook_http = outbound.webhook_http;
    state.payvy_inbound_domain = payvy_inbound_domain;
    state.http_timeouts = http_timeouts;
    state.outbound = args.outbound;
    state.idempotency_retention_days = idempotency_retention_days;
    if args.outbound.is_off() {
        let skipped =
            WorkerSpawnPlan::for_mode(args.outbound, suite_organisations.is_some()).skipped_outbound_workers();
        tracing::warn!(
            outbound = %args.outbound,
            skipped_workers = ?skipped,
            "outbound network delivery is disabled (VISIBOOKS_OUTBOUND=off); mail, push, webhooks, Stripe, SNS cert fetches, and cloud OCR will not contact external services"
        );
    } else {
        tracing::info!(outbound = %args.outbound, "outbound network delivery is enabled (VISIBOOKS_OUTBOUND=on)");
    }
    tracing::info!(storage = %blob_summary, "blob storage configured");
    tracing::info!(mailer = %outbound.mail_summary, "mailer configured");
    tracing::info!(expo_push = %outbound.expo_push_summary, "mobile push configured");
    tracing::info!(webhook_http = %outbound.webhook_summary, "outbound webhooks configured");
    tracing::info!(sns_client = %outbound.sns_summary, "SES SNS webhook client configured");
    tracing::info!(
        email_ingest_configured = state.email_ingest.is_some(),
        "email ingest webhook configured"
    );
    tracing::info!(
        ocr = %outbound.receipt_ocr_summary,
        pdf_text = %receipt_pdf_text_summary,
        "receipt extraction configured"
    );
    tracing::info!(stripe_payouts = %outbound.stripe_payouts_summary, "stripe payout settlement configured");
    tracing::info!(
        stripe_connect = %outbound.stripe_connect_summary,
        return_url_configured = state.stripe_connect_return_url.is_some(),
        webhook_configured = state.stripe_connect_webhook.is_some(),
        "stripe connect configured"
    );
    state.dev_auth = args.dev_auth;
    let inbox_domain = args.inbox_domain.trim();
    if !inbox_domain.is_empty() {
        state.inbox_domain = inbox_domain.to_owned();
    }
    if state.dev_auth {
        tracing::warn!("dev auth is on: X-Dev-Person is accepted as sign-in");
    }
    if let Some(cfg) = suite_cfg {
        tracing::info!(
            issuer = %cfg.issuer,
            public_origin = %cfg.public_origin,
            production = cfg.production,
            "suite OIDC browser sign-in enabled"
        );
        state.public_origin = Some(cfg.public_origin.clone());
        let auth = auth::init_suite_auth_with_options(cfg, store, state.clock.clone(), args.migrate_on_boot).await?;
        state.webauth = Some(auth);
    } else {
        tracing::info!("suite browser sign-in is not configured");
    }
    if let Some(ent) = suite_entitlement {
        tracing::info!(url = %ent.url(), "suite entitlement provider enabled");
        state.entitlement = Arc::new(ent.with_clock(state.clock.clone()));
    }
    if let Some(orgs) = suite_organisations {
        tracing::info!(url = %orgs.base_url(), "suite organisations client enabled");
        state.organisations = Some(Arc::new(orgs));
    }
    if let Some(wh) = membership_webhook {
        tracing::info!(
            path = visibooks_server::suite_membership::MEMBERSHIP_WEBHOOK_PATH,
            "suite membership webhook endpoint enabled"
        );
        state.membership_webhook = Some(Arc::new(wh));
    }

    let worker_plan = WorkerSpawnPlan::for_mode(args.outbound, state.organisations.is_some());
    let auth_for_shutdown = state.webauth.clone();
    let reconciler = worker_plan
        .membership_reconciler
        .then(|| MembershipReconciler::start(state.clone()));
    let outbox_worker = worker_plan
        .email_outbox_retry
        .then(|| OutboxRetryWorker::start(state.clone()));
    let push_outbox_worker = worker_plan.push_outbox.then(|| PushOutboxWorker::start(state.clone()));
    let statement_schedule_worker = worker_plan
        .statement_schedule
        .then(|| StatementScheduleWorker::start(state.clone()));
    let reminder_worker = worker_plan
        .invoice_reminders
        .then(|| visibooks_server::reminder_worker::ReminderWorker::start(state.clone()));
    let billing_plan_worker = worker_plan
        .billing_plans
        .then(|| visibooks_server::billing_plan_worker::BillingPlanWorker::start(state.clone()));
    let webhook_worker = worker_plan
        .webhook_delivery
        .then(|| visibooks_server::webhook_worker::WebhookWorker::start(state.clone()));
    let health_snapshot_worker = worker_plan
        .health_snapshots
        .then(|| visibooks_server::health_snapshot_worker::HealthSnapshotWorker::start(state.clone()));
    let weekly_health_digest_worker = worker_plan
        .weekly_health_digest
        .then(|| visibooks_server::weekly_health_digest_worker::WeeklyHealthDigestWorker::start(state.clone()));
    let daily_digest_worker = worker_plan
        .daily_digest
        .then(|| visibooks_server::daily_digest_worker::DailyDigestWorker::start(state.clone()));
    let receipt_extraction_worker = worker_plan
        .receipt_extraction
        .then(|| ReceiptExtractionWorker::start(state.clone()));
    let scheduler_worker = visibooks_server::scheduler_worker::SchedulerWorker::start(state.clone());
    let idempotency_purge_worker =
        visibooks_server::idempotency_purge_worker::IdempotencyPurgeWorker::start(state.clone());
    let listener = tokio::net::TcpListener::bind(&args.bind).await?;
    tracing::info!(bind = %args.bind, log_format = %args.log_format, "listening");
    axum::serve(listener, router(state))
        .with_graceful_shutdown(shutdown_signal())
        .await?;
    idempotency_purge_worker.close().await;
    scheduler_worker.close().await;
    if let Some(w) = daily_digest_worker {
        w.close().await;
    }
    if let Some(w) = weekly_health_digest_worker {
        w.close().await;
    }
    if let Some(w) = receipt_extraction_worker {
        w.close().await;
    }
    if let Some(w) = health_snapshot_worker {
        w.close().await;
    }
    if let Some(w) = webhook_worker {
        w.close().await;
    }
    if let Some(w) = statement_schedule_worker {
        w.close().await;
    }
    if let Some(w) = reminder_worker {
        w.close().await;
    }
    if let Some(w) = billing_plan_worker {
        w.close().await;
    }
    if let Some(w) = push_outbox_worker {
        w.close().await;
    }
    if let Some(w) = outbox_worker {
        w.close().await;
    }
    if let Some(rec) = reconciler {
        rec.close().await;
    }
    if let Some(auth) = auth_for_shutdown {
        auth.close().await;
    }
    Ok(())
}

fn parse_organisations(
    args: &Args,
    suite_cfg: Option<&SuiteAuthConfig>,
) -> anyhow::Result<Option<OrganisationsClient>> {
    let explicit_url = non_empty(args.organisations_url.as_deref());
    let Some(cfg) = suite_cfg else {
        if explicit_url.is_some() {
            bail!("--organisations-url requires suite OIDC auth configuration (--auth-issuer, --auth-client-id)");
        }
        return Ok(None);
    };
    let base_url = explicit_url.unwrap_or_else(|| cfg.issuer.clone());
    let client = OrganisationsClient::new(base_url, &cfg.client_id, &cfg.client_secret)?;
    Ok(Some(client))
}

fn parse_membership_webhook(
    args: &Args,
    suite_cfg: Option<&SuiteAuthConfig>,
    read_env: impl Fn(&str) -> Result<String, std::env::VarError>,
) -> anyhow::Result<Option<WebhookConfig>> {
    let explicit_env = non_empty(args.membership_webhook_secret_env.as_deref());
    let prev_env = non_empty(args.membership_webhook_previous_secret_env.as_deref());
    if suite_cfg.is_none() {
        if explicit_env.is_some() || prev_env.is_some() {
            bail!(
                "--membership-webhook-secret-env requires suite OIDC auth configuration (--auth-issuer, --auth-client-id)"
            );
        }
        return Ok(None);
    }

    let primary_secret = match explicit_env {
        Some(env_name) => {
            let val = read_env(&env_name)
                .with_context(|| format!("membership webhook secret env var {env_name:?} is not set"))?;
            if val.is_empty() {
                bail!("membership webhook secret env var {env_name:?} must not be empty");
            }
            Some(val)
        }
        None => match read_env(DEFAULT_MEMBERSHIP_WEBHOOK_SECRET_ENV) {
            Ok(val) if !val.is_empty() => Some(val),
            Ok(_) => {
                bail!("membership webhook secret env var {DEFAULT_MEMBERSHIP_WEBHOOK_SECRET_ENV:?} must not be empty")
            }
            Err(std::env::VarError::NotPresent) => None,
            Err(err) => {
                return Err(err).with_context(|| {
                    format!(
                        "failed to read membership webhook secret env var {DEFAULT_MEMBERSHIP_WEBHOOK_SECRET_ENV:?}"
                    )
                });
            }
        },
    };

    let Some(primary) = primary_secret else {
        if prev_env.is_some() {
            bail!("--membership-webhook-previous-secret-env requires a primary membership webhook secret");
        }
        return Ok(None);
    };

    let mut cfg = WebhookConfig::new(primary.as_bytes())?;
    if let Some(prev_name) = prev_env {
        let prev_val = read_env(&prev_name)
            .with_context(|| format!("previous membership webhook secret env var {prev_name:?} is not set"))?;
        if prev_val.is_empty() {
            bail!("previous membership webhook secret env var {prev_name:?} must not be empty");
        }
        cfg = cfg.with_previous(prev_val.as_bytes())?;
    }
    Ok(Some(cfg))
}

fn parse_stripe_payouts(
    args: &Args,
    read_env: impl Fn(&str) -> Result<String, std::env::VarError>,
) -> anyhow::Result<(Arc<dyn StripePayouts>, String)> {
    let api_base_url = non_empty(args.stripe_api_base_url.as_deref());
    let secret_key_env = non_empty(args.stripe_secret_key_env.as_deref());

    if api_base_url.is_none() && secret_key_env.is_none() {
        return Ok((Arc::new(UnconfiguredStripePayouts), "disabled".to_owned()));
    }

    let secret_env_name = secret_key_env.as_deref().unwrap_or(DEFAULT_STRIPE_SECRET_KEY_ENV);
    let secret_key = read_env(secret_env_name)
        .with_context(|| format!("Stripe secret key env var {secret_env_name:?} is not set"))?;
    if secret_key.trim().is_empty() {
        bail!("Stripe secret key env var {secret_env_name:?} must not be empty");
    }

    // Payouts are read only from each company's own connected account
    // (`company_settings.stripe_connect_account_id`); there is deliberately no
    // server-wide connected account.
    let base_url = api_base_url.unwrap_or_else(|| DEFAULT_STRIPE_API_BASE_URL.to_owned());
    let client = HttpStripePayouts::new(StripeHttpConfig {
        api_base_url: base_url,
        secret_key,
    })?;
    let summary = format!("http (base_url={}, per-company Connect accounts)", client.base_url());
    Ok((Arc::new(client), summary))
}

fn parse_stripe_connect(
    args: &Args,
    read_env: impl Fn(&str) -> Result<String, std::env::VarError>,
) -> anyhow::Result<(Arc<dyn StripeConnect>, String)> {
    let api_base_url = non_empty(args.stripe_api_base_url.as_deref());
    let connect_base_url = non_empty(args.stripe_connect_base_url.as_deref());
    let secret_key_env = non_empty(args.stripe_secret_key_env.as_deref());
    let client_id_env = non_empty(args.stripe_connect_client_id_env.as_deref());

    if api_base_url.is_none() && connect_base_url.is_none() && secret_key_env.is_none() && client_id_env.is_none() {
        return Ok((Arc::new(UnconfiguredStripeConnect), "disabled".to_owned()));
    }

    let secret_env_name = secret_key_env.as_deref().unwrap_or(DEFAULT_STRIPE_SECRET_KEY_ENV);
    let secret_key = read_env(secret_env_name)
        .with_context(|| format!("Stripe secret key env var {secret_env_name:?} is not set"))?;
    if secret_key.trim().is_empty() {
        bail!("Stripe secret key env var {secret_env_name:?} must not be empty");
    }

    let client_id = match client_id_env {
        Some(env_name) => {
            let val = read_env(&env_name)
                .with_context(|| format!("Stripe Connect client ID env var {env_name:?} is not set"))?;
            if val.trim().is_empty() {
                bail!("Stripe Connect client ID env var {env_name:?} must not be empty");
            }
            Some(val)
        }
        None => None,
    };

    let client = HttpStripeConnect::new(StripeConnectHttpConfig {
        api_base_url: api_base_url.unwrap_or_else(|| DEFAULT_STRIPE_API_BASE_URL.to_owned()),
        connect_base_url: connect_base_url.unwrap_or_else(|| DEFAULT_STRIPE_CONNECT_BASE_URL.to_owned()),
        secret_key,
        client_id,
    })?;
    let summary = format!(
        "http (api_base_url={}, deauthorize_oauth={})",
        client.api_base_url(),
        client.has_client_id()
    );
    Ok((Arc::new(client), summary))
}

fn parse_stripe_connect_return_url(args: &Args) -> anyhow::Result<Option<String>> {
    let raw = non_empty(args.stripe_connect_return_url.as_deref()).or_else(|| {
        non_empty(args.auth_public_origin.as_deref())
            .map(|origin| format!("{}/settings/payments", origin.trim_end_matches('/')))
    });
    match raw {
        Some(url) => Ok(Some(validate_return_url(&url)?)),
        None => Ok(None),
    }
}

fn parse_stripe_connect_webhook(
    args: &Args,
    read_env: impl Fn(&str) -> Result<String, std::env::VarError>,
) -> anyhow::Result<Option<StripeConnectWebhookConfig>> {
    let explicit_env = non_empty(args.stripe_connect_webhook_secret_env.as_deref());
    let prev_env = non_empty(args.stripe_connect_webhook_previous_secret_env.as_deref());

    let primary_secret = match explicit_env {
        Some(env_name) => {
            let val = read_env(&env_name)
                .with_context(|| format!("Stripe Connect webhook secret env var {env_name:?} is not set"))?;
            if val.is_empty() {
                bail!("Stripe Connect webhook secret env var {env_name:?} must not be empty");
            }
            Some(val)
        }
        None => match read_env(DEFAULT_STRIPE_CONNECT_WEBHOOK_SECRET_ENV) {
            Ok(val) if !val.is_empty() => Some(val),
            Ok(_) => bail!(
                "Stripe Connect webhook secret env var {DEFAULT_STRIPE_CONNECT_WEBHOOK_SECRET_ENV:?} must not be empty"
            ),
            Err(std::env::VarError::NotPresent) => None,
            Err(err) => {
                return Err(err).with_context(|| {
                    format!(
                        "failed to read Stripe Connect webhook secret env var {DEFAULT_STRIPE_CONNECT_WEBHOOK_SECRET_ENV:?}"
                    )
                });
            }
        },
    };

    let Some(primary) = primary_secret else {
        if prev_env.is_some() {
            bail!("--stripe-connect-webhook-previous-secret-env requires a primary Stripe Connect webhook secret");
        }
        return Ok(None);
    };

    let mut cfg = StripeConnectWebhookConfig::new(primary.as_bytes())?;
    if let Some(prev_name) = prev_env {
        let prev_val = read_env(&prev_name)
            .with_context(|| format!("previous Stripe Connect webhook secret env var {prev_name:?} is not set"))?;
        if prev_val.is_empty() {
            bail!("previous Stripe Connect webhook secret env var {prev_name:?} must not be empty");
        }
        cfg = cfg.with_previous(prev_val.as_bytes())?;
    }
    Ok(Some(cfg))
}

fn parse_payvy_inbound_domain(args: &Args) -> anyhow::Result<Option<String>> {
    let Some(raw) = non_empty(args.payvy_inbound_domain.as_deref()) else {
        return Ok(None);
    };
    let domain = visibooks_domain::ap_ownership::validate_inbound_domain(&raw).map_err(|_| {
        anyhow::anyhow!(
            "--payvy-inbound-domain (VISIBOOKS_PAYVY_INBOUND_DOMAIN) must be a valid domain name (got {raw:?})"
        )
    })?;
    Ok(Some(domain))
}

fn parse_expo_push(
    args: &Args,
    read_env: impl Fn(&str) -> Result<String, std::env::VarError>,
) -> anyhow::Result<(Arc<dyn ExpoPush>, String)> {
    let endpoint_override = non_empty(args.expo_push_endpoint.as_deref());
    let token_env = non_empty(args.expo_push_access_token_env.as_deref());

    if !args.expo_push_enabled && endpoint_override.is_none() && token_env.is_none() {
        return Ok((Arc::new(DisabledExpoPush), "disabled".to_owned()));
    }

    let access_token = match token_env {
        Some(env_name) => {
            let val = read_env(&env_name)
                .with_context(|| format!("Expo push access token env var {env_name:?} is not set"))?;
            if val.trim().is_empty() {
                bail!("Expo push access token env var {env_name:?} must not be empty");
            }
            Some(val)
        }
        None => None,
    };

    let endpoint = endpoint_override.unwrap_or_else(|| DEFAULT_EXPO_PUSH_ENDPOINT.to_owned());
    let client = HttpExpoPush::new(ExpoPushConfig { endpoint, access_token })?;
    let summary = format!("http (endpoint={})", client.endpoint());
    Ok((Arc::new(client), summary))
}

fn parse_email_ingest(
    args: &Args,
    read_env: impl Fn(&str) -> Result<String, std::env::VarError>,
) -> anyhow::Result<Option<EmailIngestConfig>> {
    let explicit_env = non_empty(args.email_ingest_secret_env.as_deref());
    let secret = match explicit_env {
        Some(env_name) => {
            let val =
                read_env(&env_name).with_context(|| format!("email ingest secret env var {env_name:?} is not set"))?;
            if val.is_empty() {
                bail!("email ingest secret env var {env_name:?} must not be empty");
            }
            Some(val)
        }
        None => match read_env(DEFAULT_EMAIL_INGEST_SECRET_ENV) {
            Ok(val) if !val.is_empty() => Some(val),
            Ok(_) => bail!("email ingest secret env var {DEFAULT_EMAIL_INGEST_SECRET_ENV:?} must not be empty"),
            Err(std::env::VarError::NotPresent) => None,
            Err(err) => {
                return Err(err).with_context(|| {
                    format!("failed to read email ingest secret env var {DEFAULT_EMAIL_INGEST_SECRET_ENV:?}")
                });
            }
        },
    };

    let Some(secret) = secret else {
        return Ok(None);
    };

    let own_domains: Vec<String> = match non_empty(args.email_ingest_own_domains.as_deref()) {
        Some(raw) => raw
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_ascii_lowercase)
            .collect(),
        None => {
            let mut defaults: Vec<String> = visibooks_domain::email_ingest::DEFAULT_OWN_SENDING_DOMAINS
                .iter()
                .map(|s| (*s).to_owned())
                .collect();
            let inbox = args.inbox_domain.trim().to_ascii_lowercase();
            if !inbox.is_empty() && !defaults.iter().any(|d| d == &inbox) {
                defaults.push(inbox);
            }
            defaults
        }
    };

    Ok(Some(EmailIngestConfig::new(secret.as_bytes(), own_domains)?))
}

fn parse_receipt_pdf_text(args: &Args) -> (Arc<dyn PdfText>, String) {
    if args.receipt_pdftotext_enabled {
        (
            Arc::new(PdftotextCliPdfText),
            "pdftotext_cli (with lopdf fallback)".to_owned(),
        )
    } else {
        (Arc::new(LopdfPdfText), "lopdf".to_owned())
    }
}

fn parse_receipt_ocr(
    args: &Args,
    read_env: impl Fn(&str) -> Result<String, std::env::VarError>,
) -> anyhow::Result<(Arc<dyn Ocr>, String)> {
    let project_id = non_empty(args.google_document_ai_project_id.as_deref());
    let processor_id = non_empty(args.google_document_ai_processor_id.as_deref()).or_else(|| {
        read_env("GOOGLE_DOCUMENT_AI_OCR_PROCESSOR_ID")
            .ok()
            .and_then(|v| non_empty(Some(&v)))
    });
    let creds_env = non_empty(args.google_cloud_credentials_env.as_deref())
        .unwrap_or_else(|| DEFAULT_GOOGLE_CLOUD_CREDENTIALS_ENV.to_owned());
    let credentials_json = read_env(&creds_env).ok().and_then(|v| non_empty(Some(&v)));

    let (Some(project_id), Some(processor_id), Some(credentials_json)) = (project_id, processor_id, credentials_json)
    else {
        return Ok((Arc::new(UnconfiguredOcr), "unconfigured".to_owned()));
    };

    let location =
        non_empty(Some(&args.google_document_ai_location)).unwrap_or_else(|| DEFAULT_DOCUMENT_AI_LOCATION.to_owned());
    let client = DocumentAiOcr::new(DocumentAiConfig {
        project_id,
        processor_id,
        location,
        credentials_json: Some(credentials_json),
        endpoint_override: None,
        bearer_token_override: None,
    })?;
    let summary = format!("google_document_ai (endpoint={})", client.endpoint());
    Ok((Arc::new(client), summary))
}

fn parse_pool_config(args: &Args) -> anyhow::Result<PoolConfig> {
    if args.db_max_connections == 0 {
        bail!("--db-max-connections (VISIBOOKS_DB_MAX_CONNECTIONS) must be at least 1");
    }
    if args.db_acquire_timeout_secs == 0 {
        bail!("--db-acquire-timeout-secs (VISIBOOKS_DB_ACQUIRE_TIMEOUT_SECS) must be at least 1");
    }
    Ok(PoolConfig {
        max_connections: args.db_max_connections,
        acquire_timeout: Duration::from_secs(args.db_acquire_timeout_secs),
        statement_timeout: (args.db_statement_timeout_ms > 0)
            .then(|| Duration::from_millis(args.db_statement_timeout_ms)),
    })
}

fn parse_http_timeouts(args: &Args) -> HttpTimeouts {
    HttpTimeouts {
        default: (args.request_timeout_secs > 0).then(|| Duration::from_secs(args.request_timeout_secs)),
        long_running: (args.long_request_timeout_secs > 0).then(|| Duration::from_secs(args.long_request_timeout_secs)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_args() -> Args {
        Args {
            command: None,
            database_url: Some("postgres://localhost/test".into()),
            bind: "127.0.0.1:8090".into(),
            confirm_key: None,
            dev_auth: false,
            auth_issuer: None,
            auth_client_id: None,
            auth_client_secret_env: None,
            auth_public_origin: None,
            auth_production: false,
            auth_suite_sign_out: false,
            auth_app_access_claim: auth::DEFAULT_APP_ACCESS_CLAIM.into(),
            auth_app_key: auth::DEFAULT_APP_KEY.into(),
            auth_admin_console_url: None,
            entitlement_url: None,
            inbox_domain: visibooks_domain::settings::DEFAULT_INBOX_DOMAIN.into(),
            storage_backend: "local".into(),
            storage_dir: "./data/blobs".into(),
            storage_public_origin: None,
            download_signing_key_env: None,
            s3_endpoint: None,
            s3_bucket: None,
            s3_region: "auto".into(),
            s3_access_key_id: None,
            s3_secret_access_key_env: None,
            s3_path_style: true,
            mail_backend: "recording".into(),
            mail_from: visibooks_domain::mail::DEFAULT_FROM_EMAIL.into(),
            mail_public_origin: None,
            mail_app_origin: "http://localhost:5174".into(),
            ses_region: None,
            ses_access_key_id: None,
            ses_secret_access_key_env: None,
            ses_configuration_set: visibooks_domain::mail::DEFAULT_SES_CONFIGURATION_SET.into(),
            ses_endpoint: None,
            organisations_url: None,
            membership_webhook_secret_env: None,
            membership_webhook_previous_secret_env: None,
            stripe_api_base_url: None,
            stripe_secret_key_env: None,
            stripe_connect_base_url: None,
            stripe_connect_client_id_env: None,
            stripe_connect_return_url: None,
            stripe_connect_webhook_secret_env: None,
            stripe_connect_webhook_previous_secret_env: None,
            ses_secret_access_key_file: None,
            ses_session_token_env: None,
            ses_session_token_file: None,
            ses_sns_topic_arn: None,
            payvy_inbound_domain: None,
            expo_push_enabled: false,
            expo_push_endpoint: None,
            expo_push_access_token_env: None,
            email_ingest_secret_env: None,
            email_ingest_own_domains: None,
            google_document_ai_project_id: None,
            google_document_ai_processor_id: None,
            google_document_ai_location: DEFAULT_DOCUMENT_AI_LOCATION.into(),
            google_cloud_credentials_env: None,
            receipt_pdftotext_enabled: false,
            migrate_on_boot: true,
            outbound: OutboundMode::On,
            log_format: LogFormat::Text,
            db_max_connections: DEFAULT_MAX_CONNECTIONS,
            db_acquire_timeout_secs: DEFAULT_ACQUIRE_TIMEOUT.as_secs(),
            db_statement_timeout_ms: DEFAULT_STATEMENT_TIMEOUT.as_millis() as u64,
            request_timeout_secs: DEFAULT_REQUEST_TIMEOUT.as_secs(),
            long_request_timeout_secs: DEFAULT_LONG_REQUEST_TIMEOUT.as_secs(),
            idempotency_retention_days: visibooks_domain::payvy::DEFAULT_COMMAND_IDEMPOTENCY_RETENTION_DAYS,
        }
    }

    #[test]
    fn payvy_inbound_domain_is_none_when_unset_and_validated_when_set() {
        assert_eq!(parse_payvy_inbound_domain(&base_args()).unwrap(), None);

        let mut args = base_args();
        args.payvy_inbound_domain = Some("  IN.PAYVY.EXAMPLE  ".into());
        assert_eq!(
            parse_payvy_inbound_domain(&args).unwrap().as_deref(),
            Some("in.payvy.example")
        );

        args.payvy_inbound_domain = Some("not a domain".into());
        assert!(parse_payvy_inbound_domain(&args).is_err());
    }

    #[test]
    fn expo_push_is_disabled_by_default_and_configurable_when_enabled() {
        let (_client, summary) = parse_expo_push(&base_args(), |_| Err(std::env::VarError::NotPresent)).unwrap();
        assert_eq!(summary, "disabled");

        let mut args = base_args();
        args.expo_push_enabled = true;
        let (_client, summary) = parse_expo_push(&args, |_| Err(std::env::VarError::NotPresent)).unwrap();
        assert!(summary.contains("https://exp.host/--/api/v2/push/send"));

        args.expo_push_endpoint = Some("http://127.0.0.1:9999/push".into());
        args.expo_push_access_token_env = Some("TEST_EXPO_TOKEN".into());
        let (_client, summary) = parse_expo_push(&args, |name| match name {
            "TEST_EXPO_TOKEN" => Ok("expo-test-secret".into()),
            _ => Err(std::env::VarError::NotPresent),
        })
        .unwrap();
        assert!(summary.contains("http://127.0.0.1:9999/push"));
        assert!(!summary.contains("expo-test-secret"));

        // Bad endpoint is rejected at startup.
        args.expo_push_endpoint = Some("ftp://bad.example".into());
        assert!(parse_expo_push(&args, |_| Ok("expo-test-secret".into())).is_err());
    }

    #[test]
    fn auth_config_is_none_when_unset() {
        let cfg = parse_suite_auth_config(&base_args(), |_| Err(std::env::VarError::NotPresent)).unwrap();
        assert!(cfg.is_none());
    }

    #[test]
    fn auth_config_reads_secret_from_named_env_var() {
        let mut args = base_args();
        args.auth_issuer = Some("http://127.0.0.1:9000".into());
        args.auth_client_id = Some("cid-1".into());
        args.auth_client_secret_env = Some("CUSTOM_OIDC_SECRET".into());
        args.auth_public_origin = Some("http://127.0.0.1:8090".into());

        let cfg = parse_suite_auth_config(&args, |name| match name {
            "CUSTOM_OIDC_SECRET" => Ok("super-secret-value".into()),
            _ => Err(std::env::VarError::NotPresent),
        })
        .unwrap()
        .expect("configured");

        assert_eq!(cfg.issuer, "http://127.0.0.1:9000");
        assert_eq!(cfg.client_id, "cid-1");
        assert_eq!(cfg.client_secret, "super-secret-value");
        assert_eq!(cfg.public_origin, "http://127.0.0.1:8090");
        assert!(!cfg.production);
    }

    #[test]
    fn auth_config_rejects_partial_config_or_missing_secret() {
        let mut partial = base_args();
        partial.auth_issuer = Some("https://suite.example".into());
        assert!(parse_suite_auth_config(&partial, |_| Ok("sec".into())).is_err());

        let mut missing_secret = base_args();
        missing_secret.auth_issuer = Some("https://suite.example".into());
        missing_secret.auth_client_id = Some("cid".into());
        missing_secret.auth_public_origin = Some("https://books.example".into());
        missing_secret.auth_client_secret_env = Some("MISSING_SECRET".into());
        let err = parse_suite_auth_config(&missing_secret, |_| Err(std::env::VarError::NotPresent)).unwrap_err();
        assert!(err.to_string().contains("MISSING_SECRET"));
    }

    #[test]
    fn auth_config_auto_enables_production_for_https_origin() {
        let mut args = base_args();
        args.auth_issuer = Some("https://suite.example".into());
        args.auth_client_id = Some("cid".into());
        args.auth_public_origin = Some("https://books.example".into());

        let cfg = parse_suite_auth_config(&args, |name| match name {
            DEFAULT_CLIENT_SECRET_ENV => Ok("sec".into()),
            _ => Err(std::env::VarError::NotPresent),
        })
        .unwrap()
        .unwrap();
        assert!(cfg.production);
    }

    #[test]
    fn entitlement_config_uses_oidc_client_id_and_secret_env() {
        assert!(
            parse_entitlement(&base_args(), |_| Err(std::env::VarError::NotPresent))
                .unwrap()
                .is_none()
        );

        // Missing client_id fails.
        let mut missing_cid = base_args();
        missing_cid.entitlement_url = Some("http://127.0.0.1:9999/api/apps/entitlement".into());
        assert!(parse_entitlement(&missing_cid, |_| Ok("sec".into())).is_err());

        // Missing secret env fails with the env var name (not a secret).
        let mut missing_sec = base_args();
        missing_sec.entitlement_url = Some("http://127.0.0.1:9999/api/apps/entitlement".into());
        missing_sec.auth_client_id = Some("cid-1".into());
        missing_sec.auth_client_secret_env = Some("MY_SUITE_SECRET".into());
        let err = parse_entitlement(&missing_sec, |_| Err(std::env::VarError::NotPresent)).unwrap_err();
        assert!(err.to_string().contains("MY_SUITE_SECRET"));

        // Configured client reads secret through VISIBOOKS_AUTH_CLIENT_SECRET_ENV and never exposes it in Debug.
        let secret = "super-secret-basic-password";
        let ent = parse_entitlement(&missing_sec, |name| match name {
            "MY_SUITE_SECRET" => Ok(secret.into()),
            _ => Err(std::env::VarError::NotPresent),
        })
        .unwrap()
        .expect("configured");
        assert_eq!(ent.url(), "http://127.0.0.1:9999/api/apps/entitlement");
        let debug_str = format!("{ent:?}");
        assert!(!debug_str.contains(secret));
        assert!(debug_str.contains("[REDACTED]"));
    }

    #[test]
    fn auth_config_parses_app_key_and_validates_admin_console_url() {
        let mut args = base_args();
        args.auth_issuer = Some("https://accounts.example.test".into());
        args.auth_client_id = Some("cid-1".into());
        args.auth_public_origin = Some("https://books.example.test".into());
        args.auth_app_key = "custom_books".into();
        args.auth_admin_console_url = Some("https://accounts.example.test/admin/apps".into());

        let cfg = parse_suite_auth_config(&args, |name| match name {
            DEFAULT_CLIENT_SECRET_ENV => Ok("secret-value".into()),
            _ => Err(std::env::VarError::NotPresent),
        })
        .unwrap()
        .unwrap();
        assert_eq!(cfg.app_key, "custom_books");
        assert_eq!(cfg.app_access_claim, "visi_apps");
        assert_eq!(
            cfg.admin_console_url.as_deref(),
            Some("https://accounts.example.test/admin/apps")
        );
        let debug_str = format!("{cfg:?}");
        assert!(!debug_str.contains("secret-value"));
        assert!(debug_str.contains("[REDACTED]"));

        // Production rejects non-HTTPS admin console URL.
        args.auth_admin_console_url = Some("http://accounts.example.test/admin/apps".into());
        assert!(
            parse_suite_auth_config(&args, |name| match name {
                DEFAULT_CLIENT_SECRET_ENV => Ok("secret-value".into()),
                _ => Err(std::env::VarError::NotPresent),
            })
            .is_err()
        );
    }

    #[test]
    fn blob_store_config_defaults_to_local_and_validates_s3_secret_env() {
        let confirm = ConfirmKey::new(&[3u8; 32]);
        let (_, summary) = parse_blob_store(&base_args(), &confirm, |_| Err(std::env::VarError::NotPresent)).unwrap();
        assert_eq!(summary, "local (./data/blobs)");

        let mut s3_missing_secret = base_args();
        s3_missing_secret.storage_backend = "s3".into();
        s3_missing_secret.s3_endpoint = Some("https://acct.r2.cloudflarestorage.com".into());
        s3_missing_secret.s3_bucket = Some("books".into());
        s3_missing_secret.s3_access_key_id = Some("AKIA123".into());
        s3_missing_secret.s3_secret_access_key_env = Some("MY_R2_SECRET".into());
        let err = parse_blob_store(&s3_missing_secret, &confirm, |_| Err(std::env::VarError::NotPresent))
            .err()
            .expect("missing secret must fail");
        assert!(err.to_string().contains("MY_R2_SECRET"));

        let secret = "never-put-me-in-logs-or-summary";
        let (_, s3_summary) = parse_blob_store(&s3_missing_secret, &confirm, |name| match name {
            "MY_R2_SECRET" => Ok(secret.into()),
            _ => Err(std::env::VarError::NotPresent),
        })
        .unwrap();
        assert_eq!(s3_summary, "s3 (bucket=books, region=auto)");
        assert!(!s3_summary.contains(secret));
    }

    #[test]
    fn mailer_config_defaults_to_recording_and_validates_ses_secret_env() {
        let (_, summary) = parse_mailer(&base_args(), false, |_| Err(std::env::VarError::NotPresent)).unwrap();
        assert_eq!(summary, "recording (from=hello@visibooks.app)");

        let mut ses_missing_secret = base_args();
        ses_missing_secret.mail_backend = "ses".into();
        ses_missing_secret.ses_region = Some("us-east-1".into());
        ses_missing_secret.ses_access_key_id = Some("AKIA123".into());
        ses_missing_secret.ses_secret_access_key_env = Some("MY_SES_SECRET".into());
        let err = parse_mailer(&ses_missing_secret, false, |_| Err(std::env::VarError::NotPresent))
            .err()
            .expect("missing SES secret must fail");
        assert!(err.to_string().contains("MY_SES_SECRET"));

        let secret = "never-expose-ses-secret";
        let (_, ses_summary) = parse_mailer(&ses_missing_secret, false, |name| match name {
            "MY_SES_SECRET" => Ok(secret.into()),
            _ => Err(std::env::VarError::NotPresent),
        })
        .unwrap();
        assert!(ses_summary.contains("us-east-1"));
        assert!(!ses_summary.contains(secret));

        // Loading SES secret and session token from secret files works and never logs secrets.
        let dir = tempfile::tempdir().unwrap();
        let secret_path = dir.path().join("ses_secret");
        let token_path = dir.path().join("ses_token");
        std::fs::write(&secret_path, format!("{secret}\n")).unwrap();
        let tok = "never-expose-ses-session-token";
        std::fs::write(&token_path, format!("{tok}\r\n")).unwrap();

        let mut ses_from_file = base_args();
        ses_from_file.mail_backend = "ses".into();
        ses_from_file.ses_region = Some("us-west-2".into());
        ses_from_file.ses_access_key_id = Some("AKIAFILE".into());
        ses_from_file.ses_secret_access_key_file = Some(secret_path.to_str().unwrap().to_owned());
        ses_from_file.ses_session_token_file = Some(token_path.to_str().unwrap().to_owned());

        let (_, file_summary) = parse_mailer(&ses_from_file, true, |_| Err(std::env::VarError::NotPresent)).unwrap();
        assert!(file_summary.contains("us-west-2"));
        assert!(!file_summary.contains(secret));
        assert!(!file_summary.contains(tok));
    }

    #[test]
    fn recording_mailer_is_replaced_by_a_refusing_mailer_in_production() {
        let (_, summary) = parse_mailer(&base_args(), true, |_| Err(std::env::VarError::NotPresent)).unwrap();
        assert!(summary.starts_with("disabled"), "{summary}");
    }

    #[test]
    fn organisations_client_defaults_to_issuer_and_allows_url_override() {
        assert!(parse_organisations(&base_args(), None).unwrap().is_none());

        let mut url_without_issuer = base_args();
        url_without_issuer.organisations_url = Some("https://accounts.example".into());
        assert!(parse_organisations(&url_without_issuer, None).is_err());

        let cfg = SuiteAuthConfig {
            issuer: "https://accounts.example/".into(),
            client_id: "cid-1".into(),
            client_secret: "super-secret-value".into(),
            public_origin: "https://books.example".into(),
            production: true,
            suite_sign_out: false,
            app_access_claim: visibooks_server::auth::DEFAULT_APP_ACCESS_CLAIM.into(),
            app_key: visibooks_server::auth::DEFAULT_APP_KEY.into(),
            admin_console_url: Some("https://accounts.example/admin/apps".into()),
        };
        let default_client = parse_organisations(&base_args(), Some(&cfg)).unwrap().unwrap();
        assert_eq!(default_client.base_url(), "https://accounts.example");
        assert!(!format!("{default_client:?}").contains("super-secret-value"));

        let mut override_args = base_args();
        override_args.organisations_url = Some("http://127.0.0.1:9001/".into());
        let override_client = parse_organisations(&override_args, Some(&cfg)).unwrap().unwrap();
        assert_eq!(override_client.base_url(), "http://127.0.0.1:9001");
    }

    #[test]
    fn membership_webhook_config_uses_secret_env_indirection_and_redacts_debug() {
        assert!(
            parse_membership_webhook(&base_args(), None, |_| Err(std::env::VarError::NotPresent))
                .unwrap()
                .is_none()
        );

        let mut without_issuer = base_args();
        without_issuer.membership_webhook_secret_env = Some("WH_SECRET".into());
        assert!(parse_membership_webhook(&without_issuer, None, |_| Ok("sec".into())).is_err());

        let cfg = SuiteAuthConfig {
            issuer: "https://accounts.example".into(),
            client_id: "cid-1".into(),
            client_secret: "oidc-secret".into(),
            public_origin: "https://books.example".into(),
            production: true,
            suite_sign_out: false,
            app_access_claim: visibooks_server::auth::DEFAULT_APP_ACCESS_CLAIM.into(),
            app_key: visibooks_server::auth::DEFAULT_APP_KEY.into(),
            admin_console_url: Some("https://accounts.example/admin/apps".into()),
        };

        // Missing explicitly named secret env fails naming the env var.
        let mut missing = base_args();
        missing.membership_webhook_secret_env = Some("MY_WEBHOOK_SECRET".into());
        let err = parse_membership_webhook(&missing, Some(&cfg), |_| Err(std::env::VarError::NotPresent)).unwrap_err();
        assert!(err.to_string().contains("MY_WEBHOOK_SECRET"));

        // Configured secret loads via env indirection and never appears in Debug.
        let secret = "super-secret-hmac-signing-key";
        let prev = "previous-secret-hmac-signing-key";
        missing.membership_webhook_previous_secret_env = Some("MY_PREV_WEBHOOK_SECRET".into());
        let wh = parse_membership_webhook(&missing, Some(&cfg), |name| match name {
            "MY_WEBHOOK_SECRET" => Ok(secret.into()),
            "MY_PREV_WEBHOOK_SECRET" => Ok(prev.into()),
            _ => Err(std::env::VarError::NotPresent),
        })
        .unwrap()
        .expect("configured");
        let debug_str = format!("{wh:?}");
        assert!(!debug_str.contains(secret));
        assert!(!debug_str.contains(prev));
        assert!(debug_str.contains("[REDACTED]"));
        assert_eq!(wh.secret_slices().len(), 2);
    }

    #[test]
    fn stripe_payouts_config_uses_secret_env_indirection_and_never_logs_values() {
        let (unconfigured, summary) =
            parse_stripe_payouts(&base_args(), |_| Err(std::env::VarError::NotPresent)).unwrap();
        assert_eq!(summary, "disabled");
        assert!(!unconfigured.is_configured());

        let mut args = base_args();
        args.stripe_secret_key_env = Some("MY_STRIPE_KEY".into());
        let err = parse_stripe_payouts(&args, |_| Err(std::env::VarError::NotPresent))
            .err()
            .expect("missing secret key env must fail");
        assert!(err.to_string().contains("MY_STRIPE_KEY"));

        // Payouts are read only from each company's own connected account; a
        // server-wide account ID in the environment is never read.
        let secret = "sk_test_fake_never_appear_in_logs";
        let (configured, summary) = parse_stripe_payouts(&args, |name| match name {
            "MY_STRIPE_KEY" => Ok(secret.into()),
            "VISIBOOKS_STRIPE_CONNECT_ACCOUNT_ID" => panic!("server-wide connected account must never be read"),
            _ => Err(std::env::VarError::NotPresent),
        })
        .unwrap();
        assert!(summary.contains("https://api.stripe.com"));
        assert!(summary.contains("per-company Connect accounts"));
        assert!(!summary.contains(secret));
        assert!(configured.is_configured());
    }

    #[test]
    fn stripe_connect_config_return_url_and_webhook_redaction() {
        // Unconfigured by default.
        let (_, summary) = parse_stripe_connect(&base_args(), |_| Err(std::env::VarError::NotPresent)).unwrap();
        assert_eq!(summary, "disabled");
        assert!(parse_stripe_connect_return_url(&base_args()).unwrap().is_none());
        assert!(
            parse_stripe_connect_webhook(&base_args(), |_| Err(std::env::VarError::NotPresent))
                .unwrap()
                .is_none()
        );

        // Return URL derives from auth_public_origin or explicit flag.
        let mut derived = base_args();
        derived.auth_public_origin = Some("https://books.example.test/".into());
        assert_eq!(
            parse_stripe_connect_return_url(&derived).unwrap().as_deref(),
            Some("https://books.example.test/settings/payments")
        );
        derived.stripe_connect_return_url = Some("https://custom.example.test/payments".into());
        assert_eq!(
            parse_stripe_connect_return_url(&derived).unwrap().as_deref(),
            Some("https://custom.example.test/payments")
        );

        // Connect client and webhook secrets never appear in summaries or Debug.
        let secret = "sk_test_fake_connect_secret";
        let client_id = "ca_fake_connect_client_id";
        let wh_secret = "whsec_fake_connect_primary";
        let wh_prev = "whsec_fake_connect_previous";

        let mut args = base_args();
        args.stripe_secret_key_env = Some("STRIPE_KEY_TEST".into());
        args.stripe_connect_client_id_env = Some("STRIPE_CID_TEST".into());
        args.stripe_connect_webhook_secret_env = Some("STRIPE_WH_TEST".into());
        args.stripe_connect_webhook_previous_secret_env = Some("STRIPE_WH_PREV_TEST".into());

        let (_, connect_summary) = parse_stripe_connect(&args, |name| match name {
            "STRIPE_KEY_TEST" => Ok(secret.into()),
            "STRIPE_CID_TEST" => Ok(client_id.into()),
            _ => Err(std::env::VarError::NotPresent),
        })
        .unwrap();
        assert!(connect_summary.contains("deauthorize_oauth=true"));
        assert!(!connect_summary.contains(secret));
        assert!(!connect_summary.contains(client_id));

        let wh = parse_stripe_connect_webhook(&args, |name| match name {
            "STRIPE_WH_TEST" => Ok(wh_secret.into()),
            "STRIPE_WH_PREV_TEST" => Ok(wh_prev.into()),
            _ => Err(std::env::VarError::NotPresent),
        })
        .unwrap()
        .expect("webhook configured");
        let wh_dbg = format!("{wh:?}");
        assert!(!wh_dbg.contains(wh_secret));
        assert!(!wh_dbg.contains(wh_prev));
        assert!(wh_dbg.contains("[REDACTED]"));
        assert_eq!(wh.secret_slices().len(), 2);
    }

    #[test]
    fn email_ingest_config_disabled_when_unset_and_redacts_secret() {
        assert!(
            parse_email_ingest(&base_args(), |_| Err(std::env::VarError::NotPresent))
                .unwrap()
                .is_none()
        );

        let mut args = base_args();
        args.email_ingest_secret_env = Some("TEST_INGEST_SECRET".into());
        args.email_ingest_own_domains = Some("visibooks.example, E.VISIBOOKS.EXAMPLE".into());

        assert!(parse_email_ingest(&args, |_| Err(std::env::VarError::NotPresent)).is_err());

        let secret = "super-secret-ingest-key-value";
        let cfg = parse_email_ingest(&args, |name| match name {
            "TEST_INGEST_SECRET" => Ok(secret.into()),
            _ => Err(std::env::VarError::NotPresent),
        })
        .unwrap()
        .expect("configured");

        assert!(cfg.verify_secret(Some(secret)));
        assert!(!cfg.verify_secret(Some("wrong")));
        assert_eq!(
            cfg.own_sending_domains,
            vec!["visibooks.example", "e.visibooks.example"]
        );
        let dbg = format!("{cfg:?}");
        assert!(!dbg.contains(secret));
        assert!(dbg.contains("[REDACTED]"));
    }

    #[test]
    fn receipt_ocr_and_pdf_text_default_to_unconfigured_and_lopdf() {
        let (_, pdf_summary) = parse_receipt_pdf_text(&base_args());
        assert_eq!(pdf_summary, "lopdf");

        let mut args = base_args();
        args.receipt_pdftotext_enabled = true;
        let (_, cli_summary) = parse_receipt_pdf_text(&args);
        assert!(cli_summary.contains("pdftotext_cli"));

        let (_, ocr_summary) = parse_receipt_ocr(&base_args(), |_| Err(std::env::VarError::NotPresent)).unwrap();
        assert_eq!(ocr_summary, "unconfigured");

        // Partial config stays unconfigured rather than failing startup.
        let mut partial = base_args();
        partial.google_document_ai_project_id = Some("proj-1".into());
        let (_, partial_summary) = parse_receipt_ocr(&partial, |_| Err(std::env::VarError::NotPresent)).unwrap();
        assert_eq!(partial_summary, "unconfigured");
    }

    #[test]
    fn cli_parses_migrate_subcommand_and_deploy_flags() {
        let dev = Args::try_parse_from(["visibooks", "--database-url", "postgres://localhost/test"]).unwrap();
        assert_eq!(dev.command, None);
        assert!(dev.migrate_on_boot);
        assert_eq!(dev.outbound, OutboundMode::On);
        assert_eq!(dev.log_format, LogFormat::Text);

        let deployed = Args::try_parse_from([
            "visibooks",
            "--database-url",
            "postgres://localhost/test",
            "--migrate-on-boot=false",
            "--outbound=off",
            "--log-format=json",
        ])
        .unwrap();
        assert_eq!(deployed.command, None);
        assert!(!deployed.migrate_on_boot);
        assert_eq!(deployed.outbound, OutboundMode::Off);
        assert_eq!(deployed.log_format, LogFormat::Json);

        let migrate_after =
            Args::try_parse_from(["visibooks", "--database-url", "postgres://localhost/test", "migrate"]).unwrap();
        assert_eq!(migrate_after.command, Some(Command::Migrate));
        assert_eq!(
            require_database_url(&migrate_after).unwrap(),
            "postgres://localhost/test"
        );

        let migrate_with_trailing_flag = Args::try_parse_from([
            "visibooks",
            "migrate",
            "--database-url",
            "postgres://localhost/test",
            "--log-format=json",
        ])
        .unwrap();
        assert_eq!(migrate_with_trailing_flag.command, Some(Command::Migrate));
        assert_eq!(
            require_database_url(&migrate_with_trailing_flag).unwrap(),
            "postgres://localhost/test"
        );
        assert_eq!(migrate_with_trailing_flag.log_format, LogFormat::Json);

        let mut missing_db = base_args();
        missing_db.database_url = None;
        assert!(require_database_url(&missing_db).is_err());
        missing_db.database_url = Some("   ".into());
        assert!(require_database_url(&missing_db).is_err());

        assert!(
            Args::try_parse_from([
                "visibooks",
                "--database-url",
                "postgres://localhost/test",
                "--outbound=bogus"
            ])
            .is_err()
        );
    }

    #[tokio::test]
    async fn outbound_off_constructs_no_network_clients_even_when_live_config_is_set() {
        use std::collections::BTreeMap;
        use std::time::Duration;
        use uuid::Uuid;
        use visibooks_domain::mail::EmailKind;
        use visibooks_domain::notification::ExpoPushMessage;
        use visibooks_server::expo_push::ExpoPushError;
        use visibooks_server::mailer::{MailError, OutboundEmail};
        use visibooks_server::receipt_extractor::OcrRequest;
        use visibooks_server::ses_webhook::SnsHttpError;
        use visibooks_server::stripe_connect::StripeConnectError;
        use visibooks_server::webhook_client::{WebhookHttpError, WebhookHttpRequest};

        let mut args = base_args();
        args.outbound = OutboundMode::Off;
        // Populate live settings for EVERY outbound service. None of them may
        // be constructed or even read from env when VISIBOOKS_OUTBOUND=off.
        args.mail_backend = "ses".into();
        args.ses_region = Some("us-east-1".into());
        args.ses_access_key_id = Some("AKIA_FAKE_TEST".into());
        args.ses_secret_access_key_env = Some("SHOULD_NOT_BE_READ_SES".into());
        args.expo_push_enabled = true;
        args.expo_push_endpoint = Some("https://exp.host/--/api/v2/push/send".into());
        args.expo_push_access_token_env = Some("SHOULD_NOT_BE_READ_EXPO".into());
        args.stripe_secret_key_env = Some("SHOULD_NOT_BE_READ_STRIPE".into());
        args.stripe_connect_client_id_env = Some("SHOULD_NOT_BE_READ_STRIPE_CID".into());
        args.google_document_ai_project_id = Some("proj-test".into());
        args.google_document_ai_processor_id = Some("proc-test".into());
        args.google_cloud_credentials_env = Some("SHOULD_NOT_BE_READ_GCP".into());

        let resolved = resolve_outbound_transports(&args, true, |name| {
            panic!("VISIBOOKS_OUTBOUND=off must not read outbound secret env var {name:?}")
        })
        .expect("outbound=off resolves without reading outbound secrets or constructing HTTP clients");

        assert!(resolved.mail_summary.contains("VISIBOOKS_OUTBOUND=off"));
        assert!(resolved.expo_push_summary.contains("VISIBOOKS_OUTBOUND=off"));
        assert!(resolved.webhook_summary.contains("VISIBOOKS_OUTBOUND=off"));
        assert!(resolved.stripe_payouts_summary.contains("VISIBOOKS_OUTBOUND=off"));
        assert!(resolved.stripe_connect_summary.contains("VISIBOOKS_OUTBOUND=off"));
        assert!(resolved.sns_summary.contains("VISIBOOKS_OUTBOUND=off"));
        assert!(resolved.receipt_ocr_summary.contains("VISIBOOKS_OUTBOUND=off"));

        assert!(!resolved.stripe_payouts.is_configured());
        assert!(matches!(
            resolved.stripe_connect.create_account().await,
            Err(StripeConnectError::NotConfigured)
        ));

        // Email send refuses cleanly without touching SES.
        let email = OutboundEmail {
            kind: EmailKind::InvoicePosted,
            from: "hello@visibooks.example".into(),
            to: vec!["customer@northwind.example".into()],
            cc: vec![],
            bcc: vec![],
            reply_to: None,
            subject: "Invoice #1".into(),
            text_body: "Test".into(),
            html_body: None,
            headers: BTreeMap::new(),
            attachments: vec![],
        };
        assert!(matches!(
            resolved.mailer.send(&email).await,
            Err(MailError::NotImplemented(_))
        ));

        // Expo push refuses cleanly without touching Expo.
        let push_msg = ExpoPushMessage {
            to: "ExponentPushToken[test]".into(),
            title: "Test".into(),
            body: "Test".into(),
            sound: "default".into(),
            channel_id: "default".into(),
            data: serde_json::json!({}),
        };
        assert!(matches!(
            resolved.expo_push.deliver(&[push_msg]).await,
            Err(ExpoPushError::Disabled)
        ));

        // Outbound webhook refuses both DNS lookup and HTTP POST without touching network.
        assert!(
            resolved
                .webhook_http
                .resolve_host("hooks.example.test", 443)
                .await
                .is_err()
        );
        let wh_req = WebhookHttpRequest {
            url: "https://hooks.example.test/receive".into(),
            event_type: "invoice.posted".into(),
            delivery_id: Uuid::now_v7(),
            timestamp: 1_700_000_000,
            signature: "sha256=deadbeef".into(),
            body: "{}".into(),
            timeout: Duration::from_secs(5),
        };
        assert!(matches!(
            resolved.webhook_http.send(wh_req).await,
            Err(WebhookHttpError::RequestFailed(_))
        ));

        // SNS cert fetch and subscription confirmation refuse without touching network.
        assert!(matches!(
            resolved
                .sns_client
                .fetch_signing_cert("https://sns.us-east-1.amazonaws.com/cert.pem")
                .await,
            Err(SnsHttpError::Request(_))
        ));
        assert!(matches!(
            resolved
                .sns_client
                .confirm_subscription("https://sns.us-east-1.amazonaws.com/?Action=ConfirmSubscription")
                .await,
            Err(SnsHttpError::Request(_))
        ));

        // Cloud OCR returns empty output without touching Google Cloud.
        let ocr_out = resolved
            .receipt_ocr
            .recognize(&OcrRequest {
                bytes: b"%PDF-1.4".to_vec(),
                content_type: "application/pdf".into(),
            })
            .await;
        assert!(!ocr_out.success);
        assert!(ocr_out.text.is_none());
    }

    #[test]
    fn pool_config_and_http_timeouts_parse_defaults_overrides_and_zero_disable() {
        let defaults = parse_pool_config(&base_args()).unwrap();
        assert_eq!(defaults, PoolConfig::default());

        let default_http = parse_http_timeouts(&base_args());
        assert_eq!(default_http, HttpTimeouts::default());

        let mut custom = base_args();
        custom.db_max_connections = 50;
        custom.db_acquire_timeout_secs = 25;
        custom.db_statement_timeout_ms = 0;
        custom.request_timeout_secs = 0;
        custom.long_request_timeout_secs = 600;
        assert_eq!(
            parse_pool_config(&custom).unwrap(),
            PoolConfig {
                max_connections: 50,
                acquire_timeout: Duration::from_secs(25),
                statement_timeout: None,
            }
        );
        assert_eq!(
            parse_http_timeouts(&custom),
            HttpTimeouts {
                default: None,
                long_running: Some(Duration::from_secs(600)),
            }
        );

        let mut bad_max = base_args();
        bad_max.db_max_connections = 0;
        assert!(parse_pool_config(&bad_max).is_err());

        let mut bad_acquire = base_args();
        bad_acquire.db_acquire_timeout_secs = 0;
        assert!(parse_pool_config(&bad_acquire).is_err());
    }
}
