mod db;
mod fast;
mod pro;
mod routes;
mod routing;
mod state;
mod translate;

use anyhow::Result;
use clap::Parser;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Parser, Debug)]
#[command(name = "r9", version, about = "r9 — 9router in Rust (ringan)")]
struct Args {
    #[arg(long, env = "HOST", default_value = "0.0.0.0")]
    host: String,
    #[arg(long, env = "PORT", default_value_t = 20128)]
    port: u16,
    #[arg(long, env = "DATA_DIR")]
    data_dir: Option<PathBuf>,
    #[arg(long, env = "R9_LOG", default_value = "info")]
    log_level: String,
}

fn default_data_dir() -> PathBuf {
    if let Ok(d) = std::env::var("DATA_DIR") {
        if !d.is_empty() {
            return PathBuf::from(d);
        }
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
    PathBuf::from(home).join(".9router")
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    let filter = tracing_subscriber::EnvFilter::try_new(&args.log_level)
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    tracing_subscriber::fmt().with_env_filter(filter).init();

    let data_dir = args.data_dir.clone().unwrap_or_else(default_data_dir);
    let db = db::Db::open(&data_dir)?;
    let state = Arc::new(state::AppState::new(
        db,
        data_dir.clone(),
        args.host.clone(),
        args.port,
    ));
    let app = routes::router(state);
    let addr: SocketAddr = format!("{}:{}", args.host, args.port).parse()?;
    let listener = tokio::net::TcpListener::bind(addr).await?;
    tracing::info!(
        "r9 v{} listening on http://{} (data: {})",
        env!("CARGO_PKG_VERSION"),
        addr,
        data_dir.display()
    );
    axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>()).await?;
    Ok(())
}
