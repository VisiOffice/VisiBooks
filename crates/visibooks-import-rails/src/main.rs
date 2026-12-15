use chrono::Utc;
use clap::Parser;
use tracing_subscriber::EnvFilter;
use visibooks_import_rails::{DEFAULT_ISSUER, ImportOptions, run_import};

#[derive(Debug, Parser)]
#[command(
    name = "visibooks-import-rails",
    about = "Import one company from a read-only Rails Postgres database into VisiBooks"
)]
struct Args {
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

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "warn".into()))
        .init();

    let args = Args::parse();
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
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_required_and_optional_flags() {
        let args = Args::try_parse_from([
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
        assert_eq!(args.rails_url, "postgres://rails@localhost/rails");
        assert_eq!(args.target_url, "postgres://visibooks@localhost/visibooks");
        assert_eq!(args.rails_company, 42);
        assert!(args.dry_run);
        assert_eq!(args.rails_schema, None);
        assert_eq!(args.issuer, DEFAULT_ISSUER);
    }
}
