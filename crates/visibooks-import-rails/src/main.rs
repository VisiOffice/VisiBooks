use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use anyhow::{Context, bail};
use chrono::Utc;
use clap::{ArgAction, Args, CommandFactory, Parser, Subcommand};
use tracing_subscriber::EnvFilter;
use uuid::Uuid;
use visibooks_import_rails::{
    BlobCopier, BlobSource, BlobTarget, DEFAULT_ISSUER, HostedImportTarget, ImportOptions, LocalBlobTarget,
    S3BlobClient, S3ClientConfig, VerifiedBlobCopier, VerifyOptions, default_importers_with_copier,
    run_hosted_import_with_importers, run_import_with_importers, run_verify, write_verify_outputs,
};

const ENV_RAILS_S3_ACCESS_KEY_ID: &str = "RAILS_S3_ACCESS_KEY_ID";
const ENV_RAILS_S3_SECRET_ACCESS_KEY: &str = "RAILS_S3_SECRET_ACCESS_KEY";
const ENV_RAILS_ARCHIVE_S3_ACCESS_KEY_ID: &str = "RAILS_ARCHIVE_S3_ACCESS_KEY_ID";
const ENV_RAILS_ARCHIVE_S3_SECRET_ACCESS_KEY: &str = "RAILS_ARCHIVE_S3_SECRET_ACCESS_KEY";
const ENV_TARGET_S3_ACCESS_KEY_ID: &str = "VISIBOOKS_S3_ACCESS_KEY_ID";
const ENV_TARGET_S3_SECRET_ACCESS_KEY: &str = "VISIBOOKS_S3_SECRET_ACCESS_KEY";
const ENV_AUTH_CLIENT_SECRET_ENV: &str = "VISIBOOKS_AUTH_CLIENT_SECRET_ENV";
const DEFAULT_AUTH_CLIENT_SECRET_ENV: &str = "VISIBOOKS_AUTH_CLIENT_SECRET";

#[derive(Debug, Parser)]
#[command(
    name = "visibooks-import-rails",
    about = "Import and verify one company from a read-only Rails Postgres database into VisiBooks"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,

    /// Postgres URL of the Rails source database (opened read-only).
    #[arg(long, env = "RAILS_DATABASE_URL")]
    rails_url: Option<String>,
    /// Postgres URL of the target VisiBooks database.
    #[arg(long, env = "DATABASE_URL")]
    target_url: Option<String>,
    /// Rails company id (`teams.id`) to import.
    #[arg(long)]
    rails_company: Option<i64>,
    /// Run the full import inside a transaction and roll back at the end.
    #[arg(long, default_value_t = false)]
    dry_run: bool,
    /// Optional Postgres schema containing the Rails tables.
    #[arg(long)]
    rails_schema: Option<String>,
    /// Issuer recorded in `people.issuer` for imported Rails users.
    #[arg(long, default_value = DEFAULT_ISSUER)]
    issuer: String,
    #[command(flatten)]
    hosted: HostedImportArgs,
    #[command(flatten)]
    blobs: BlobCopyArgs,
}

/// Optional hosted suite-organisation target for `visibooks-import-rails`.
///
/// The trusted-app client secret is read exclusively from the environment
/// variable named by `VISIBOOKS_AUTH_CLIENT_SECRET_ENV` (defaulting to
/// `VISIBOOKS_AUTH_CLIENT_SECRET`) and is never accepted as a CLI flag or logged.
#[derive(Debug, Clone, Default, Args, PartialEq, Eq)]
struct HostedImportArgs {
    /// Target Visi suite organisation UUID (`companies.organisation_id`).
    /// Required on hosted imports.
    #[arg(long, env = "VISIBOOKS_ORGANISATION_ID")]
    organisation_id: Option<Uuid>,
    /// Suite OIDC subject (`sub`) of the person running the hosted import.
    /// Must be an owner or admin of `--organisation-id`.
    #[arg(long, visible_alias = "runner-sub", env = "VISIBOOKS_IMPORT_RUNNER_SUBJECT")]
    runner_subject: Option<String>,
    /// Suite OIDC issuer URL (written to `people.issuer` for matched members
    /// and used as the default organisations API base URL).
    #[arg(long, env = "VISIBOOKS_AUTH_ISSUER")]
    auth_issuer: Option<String>,
    /// Optional base URL override for the suite organisations API (defaults to
    /// `--auth-issuer`).
    #[arg(long, env = "VISIBOOKS_ORGANISATIONS_URL")]
    organisations_url: Option<String>,
    /// Trusted-app OIDC client ID used for HTTP Basic auth to the suite
    /// organisations API.
    #[arg(long, env = "VISIBOOKS_AUTH_CLIENT_ID")]
    auth_client_id: Option<String>,
}

/// Optional S3-compatible source (Rails R2/B2) and target VisiBooks blob store
/// configuration for copying attachment and CSV upload files.
///
/// Access keys and secret keys are read exclusively from environment variables
/// (`RAILS_S3_ACCESS_KEY_ID`, `RAILS_S3_SECRET_ACCESS_KEY`,
/// `RAILS_ARCHIVE_S3_ACCESS_KEY_ID`, `RAILS_ARCHIVE_S3_SECRET_ACCESS_KEY`,
/// `VISIBOOKS_S3_ACCESS_KEY_ID`, `VISIBOOKS_S3_SECRET_ACCESS_KEY`) and are
/// never accepted as CLI flags or logged.
#[derive(Debug, Clone, Args, PartialEq, Eq)]
struct BlobCopyArgs {
    /// Legacy Rails S3-compatible endpoint URL (e.g. Cloudflare R2).
    #[arg(long, env = "RAILS_S3_ENDPOINT")]
    source_s3_endpoint: Option<String>,
    /// Legacy Rails source bucket name.
    #[arg(long, env = "RAILS_S3_BUCKET")]
    source_s3_bucket: Option<String>,
    /// Legacy Rails source S3 region (`auto` for Cloudflare R2).
    #[arg(long, env = "RAILS_S3_REGION", default_value = "auto")]
    source_s3_region: String,
    /// Use path-style URLs for the legacy Rails source bucket.
    #[arg(long, env = "RAILS_S3_PATH_STYLE", default_value_t = true, action = ArgAction::Set)]
    source_s3_path_style: bool,

    /// Optional legacy Rails cold-archive S3 endpoint URL (e.g. Backblaze B2).
    #[arg(long, env = "RAILS_ARCHIVE_S3_ENDPOINT")]
    source_archive_s3_endpoint: Option<String>,
    /// Optional legacy Rails cold-archive bucket name.
    #[arg(long, env = "RAILS_ARCHIVE_S3_BUCKET")]
    source_archive_s3_bucket: Option<String>,
    /// Legacy Rails cold-archive S3 region (e.g. `us-west-004` for Backblaze B2).
    #[arg(long, env = "RAILS_ARCHIVE_S3_REGION", default_value = "auto")]
    source_archive_s3_region: String,
    /// Use path-style URLs for the legacy Rails cold-archive bucket.
    #[arg(long, env = "RAILS_ARCHIVE_S3_PATH_STYLE", default_value_t = true, action = ArgAction::Set)]
    source_archive_s3_path_style: bool,

    /// Target VisiBooks blob storage backend: `local` (default) or `s3`.
    #[arg(long, env = "VISIBOOKS_STORAGE_BACKEND", default_value = "local")]
    target_storage_backend: String,
    /// Target directory for local filesystem blob storage (`--target-storage-backend=local`).
    #[arg(long, env = "VISIBOOKS_STORAGE_DIR", default_value = "./data/blobs")]
    target_storage_dir: String,
    /// Target VisiBooks S3-compatible endpoint URL (`--target-storage-backend=s3`).
    #[arg(long, env = "VISIBOOKS_S3_ENDPOINT")]
    target_s3_endpoint: Option<String>,
    /// Target VisiBooks S3 bucket name (`--target-storage-backend=s3`).
    #[arg(long, env = "VISIBOOKS_S3_BUCKET")]
    target_s3_bucket: Option<String>,
    /// Target VisiBooks S3 region (`auto` for Cloudflare R2).
    #[arg(long, env = "VISIBOOKS_S3_REGION", default_value = "auto")]
    target_s3_region: String,
    /// Use path-style URLs for the target VisiBooks S3 bucket.
    #[arg(long, env = "VISIBOOKS_S3_PATH_STYLE", default_value_t = true, action = ArgAction::Set)]
    target_s3_path_style: bool,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Import one company from a read-only Rails Postgres database into VisiBooks.
    Import(Box<ImportArgs>),
    /// Compare one imported company against the Rails snapshot to the cent and write a pass/fail report.
    #[command(name = "verify-import")]
    VerifyImport(VerifyArgs),
}

#[derive(Debug, Args, PartialEq, Eq)]
struct ImportArgs {
    /// Postgres URL of the Rails source database (opened read-only).
    #[arg(long, env = "RAILS_DATABASE_URL")]
    rails_url: String,
    /// Postgres URL of the target VisiBooks database.
    #[arg(long, env = "DATABASE_URL")]
    target_url: String,
    /// Rails company id (`teams.id`) to import.
    #[arg(long)]
    rails_company: i64,
    /// Run the full import inside a transaction and roll back at the end.
    #[arg(long, default_value_t = false)]
    dry_run: bool,
    /// Optional Postgres schema containing the Rails tables.
    #[arg(long)]
    rails_schema: Option<String>,
    /// Issuer recorded in `people.issuer` for imported Rails users.
    #[arg(long, default_value = DEFAULT_ISSUER)]
    issuer: String,
    #[command(flatten)]
    hosted: HostedImportArgs,
    #[command(flatten)]
    blobs: BlobCopyArgs,
}

#[derive(Debug, Args, PartialEq, Eq)]
struct VerifyArgs {
    /// Postgres URL of the Rails source database (opened read-only).
    #[arg(long, env = "RAILS_DATABASE_URL")]
    rails_url: String,
    /// Postgres URL of the target VisiBooks database.
    #[arg(long, env = "DATABASE_URL")]
    target_url: String,
    /// Rails company id (`teams.id`) to verify.
    #[arg(long)]
    rails_company: i64,
    /// Optional Postgres schema containing the Rails tables.
    #[arg(long)]
    rails_schema: Option<String>,
    /// Output path for the verification report (writes both JSON and text summary).
    /// Accepts a `.json` file, a path prefix, or an existing directory.
    #[arg(short = 'o', long, visible_alias = "out")]
    output: PathBuf,
    /// Optional explicit output path for the human-readable text summary.
    #[arg(long, visible_alias = "text-out")]
    summary_output: Option<PathBuf>,
}

enum ResolvedAction {
    Import(Box<ImportArgs>),
    Verify(VerifyArgs),
}

impl Cli {
    fn resolve(self) -> Result<ResolvedAction, clap::Error> {
        match self.command {
            Some(Command::Import(args)) => Ok(ResolvedAction::Import(args)),
            Some(Command::VerifyImport(args)) => Ok(ResolvedAction::Verify(args)),
            None => {
                let rails_url = self.rails_url.ok_or_else(|| {
                    Cli::command().error(
                        clap::error::ErrorKind::MissingRequiredArgument,
                        "--rails-url (or RAILS_DATABASE_URL) is required when no subcommand is specified",
                    )
                })?;
                let target_url = self.target_url.ok_or_else(|| {
                    Cli::command().error(
                        clap::error::ErrorKind::MissingRequiredArgument,
                        "--target-url (or DATABASE_URL) is required when no subcommand is specified",
                    )
                })?;
                let rails_company = self.rails_company.ok_or_else(|| {
                    Cli::command().error(
                        clap::error::ErrorKind::MissingRequiredArgument,
                        "--rails-company is required when no subcommand is specified",
                    )
                })?;
                Ok(ResolvedAction::Import(Box::new(ImportArgs {
                    rails_url,
                    target_url,
                    rails_company,
                    dry_run: self.dry_run,
                    rails_schema: self.rails_schema,
                    issuer: self.issuer,
                    hosted: self.hosted,
                    blobs: self.blobs,
                })))
            }
        }
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "warn".into()))
        .init();

    let cli = Cli::parse();
    let action = match cli.resolve() {
        Ok(a) => a,
        Err(e) => e.exit(),
    };

    match run(action).await {
        Ok(code) => code,
        Err(err) => {
            eprintln!("error: {err:#}");
            ExitCode::from(2)
        }
    }
}

fn non_empty(v: Option<&str>) -> Option<String> {
    v.map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned)
}

fn require_env(
    read_env: &impl Fn(&str) -> Result<String, std::env::VarError>,
    name: &str,
    label: &str,
) -> anyhow::Result<String> {
    let value = read_env(name).with_context(|| format!("{label} environment variable {name} is not set"))?;
    if value.trim().is_empty() {
        bail!("{label} environment variable {name} must not be empty");
    }
    Ok(value)
}

fn build_blob_copier(
    args: &BlobCopyArgs,
    read_env: impl Fn(&str) -> Result<String, std::env::VarError>,
) -> anyhow::Result<Option<(Arc<dyn BlobCopier>, String)>> {
    let src_endpoint = non_empty(args.source_s3_endpoint.as_deref());
    let src_bucket = non_empty(args.source_s3_bucket.as_deref());
    let arch_endpoint = non_empty(args.source_archive_s3_endpoint.as_deref());
    let arch_bucket = non_empty(args.source_archive_s3_bucket.as_deref());

    if src_endpoint.is_none() && src_bucket.is_none() && arch_endpoint.is_none() && arch_bucket.is_none() {
        return Ok(None);
    }

    if src_endpoint.is_none() && src_bucket.is_none() {
        bail!(
            "--source-archive-s3-endpoint/--source-archive-s3-bucket requires \
             --source-s3-endpoint and --source-s3-bucket"
        );
    }

    let src_endpoint =
        src_endpoint.context("--source-s3-endpoint (RAILS_S3_ENDPOINT) is required when blob copying is configured")?;
    let src_bucket =
        src_bucket.context("--source-s3-bucket (RAILS_S3_BUCKET) is required when blob copying is configured")?;
    let src_access_key_id = require_env(&read_env, ENV_RAILS_S3_ACCESS_KEY_ID, "Rails source S3 access key ID")?;
    let src_secret_access_key = require_env(
        &read_env,
        ENV_RAILS_S3_SECRET_ACCESS_KEY,
        "Rails source S3 secret access key",
    )?;
    let primary = S3BlobClient::new(S3ClientConfig {
        endpoint: src_endpoint,
        bucket: src_bucket,
        region: args.source_s3_region.clone(),
        access_key_id: src_access_key_id,
        secret_access_key: src_secret_access_key,
        path_style: args.source_s3_path_style,
    })
    .context("configure Rails primary S3 source")?;

    let (archive, archive_summary): (Option<Arc<dyn BlobSource>>, String) =
        if arch_endpoint.is_some() || arch_bucket.is_some() {
            let arch_endpoint = arch_endpoint.context(
            "--source-archive-s3-endpoint (RAILS_ARCHIVE_S3_ENDPOINT) is required when archive source is configured",
        )?;
            let arch_bucket = arch_bucket.context(
                "--source-archive-s3-bucket (RAILS_ARCHIVE_S3_BUCKET) is required when archive source is configured",
            )?;
            let arch_access_key_id = require_env(
                &read_env,
                ENV_RAILS_ARCHIVE_S3_ACCESS_KEY_ID,
                "Rails archive S3 access key ID",
            )?;
            let arch_secret_access_key = require_env(
                &read_env,
                ENV_RAILS_ARCHIVE_S3_SECRET_ACCESS_KEY,
                "Rails archive S3 secret access key",
            )?;
            let client = S3BlobClient::new(S3ClientConfig {
                endpoint: arch_endpoint,
                bucket: arch_bucket,
                region: args.source_archive_s3_region.clone(),
                access_key_id: arch_access_key_id,
                secret_access_key: arch_secret_access_key,
                path_style: args.source_archive_s3_path_style,
            })
            .context("configure Rails archive S3 source")?;
            let summary = format!(
                ", archive=s3(bucket={}, region={})",
                client.bucket_name(),
                client.region()
            );
            (Some(Arc::new(client)), summary)
        } else {
            (None, String::new())
        };

    let (target, target_summary): (Arc<dyn BlobTarget>, String) =
        match args.target_storage_backend.trim().to_ascii_lowercase().as_str() {
            "local" => {
                let dir = args.target_storage_dir.trim();
                if dir.is_empty() {
                    bail!("--target-storage-dir (VISIBOOKS_STORAGE_DIR) must not be empty");
                }
                (Arc::new(LocalBlobTarget::new(dir)), format!("local({dir})"))
            }
            "s3" => {
                let endpoint = non_empty(args.target_s3_endpoint.as_deref()).context(
                    "--target-s3-endpoint (VISIBOOKS_S3_ENDPOINT) is required when --target-storage-backend=s3",
                )?;
                let bucket = non_empty(args.target_s3_bucket.as_deref())
                    .context("--target-s3-bucket (VISIBOOKS_S3_BUCKET) is required when --target-storage-backend=s3")?;
                let access_key_id = require_env(&read_env, ENV_TARGET_S3_ACCESS_KEY_ID, "Target S3 access key ID")?;
                let secret_access_key = require_env(
                    &read_env,
                    ENV_TARGET_S3_SECRET_ACCESS_KEY,
                    "Target S3 secret access key",
                )?;
                let client = S3BlobClient::new(S3ClientConfig {
                    endpoint,
                    bucket,
                    region: args.target_s3_region.clone(),
                    access_key_id,
                    secret_access_key,
                    path_style: args.target_s3_path_style,
                })
                .context("configure target VisiBooks S3 store")?;
                let summary = format!("s3(bucket={}, region={})", client.bucket_name(), client.region());
                (Arc::new(client), summary)
            }
            other => bail!("unsupported --target-storage-backend {other:?}; expected 'local' or 's3'"),
        };

    let summary = format!(
        "source=s3(bucket={}, region={}){archive_summary} -> target={target_summary}",
        primary.bucket_name(),
        primary.region()
    );
    let mut copier = VerifiedBlobCopier::new(Arc::new(primary), target);
    if let Some(arch) = archive {
        copier = copier.with_archive(arch);
    }
    Ok(Some((Arc::new(copier), summary)))
}

fn build_hosted_target(
    args: &HostedImportArgs,
    read_env: impl Fn(&str) -> Result<String, std::env::VarError>,
) -> anyhow::Result<Option<HostedImportTarget>> {
    let org_id = args.organisation_id;
    let runner_subject = non_empty(args.runner_subject.as_deref());
    let auth_issuer = non_empty(args.auth_issuer.as_deref());
    let orgs_url = non_empty(args.organisations_url.as_deref());
    let client_id = non_empty(args.auth_client_id.as_deref());

    if org_id.is_none()
        && runner_subject.is_none()
        && auth_issuer.is_none()
        && orgs_url.is_none()
        && client_id.is_none()
    {
        return Ok(None);
    }

    let organisation_id =
        org_id.context("--organisation-id (VISIBOOKS_ORGANISATION_ID) is required for hosted imports")?;
    let runner_subject =
        runner_subject.context("--runner-subject (VISIBOOKS_IMPORT_RUNNER_SUBJECT) is required for hosted imports")?;
    let suite_issuer = auth_issuer.context("--auth-issuer (VISIBOOKS_AUTH_ISSUER) is required for hosted imports")?;
    let client_id = client_id.context("--auth-client-id (VISIBOOKS_AUTH_CLIENT_ID) is required for hosted imports")?;
    let organisations_url = orgs_url.unwrap_or_else(|| suite_issuer.clone());

    let secret_env_name = read_env(ENV_AUTH_CLIENT_SECRET_ENV)
        .ok()
        .and_then(|v| non_empty(Some(&v)))
        .unwrap_or_else(|| DEFAULT_AUTH_CLIENT_SECRET_ENV.to_owned());
    let client_secret = require_env(&read_env, &secret_env_name, "Suite organisations client secret")?;

    Ok(Some(HostedImportTarget {
        organisation_id,
        runner_subject,
        suite_issuer,
        organisations_url,
        client_id,
        client_secret,
    }))
}

async fn run(action: ResolvedAction) -> anyhow::Result<ExitCode> {
    match action {
        ResolvedAction::Import(args) => {
            let hosted_target = build_hosted_target(&args.hosted, |name| std::env::var(name))?;
            let copier = match build_blob_copier(&args.blobs, |name| std::env::var(name))? {
                Some((copier, summary)) => {
                    tracing::info!(blobs = %summary, "blob copying configured");
                    Some(copier)
                }
                None => None,
            };
            let opts = ImportOptions {
                rails_url: args.rails_url,
                target_url: args.target_url,
                rails_company_id: args.rails_company,
                dry_run: args.dry_run,
                rails_schema: args.rails_schema,
                issuer: args.issuer,
                now: Utc::now(),
            };
            let importers = default_importers_with_copier(copier);
            let report = match hosted_target {
                Some(ref hosted) => run_hosted_import_with_importers(&opts, hosted, importers).await?,
                None => run_import_with_importers(&opts, importers).await?,
            };
            println!("{}", serde_json::to_string_pretty(&report)?);
            Ok(ExitCode::SUCCESS)
        }
        ResolvedAction::Verify(args) => {
            let opts = VerifyOptions {
                rails_url: args.rails_url,
                target_url: args.target_url,
                rails_company_id: args.rails_company,
                rails_schema: args.rails_schema,
                now: Utc::now(),
            };
            let report = run_verify(&opts).await?;
            let (json_path, text_path) = write_verify_outputs(&report, &args.output, args.summary_output.as_deref())?;
            print!("{}", report.to_text_summary());
            println!();
            println!("JSON report written to:  {}", json_path.display());
            println!("Text summary written to: {}", text_path.display());
            if report.passed {
                Ok(ExitCode::SUCCESS)
            } else {
                Ok(ExitCode::FAILURE)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_legacy_top_level_import_flags() {
        let cli = Cli::try_parse_from([
            "visibooks-import-rails",
            "--rails-url",
            "postgres://rails@localhost/rails",
            "--target-url",
            "postgres://visibooks@localhost/visibooks",
            "--rails-company",
            "42",
            "--dry-run",
        ])
        .unwrap();
        let ResolvedAction::Import(args) = cli.resolve().unwrap() else {
            panic!("expected Import action");
        };
        assert_eq!(args.rails_url, "postgres://rails@localhost/rails");
        assert_eq!(args.target_url, "postgres://visibooks@localhost/visibooks");
        assert_eq!(args.rails_company, 42);
        assert!(args.dry_run);
        assert_eq!(args.rails_schema, None);
        assert_eq!(args.issuer, DEFAULT_ISSUER);
    }

    #[test]
    fn parses_import_subcommand() {
        let cli = Cli::try_parse_from([
            "visibooks-import-rails",
            "import",
            "--rails-url",
            "postgres://rails@localhost/rails",
            "--target-url",
            "postgres://visibooks@localhost/visibooks",
            "--rails-company",
            "7",
        ])
        .unwrap();
        let ResolvedAction::Import(args) = cli.resolve().unwrap() else {
            panic!("expected Import action");
        };
        assert_eq!(args.rails_company, 7);
        assert!(!args.dry_run);
    }

    #[test]
    fn parses_verify_import_subcommand() {
        let cli = Cli::try_parse_from([
            "visibooks-import-rails",
            "verify-import",
            "--rails-url",
            "postgres://rails@localhost/rails",
            "--target-url",
            "postgres://visibooks@localhost/visibooks",
            "--rails-company",
            "42",
            "--rails-schema",
            "rails",
            "--out",
            "/tmp/cutover/company-42.json",
        ])
        .unwrap();
        let ResolvedAction::Verify(args) = cli.resolve().unwrap() else {
            panic!("expected Verify action");
        };
        assert_eq!(args.rails_url, "postgres://rails@localhost/rails");
        assert_eq!(args.target_url, "postgres://visibooks@localhost/visibooks");
        assert_eq!(args.rails_company, 42);
        assert_eq!(args.rails_schema.as_deref(), Some("rails"));
        assert_eq!(args.output, PathBuf::from("/tmp/cutover/company-42.json"));
        assert_eq!(args.summary_output, None);
    }

    #[test]
    fn cli_never_exposes_flags_for_s3_credentials() {
        let cmd = Cli::command();
        let mut all_longs: Vec<String> = cmd
            .get_arguments()
            .filter_map(|a| a.get_long().map(str::to_owned))
            .collect();
        if let Some(import_cmd) = cmd.find_subcommand("import") {
            all_longs.extend(
                import_cmd
                    .get_arguments()
                    .filter_map(|a| a.get_long().map(str::to_owned)),
            );
        }
        assert!(
            all_longs.iter().any(|l| l == "source-s3-bucket"),
            "expected --source-s3-bucket flag"
        );
        for flag in &all_longs {
            assert!(
                !flag.contains("secret") && !flag.contains("access-key"),
                "CLI must never accept credentials as flags (found --{flag})"
            );
        }
    }

    #[test]
    fn parses_blob_copy_flags_on_import_subcommand() {
        let cli = Cli::try_parse_from([
            "visibooks-import-rails",
            "import",
            "--rails-url",
            "postgres://rails@localhost/rails",
            "--target-url",
            "postgres://visibooks@localhost/visibooks",
            "--rails-company",
            "42",
            "--source-s3-endpoint",
            "https://acct.r2.cloudflarestorage.com",
            "--source-s3-bucket",
            "rails-hot",
            "--source-s3-region",
            "auto",
            "--source-s3-path-style",
            "true",
            "--source-archive-s3-endpoint",
            "https://s3.us-west-004.backblazeb2.com",
            "--source-archive-s3-bucket",
            "rails-cold",
            "--source-archive-s3-region",
            "us-west-004",
            "--target-storage-backend",
            "s3",
            "--target-s3-endpoint",
            "https://target.r2.cloudflarestorage.com",
            "--target-s3-bucket",
            "visibooks-prod",
            "--target-s3-path-style",
            "false",
        ])
        .unwrap();
        let ResolvedAction::Import(args) = cli.resolve().unwrap() else {
            panic!("expected Import action");
        };
        assert_eq!(
            args.blobs.source_s3_endpoint.as_deref(),
            Some("https://acct.r2.cloudflarestorage.com")
        );
        assert_eq!(args.blobs.source_s3_bucket.as_deref(), Some("rails-hot"));
        assert_eq!(args.blobs.source_s3_region, "auto");
        assert!(args.blobs.source_s3_path_style);
        assert_eq!(
            args.blobs.source_archive_s3_endpoint.as_deref(),
            Some("https://s3.us-west-004.backblazeb2.com")
        );
        assert_eq!(args.blobs.source_archive_s3_bucket.as_deref(), Some("rails-cold"));
        assert_eq!(args.blobs.source_archive_s3_region, "us-west-004");
        assert_eq!(args.blobs.target_storage_backend, "s3");
        assert_eq!(
            args.blobs.target_s3_endpoint.as_deref(),
            Some("https://target.r2.cloudflarestorage.com")
        );
        assert_eq!(args.blobs.target_s3_bucket.as_deref(), Some("visibooks-prod"));
        assert!(!args.blobs.target_s3_path_style);
    }

    fn base_blob_args() -> BlobCopyArgs {
        BlobCopyArgs {
            source_s3_endpoint: None,
            source_s3_bucket: None,
            source_s3_region: "auto".into(),
            source_s3_path_style: true,
            source_archive_s3_endpoint: None,
            source_archive_s3_bucket: None,
            source_archive_s3_region: "auto".into(),
            source_archive_s3_path_style: true,
            target_storage_backend: "local".into(),
            target_storage_dir: "./data/blobs".into(),
            target_s3_endpoint: None,
            target_s3_bucket: None,
            target_s3_region: "auto".into(),
            target_s3_path_style: true,
        }
    }

    #[test]
    fn build_blob_copier_validates_config_reads_env_only_and_never_logs_secrets() {
        // Unconfigured -> None.
        assert!(
            build_blob_copier(&base_blob_args(), |_| Err(std::env::VarError::NotPresent))
                .unwrap()
                .is_none()
        );

        // Archive without primary -> error.
        let mut arch_only = base_blob_args();
        arch_only.source_archive_s3_bucket = Some("cold".into());
        assert!(build_blob_copier(&arch_only, |_| Ok("x".into())).is_err());

        // Missing primary secret env var -> clear error naming the env var.
        let mut r2_local = base_blob_args();
        r2_local.source_s3_endpoint = Some("https://acct.r2.cloudflarestorage.com".into());
        r2_local.source_s3_bucket = Some("rails-hot".into());
        let err = build_blob_copier(&r2_local, |name| match name {
            ENV_RAILS_S3_ACCESS_KEY_ID => Ok("key-id".into()),
            _ => Err(std::env::VarError::NotPresent),
        })
        .err()
        .expect("missing secret must fail");
        assert!(err.to_string().contains(ENV_RAILS_S3_SECRET_ACCESS_KEY));

        // Primary R2 -> local target succeeds without leaking credentials in summary.
        let secret_vals = [
            "r2-access-key-secret-value",
            "r2-secret-key-never-log",
            "b2-access-key-secret-value",
            "b2-secret-key-never-log",
            "target-access-key-secret-value",
            "target-secret-key-never-log",
        ];
        let (_, summary) = build_blob_copier(&r2_local, |name| match name {
            ENV_RAILS_S3_ACCESS_KEY_ID => Ok(secret_vals[0].into()),
            ENV_RAILS_S3_SECRET_ACCESS_KEY => Ok(secret_vals[1].into()),
            _ => Err(std::env::VarError::NotPresent),
        })
        .unwrap()
        .expect("configured");
        assert_eq!(
            summary,
            "source=s3(bucket=rails-hot, region=auto) -> target=local(./data/blobs)"
        );
        for s in secret_vals {
            assert!(!summary.contains(s));
        }

        // Primary R2 + archive B2 -> target S3 succeeds without leaking credentials.
        let mut full = r2_local;
        full.source_archive_s3_endpoint = Some("https://s3.us-west-004.backblazeb2.com".into());
        full.source_archive_s3_bucket = Some("rails-cold".into());
        full.source_archive_s3_region = "us-west-004".into();
        full.target_storage_backend = "s3".into();
        full.target_s3_endpoint = Some("https://target.r2.cloudflarestorage.com".into());
        full.target_s3_bucket = Some("visibooks-blobs".into());
        let (_, full_summary) = build_blob_copier(&full, |name| match name {
            ENV_RAILS_S3_ACCESS_KEY_ID => Ok(secret_vals[0].into()),
            ENV_RAILS_S3_SECRET_ACCESS_KEY => Ok(secret_vals[1].into()),
            ENV_RAILS_ARCHIVE_S3_ACCESS_KEY_ID => Ok(secret_vals[2].into()),
            ENV_RAILS_ARCHIVE_S3_SECRET_ACCESS_KEY => Ok(secret_vals[3].into()),
            ENV_TARGET_S3_ACCESS_KEY_ID => Ok(secret_vals[4].into()),
            ENV_TARGET_S3_SECRET_ACCESS_KEY => Ok(secret_vals[5].into()),
            _ => Err(std::env::VarError::NotPresent),
        })
        .unwrap()
        .expect("configured");
        assert_eq!(
            full_summary,
            "source=s3(bucket=rails-hot, region=auto), archive=s3(bucket=rails-cold, region=us-west-004) -> target=s3(bucket=visibooks-blobs, region=auto)"
        );
        for s in secret_vals {
            assert!(!full_summary.contains(s));
        }
    }

    #[test]
    fn hosted_import_config_requires_organisation_id_runner_and_secret_env() {
        // Unconfigured -> self-hosted (None).
        assert!(
            build_hosted_target(&HostedImportArgs::default(), |_| Err(std::env::VarError::NotPresent))
                .unwrap()
                .is_none()
        );

        // Hosted issuer set without --organisation-id -> refused.
        let missing_org = HostedImportArgs {
            auth_issuer: Some("https://accounts.example".into()),
            runner_subject: Some("sub-runner".into()),
            auth_client_id: Some("cid-1".into()),
            ..HostedImportArgs::default()
        };
        let err = build_hosted_target(&missing_org, |_| Ok("sec".into())).unwrap_err();
        assert!(err.to_string().contains("--organisation-id"), "{err}");

        // Missing runner subject -> refused.
        let missing_runner = HostedImportArgs {
            organisation_id: Some(Uuid::new_v4()),
            auth_issuer: Some("https://accounts.example".into()),
            auth_client_id: Some("cid-1".into()),
            ..HostedImportArgs::default()
        };
        let err = build_hosted_target(&missing_runner, |_| Ok("sec".into())).unwrap_err();
        assert!(err.to_string().contains("--runner-subject"), "{err}");

        // Secret read via VISIBOOKS_AUTH_CLIENT_SECRET_ENV indirection and never leaked in Debug.
        let org_id = Uuid::new_v4();
        let ok_args = HostedImportArgs {
            organisation_id: Some(org_id),
            runner_subject: Some("sub-runner".into()),
            auth_issuer: Some("https://accounts.example".into()),
            organisations_url: None,
            auth_client_id: Some("cid-1".into()),
        };
        let secret = "never-leak-hosted-import-secret";
        let target = build_hosted_target(&ok_args, |name| match name {
            ENV_AUTH_CLIENT_SECRET_ENV => Ok("CUSTOM_SUITE_SECRET".into()),
            "CUSTOM_SUITE_SECRET" => Ok(secret.into()),
            _ => Err(std::env::VarError::NotPresent),
        })
        .unwrap()
        .expect("hosted target");
        assert_eq!(target.organisation_id, org_id);
        assert_eq!(target.organisations_url, "https://accounts.example");
        assert!(!format!("{target:?}").contains(secret));
    }
}
