use std::path::PathBuf;
use std::process::ExitCode;

use chrono::Utc;
use clap::{Args, CommandFactory, Parser, Subcommand};
use tracing_subscriber::EnvFilter;
use visibooks_import_rails::{
    DEFAULT_ISSUER, ImportOptions, VerifyOptions, run_import, run_verify, write_verify_outputs,
};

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
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Import one company from a read-only Rails Postgres database into VisiBooks.
    Import(ImportArgs),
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
    Import(ImportArgs),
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
                Ok(ResolvedAction::Import(ImportArgs {
                    rails_url,
                    target_url,
                    rails_company,
                    dry_run: self.dry_run,
                    rails_schema: self.rails_schema,
                    issuer: self.issuer,
                }))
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

async fn run(action: ResolvedAction) -> anyhow::Result<ExitCode> {
    match action {
        ResolvedAction::Import(args) => {
            let opts = ImportOptions {
                rails_url: args.rails_url,
                target_url: args.target_url,
                rails_company_id: args.rails_company,
                dry_run: args.dry_run,
                rails_schema: args.rails_schema,
                issuer: args.issuer,
                now: Utc::now(),
            };
            let report = run_import(&opts).await?;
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
}
