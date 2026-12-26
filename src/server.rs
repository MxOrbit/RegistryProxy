use std::process::ExitCode;

use crate::{
    AppState, Config,
    config::{AuthMode, Mode},
    router,
};
use tokio::net::TcpListener;
use tracing::{error, info, warn};

pub async fn serve(config: Config) -> ExitCode {
    let port = config.port;
    let mode = config.mode;
    let auth = config.auth.as_str();
    if matches!(config.auth, AuthMode::NoAuth) && config.has_upstream_auth() {
        warn!(
            "AUTH_MODE=noauth allows unauthenticated clients to pull with configured upstream credentials"
        );
    }
    let upstream = config.upstream.clone();
    let cache_dir = config.cache.as_ref().map(|cache| cache.dir.clone());

    let state = match AppState::new(config) {
        Ok(state) => state,
        Err(err) => {
            error!("{err}");
            return ExitCode::FAILURE;
        }
    };

    let listener = match TcpListener::bind(("0.0.0.0", port)).await {
        Ok(listener) => listener,
        Err(err) => {
            error!("failed to listen on port {port}: {err}");
            return ExitCode::FAILURE;
        }
    };

    if let Some(cache) = &state.cache
        && let Some(ha) = cache.ha()
    {
        let port = state
            .config
            .cache
            .as_ref()
            .unwrap()
            .ha
            .as_ref()
            .unwrap()
            .internal_port;
        let internal = match TcpListener::bind(("0.0.0.0", port)).await {
            Ok(listener) => listener,
            Err(error) => {
                error!(%error,port,"failed to bind internal listener");
                return ExitCode::FAILURE;
            }
        };
        let app = crate::internal::router(cache.clone());
        tokio::spawn(async move {
            if let Err(error) = axum::serve(internal, app).await {
                error!(%error,"internal service failed");
            }
        });
        ha.warm().await;
    }
    info!("Registry Proxy listening on port {port}");
    info!("Mode: {}", mode.as_str());
    info!("Auth: {auth}");
    match mode {
        Mode::Single => info!("Upstream: {upstream}"),
        Mode::Route => info!("Route mode: routing by subdomain prefix"),
    }
    if let Some(dir) = cache_dir {
        info!("Cache: {}", dir.display());
    }

    if let Err(err) = axum::serve(listener, router(state))
        .with_graceful_shutdown(shutdown_signal())
        .await
    {
        error!("server error: {err}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

async fn shutdown_signal() {
    let ctrl_c = async {
        if tokio::signal::ctrl_c().await.is_err() {
            std::future::pending::<()>().await;
        }
    };

    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
    info!("shutting down");
}
