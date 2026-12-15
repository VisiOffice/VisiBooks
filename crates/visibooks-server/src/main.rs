use clap::Parser;
use tracing_subscriber::EnvFilter;
use visibooks_server::{AppState, confirm::ConfirmKey, router};
use visibooks_store::Store;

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
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .init();
    let args = Args::parse();
    let store = Store::connect(&args.database_url).await?;
    let confirm = match args.confirm_key {
        Some(hex_key) => ConfirmKey::new(&hex::decode(hex_key)?),
        None => ConfirmKey::random(),
    };
    let mut state = AppState::new(store, confirm);
    state.dev_auth = args.dev_auth;
    if state.dev_auth {
        tracing::warn!("dev auth is on: X-Dev-Person is accepted as sign-in");
    }
    let listener = tokio::net::TcpListener::bind(&args.bind).await?;
    tracing::info!(bind = %args.bind, "listening");
    axum::serve(listener, router(state))
        .with_graceful_shutdown(async {
            tokio::signal::ctrl_c().await.ok();
        })
        .await?;
    Ok(())
}
