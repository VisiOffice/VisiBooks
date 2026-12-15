use std::sync::Arc;

use anyhow::{Context, bail};
use clap::Parser;
use tracing_subscriber::EnvFilter;
use visibooks_server::auth::{self, SuiteAuthConfig};
use visibooks_server::entitlement::SuiteEntitlement;
use visibooks_server::{AppState, confirm::ConfirmKey, router};
use visibooks_store::Store;

const DEFAULT_CLIENT_SECRET_ENV: &str = "VISIBOOKS_AUTH_CLIENT_SECRET";

#[derive(Parser)]
#[command(name = "visibooks", about = "VisiBooks server")]
struct Args {
    #[arg(long, env = "DATABASE_URL")]
    database_url: String,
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

    /// Suite entitlement HTTP endpoint URL. When unset, self-hosted "always yes"
    /// entitlement is used.
    #[arg(long, env = "VISIBOOKS_ENTITLEMENT_URL")]
    entitlement_url: Option<String>,
    /// Optional name of the environment variable holding a Bearer token sent
    /// to `--entitlement-url`.
    #[arg(long, env = "VISIBOOKS_ENTITLEMENT_TOKEN_ENV")]
    entitlement_token_env: Option<String>,

    /// Domain used for receipt inbox addresses (`receipts+<token>@<domain>`).
    #[arg(
        long,
        env = "VISIBOOKS_INBOX_DOMAIN",
        default_value = visibooks_domain::settings::DEFAULT_INBOX_DOMAIN
    )]
    inbox_domain: String,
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
    Ok(Some(SuiteAuthConfig {
        issuer,
        client_id,
        client_secret,
        public_origin,
        production,
        suite_sign_out: args.auth_suite_sign_out,
    }))
}

fn parse_entitlement(
    args: &Args,
    read_env: impl Fn(&str) -> Result<String, std::env::VarError>,
) -> anyhow::Result<Option<SuiteEntitlement>> {
    let url = non_empty(args.entitlement_url.as_deref());
    let token_env = non_empty(args.entitlement_token_env.as_deref());

    let Some(url) = url else {
        if token_env.is_some() {
            bail!("--entitlement-token-env requires --entitlement-url");
        }
        return Ok(None);
    };

    let mut client = SuiteEntitlement::new(url)?;
    if let Some(env_name) = token_env {
        let token =
            read_env(&env_name).with_context(|| format!("entitlement token env var {env_name:?} is not set"))?;
        if token.is_empty() {
            bail!("entitlement token env var {env_name:?} must not be empty");
        }
        client = client.with_bearer_token(token);
    }
    Ok(Some(client))
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .init();
    let args = Args::parse();
    let suite_cfg = parse_suite_auth_config(&args, |name| std::env::var(name))?;
    if args.dev_auth && suite_cfg.as_ref().is_some_and(|c| c.production) {
        bail!("refusing to start with --dev-auth enabled in production (HTTPS) mode");
    }
    let suite_entitlement = parse_entitlement(&args, |name| std::env::var(name))?;

    let store = Store::connect(&args.database_url).await?;
    let confirm = match args.confirm_key {
        Some(hex_key) => ConfirmKey::new(&hex::decode(hex_key)?),
        None => ConfirmKey::random(),
    };
    let mut state = AppState::new(store.clone(), confirm);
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
        let auth = auth::init_suite_auth(cfg, store, state.clock.clone()).await?;
        state.webauth = Some(auth);
    } else {
        tracing::info!("suite browser sign-in is not configured");
    }
    if let Some(ent) = suite_entitlement {
        tracing::info!(url = %ent.url(), "suite entitlement provider enabled");
        state.entitlement = Arc::new(ent);
    }

    let auth_for_shutdown = state.webauth.clone();
    let listener = tokio::net::TcpListener::bind(&args.bind).await?;
    tracing::info!(bind = %args.bind, "listening");
    axum::serve(listener, router(state))
        .with_graceful_shutdown(async {
            tokio::signal::ctrl_c().await.ok();
        })
        .await?;
    if let Some(auth) = auth_for_shutdown {
        auth.close().await;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_args() -> Args {
        Args {
            database_url: "postgres://localhost/test".into(),
            bind: "127.0.0.1:8090".into(),
            confirm_key: None,
            dev_auth: false,
            auth_issuer: None,
            auth_client_id: None,
            auth_client_secret_env: None,
            auth_public_origin: None,
            auth_production: false,
            auth_suite_sign_out: false,
            entitlement_url: None,
            entitlement_token_env: None,
            inbox_domain: visibooks_domain::settings::DEFAULT_INBOX_DOMAIN.into(),
        }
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
    fn entitlement_config_handles_default_and_named_token_env() {
        assert!(
            parse_entitlement(&base_args(), |_| Err(std::env::VarError::NotPresent))
                .unwrap()
                .is_none()
        );

        let mut bad = base_args();
        bad.entitlement_token_env = Some("TOK".into());
        assert!(parse_entitlement(&bad, |_| Ok("val".into())).is_err());

        let mut ok = base_args();
        ok.entitlement_url = Some("http://127.0.0.1:9999/check".into());
        ok.entitlement_token_env = Some("SUITE_ENT_TOK".into());
        let ent = parse_entitlement(&ok, |name| match name {
            "SUITE_ENT_TOK" => Ok("tok-123".into()),
            _ => Err(std::env::VarError::NotPresent),
        })
        .unwrap()
        .expect("configured");
        assert_eq!(ent.url(), "http://127.0.0.1:9999/check");
    }
}
