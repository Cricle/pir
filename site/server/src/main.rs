//! `pir-site`: a small axum server that hosts the Vue single-page site and
//! renders `docs/*.md` on request.
//!
//! The site is "not static" in one specific way: the documentation pages are
//! read and rendered from the repository's own `docs/` directory at request
//! time, so editing a doc is visible on the next browser refresh and never
//! requires rebuilding the frontend.

mod api;
mod markdown;
mod nav;
mod state;
mod static_files;
mod stats;

use std::path::PathBuf;

use axum::Router;
use clap::Parser;
use tower_http::compression::CompressionLayer;
use tower_http::trace::TraceLayer;
use tracing_subscriber::EnvFilter;

use crate::state::{AppState, Config};

#[derive(Debug, Parser)]
#[command(
    name = "pir-site",
    about = "Serve the pir website: the built Vue SPA plus docs rendered on request",
    version
)]
struct Args {
    /// Address to bind. The default listens on every interface so the site can
    /// be opened from another device on the same LAN; pass
    /// `--addr 127.0.0.1:8787` to keep it local-only.
    #[arg(long, default_value = "0.0.0.0:8787")]
    addr: String,

    /// Directory holding the built SPA (`vite build` output).
    #[arg(long, default_value = "site/web/dist")]
    web: PathBuf,

    /// Directory holding the markdown docs.
    #[arg(long, default_value = "docs")]
    docs: PathBuf,

    /// Repository URL used for links that leave `docs/`.
    #[arg(long, default_value = "https://github.com/Cricle/pir")]
    repo: String,
}

/// The workspace version is the single source of truth; the crate inherits it
/// from `[workspace.package]` via `version.workspace = true`.
fn version() -> String {
    env!("CARGO_PKG_VERSION").to_owned()
}

/// The wire protocol version, read from the crate the protocol code lives in so
/// the site cannot advertise a number the binary does not implement.
fn protocol_version() -> i64 {
    pir_protocol::schemas::PROTOCOL_VERSION
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let args = Args::parse();
    for (label, path) in [("web", &args.web), ("docs", &args.docs)] {
        if !path.is_dir() {
            anyhow::bail!(
                "--{label} {} is not a directory (run it from the repository root)",
                path.display()
            );
        }
    }
    if !args.web.join("index.html").is_file() {
        tracing::warn!(
            "{} has no index.html yet; build the frontend with `npm run build` in site/web",
            args.web.display()
        );
    }

    let state = AppState::new(Config {
        web_dir: args.web.clone(),
        docs_dir: args.docs.clone(),
        repo_url: args.repo,
        version: version(),
        protocol_version: protocol_version(),
        catalog: stats::catalog_stats(),
    });

    let app = Router::new()
        .merge(api::router())
        .fallback(static_files::serve)
        .layer(CompressionLayer::new())
        .layer(TraceLayer::new_for_http())
        .with_state(state);

    let listener = tokio::net::TcpListener::bind(&args.addr).await?;
    let port = listener.local_addr()?.port();
    tracing::info!(
        "pir-site {} listening on {} (web: {}, docs: {})",
        version(),
        listener.local_addr()?,
        args.web.display(),
        args.docs.display()
    );
    // A 0.0.0.0 bind is only useful if the operator knows which URL to open on
    // another device, so print the LAN candidates instead of just the wildcard.
    tracing::info!("local:  http://127.0.0.1:{port}");
    for address in lan_addresses() {
        tracing::info!("LAN:    http://{address}:{port}");
    }
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await?;
    Ok(())
}

/// Best-effort list of this host's non-loopback IPv4 addresses.
///
/// No extra dependency: UDP `connect` on a public address only fills in the
/// kernel's chosen route, it sends no packet, so reading `local_addr` back is
/// the cheapest way to learn the primary LAN address.
fn lan_addresses() -> Vec<std::net::IpAddr> {
    let mut addresses = Vec::new();
    if let Ok(socket) = std::net::UdpSocket::bind("0.0.0.0:0") {
        for probe in ["192.0.2.1:9", "198.51.100.1:9"] {
            if socket.connect(probe).is_ok() {
                if let Ok(local) = socket.local_addr() {
                    let ip = local.ip();
                    if !ip.is_loopback() && !ip.is_unspecified() && !addresses.contains(&ip) {
                        addresses.push(ip);
                    }
                }
            }
        }
    }
    addresses
}

async fn shutdown_signal() {
    let _ = tokio::signal::ctrl_c().await;
}
