use std::{process::ExitCode, time::Duration};

use crate::{
    AppState, Config,
    config::{AuthMode, Mode},
    router,
};
use tokio::{net::TcpListener, task::JoinSet, time::timeout};
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};

pub async fn serve(config: Config) -> ExitCode {
    serve_with_client_options(config, |builder| builder).await
}

pub async fn serve_with_client_options(
    config: Config,
    customize: impl Fn(reqwest::ClientBuilder) -> reqwest::ClientBuilder,
) -> ExitCode {
    let port = config.port;
    let mode = config.mode;
    let auth = config.auth.as_str();
    if matches!(config.auth, AuthMode::NoAuth) && config.has_upstream_auth() {
        warn!(
            "AUTH_MODE=noauth allows unauthenticated clients to pull with configured upstream credentials"
        );
    }
    let upstream = config.upstream.clone();
    if let Some(bridge) = &config.bridge {
        for (index, group) in bridge.groups.iter().enumerate() {
            for endpoint in &group.endpoints {
                info!(
                    group = index,
                    endpoint = endpoint.address,
                    authenticated = endpoint.authorization.is_some(),
                    "configured bridge endpoint"
                );
            }
        }
        info!(
            budget_s = bridge.retry_budget.as_secs(),
            cooldown_s = bridge.cooldown.as_secs(),
            "bridge enabled"
        );
    }
    let cache_dir = config.cache.as_ref().map(|cache| cache.dir.clone());

    let state = match AppState::with_client_options(config, customize) {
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

    let mut servers = JoinSet::new();
    let stop = CancellationToken::new();
    if let Some(cache) = &state.cache
        && let Some(ha) = cache.ha()
        && let Some(config) = &state.config.cache
        && let Some(settings) = &config.ha
    {
        let port = settings.internal_port;
        let internal = match TcpListener::bind(("0.0.0.0", port)).await {
            Ok(listener) => listener,
            Err(error) => {
                error!(%error,port,"failed to bind internal listener");
                return ExitCode::FAILURE;
            }
        };
        let app = crate::internal::router(cache.clone());
        let shutdown = stop.clone();
        servers.spawn(async move {
            axum::serve(internal, app)
                .with_graceful_shutdown(shutdown.cancelled_owned())
                .await
        });
        ha.warm(config).await;
    }
    let cache_mode = match &state.config.cache {
        None => "none",
        Some(config) if config.ha.is_some() => "ha",
        Some(_) => "local",
    };
    info!(port, mode = cache_mode, "Registry Proxy listening");
    info!("Mode: {}", mode.as_str());
    info!("Auth: {auth}");
    match mode {
        Mode::Single => info!("Upstream: {upstream}"),
        Mode::Route => info!("Route mode: routing by subdomain prefix"),
    }
    if let Some(dir) = cache_dir {
        info!("Cache: {}", dir.display());
    }

    let tasks = state.tasks.clone();
    let drain_started = state.drain_started.clone();
    let shutdown = stop.clone();
    servers.spawn(async move {
        axum::serve(
            listener,
            router(state).into_make_service_with_connect_info::<crate::Accepted>(),
        )
        .with_graceful_shutdown(shutdown.cancelled_owned())
        .await
    });
    tokio::select! {
        result=servers.join_next()=>{
            error!(?result,"listener stopped unexpectedly");
            return ExitCode::FAILURE;
        }
        ()=shutdown_signal()=>{}
    }
    let _ = drain_started.set(std::time::Instant::now());
    tasks.close();
    let drain = async {
        tasks.wait().await;
        stop.cancel();
        while let Some(result) = servers.join_next().await {
            if !matches!(result, Ok(Ok(()))) {
                error!(?result, "server failed during shutdown");
                return ExitCode::FAILURE;
            }
        }
        ExitCode::SUCCESS
    };
    match timeout(Duration::from_secs(30), drain).await {
        Ok(status) => status,
        Err(_) => {
            warn!(remaining = tasks.len(), "drain deadline reached");
            ExitCode::SUCCESS
        }
    }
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
