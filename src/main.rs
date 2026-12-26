mod config;
mod daemon;
mod http;
mod login;

use std::fs;
use std::os::unix::fs::PermissionsExt;

use clap::Parser;
use tokio::net::{TcpListener, UnixListener};
use tracing::{error, info};

use crate::config::{BindTarget, Cli, Config};
use crate::http::{AppState, build_router};

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_target(false)
        .compact()
        .init();

    let cfg = Config::from_cli(Cli::parse());
    let state = AppState::new(cfg.clone());
    let app = build_router(state.clone());

    let result = match &cfg.bind {
        BindTarget::Tcp(addr) => match TcpListener::bind(addr).await {
            Ok(listener) => {
                info!("[agy-switch] Listening on http://{addr}");
                axum::serve(listener, app)
                    .with_graceful_shutdown(shutdown_signal())
                    .await
            }
            Err(err) => {
                error!("[agy-switch] Failed to bind {addr}: {err}");
                std::process::exit(1);
            }
        },
        BindTarget::Unix { path, mode } => {
            if let Some(parent) = path.parent()
                && !parent.as_os_str().is_empty()
                && let Err(err) = fs::create_dir_all(parent)
            {
                error!(
                    "[agy-switch] Failed to create socket directory {}: {err}",
                    parent.display()
                );
                std::process::exit(1);
            }
            if path.exists() {
                let _ = fs::remove_file(path);
            }

            let listener = match UnixListener::bind(path) {
                Ok(l) => l,
                Err(err) => {
                    error!("[agy-switch] Failed to bind unix:{}: {err}", path.display());
                    std::process::exit(1);
                }
            };

            if let Err(err) = fs::set_permissions(path, fs::Permissions::from_mode(*mode)) {
                error!(
                    "[agy-switch] Failed to chmod {:o} on {}: {err}",
                    mode,
                    path.display()
                );
                let _ = fs::remove_file(path);
                std::process::exit(1);
            }

            info!("[agy-switch] Listening on unix:{}", path.display());
            let serve_res = axum::serve(listener, app)
                .with_graceful_shutdown(shutdown_signal())
                .await;

            if path.exists() {
                let _ = fs::remove_file(path);
            }
            serve_res
        }
    };

    state.login.close_active();

    if let Err(err) = result {
        error!("[agy-switch] Server error: {err}");
        std::process::exit(1);
    }
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sig.recv().await;
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
    info!("[agy-switch] Shutting down...");
}
