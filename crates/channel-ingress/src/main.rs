#![forbid(unsafe_code)]
//! `channel-ingress` binary: the shared public channel webhook ingress (`channels.nonagentic.ai`).
//!
//! Env contract: `crates/channel-ingress/src/config.rs` (and `docs/channel-ingress.md`). A malformed or missing
//! required variable stops the process at boot, naming it. `INGRESS_ROUTES_FILE` is required; its re-read runs on
//! `INGRESS_ROUTES_RELOAD_S` (default 10 s, `0` disables) and a failed re-read keeps the last good table.
use std::future::IntoFuture;
use std::sync::Arc;

use anyhow::{Context, Result};
use channel_ingress::config::{Config, LogFormat};
use channel_ingress::routes::{FileRouteRegistry, RouteRegistry};
use channel_ingress::{AppState, router};
use tokio::sync::watch;

#[tokio::main]
async fn main() -> Result<()> {
    let cfg = Config::from_env()?;
    init_tracing(cfg.log_format);
    let registry = Arc::new(FileRouteRegistry::load(&cfg.routes_file)?);
    let routes_count = registry.count();
    if let Some(every) = cfg.routes_reload {
        let _reload = FileRouteRegistry::spawn_reload(registry.clone(), every);
    }
    let st = AppState::new(registry, &cfg)?;
    let app = router(st);
    let listener = tokio::net::TcpListener::bind(&cfg.bind)
        .await
        .with_context(|| format!("binding {}", cfg.bind))?;
    tracing::info!(bind = %cfg.bind, routes = routes_count, "channel-ingress listening");
    let (stop_tx, stop_rx) = watch::channel(false);
    tokio::spawn(async move {
        shutdown().await;
        let _ = stop_tx.send(true);
    });
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .with_graceful_shutdown(stopped(stop_rx))
    .into_future()
    .await?;
    Ok(())
}

fn init_tracing(format: LogFormat) {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    match format {
        LogFormat::Json => {
            let _ = tracing_subscriber::fmt()
                .json()
                .with_env_filter(filter)
                .try_init();
        }
        LogFormat::Pretty => {
            let _ = tracing_subscriber::fmt().with_env_filter(filter).try_init();
        }
    }
}

async fn stopped(mut rx: watch::Receiver<bool>) {
    let _ = rx.wait_for(|stop| *stop).await;
}

async fn shutdown() {
    let interrupt = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    let terminate = async {
        if let Ok(mut signal) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            signal.recv().await;
        } else {
            std::future::pending::<()>().await;
        }
    };
    tokio::select! { _ = interrupt => {}, _ = terminate => {} }
}
