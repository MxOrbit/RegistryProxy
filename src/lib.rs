use std::{
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};

use axum::{
    Router,
    extract::{ConnectInfo, Request, State, connect_info::Connected},
    http::{StatusCode, header},
    middleware::{Next, from_fn_with_state},
    response::{IntoResponse, Response},
    routing::get,
    serve::IncomingStream,
};

use tokio::net::TcpListener;
use tokio_util::task::TaskTracker;

mod auth;
mod cache;
pub mod config;
mod internal;
mod proxy;
mod server;

#[cfg(feature = "ha-integration")]
pub use cache::ha::configure_lab;
pub use server::serve;
#[cfg(feature = "ha-integration")]
pub use server::serve_with_client_options;

use cache::Cache;
use config::AuthMode;
pub use config::Config;

#[derive(Clone)]
pub struct AppState {
    pub config: Arc<Config>,
    /// Upstream client that never follows redirects.
    pub client: reqwest::Client,
    bridge: Option<Arc<proxy::Bridge>>,
    /// Upstream client that follows up to 10 redirects, used for blob downloads.
    pub follow_client: reqwest::Client,
    /// Token exchange only follows redirects within the original sign-in origin.
    token_client: reqwest::Client,
    basic_auth: Option<Arc<[u8]>>,
    cache: Option<Arc<Cache>>,
    tasks: TaskTracker,
    drain_started: Arc<OnceLock<Instant>>,
    tokens: Arc<proxy::TokenCache>,
}

impl AppState {
    /// Builds the upstream clients and, when caching is enabled, prepares the cache
    /// directory and starts its collection task. Must be called inside a Tokio runtime.
    pub fn new(config: Config) -> Result<Self, String> {
        Self::with_client_options(config, |builder| builder)
    }

    /// Like [`AppState::new`], with a hook to adjust the upstream clients
    /// (integration tests use it to resolve registry hostnames to mock servers).
    pub fn with_client_options(
        config: Config,
        customize: impl Fn(reqwest::ClientBuilder) -> reqwest::ClientBuilder,
    ) -> Result<Self, String> {
        let build = |policy| {
            http_client_builder()
                .and_then(|builder| customize(builder.redirect(policy)).build())
                .map_err(|err| format!("failed to build upstream HTTP client: {err}"))
        };
        let bridge = config
            .bridge
            .as_ref()
            .map(|settings| {
                proxy::Bridge::new(settings, customize(http_client_builder()?)).map(Arc::new)
            })
            .transpose()
            .map_err(|_| "failed to build bridge HTTP client")?;
        let client = build(reqwest::redirect::Policy::none())?;
        let follow_client = build(reqwest::redirect::Policy::limited(10))?;
        let token_client = if config.has_upstream_auth() {
            build(token_redirect_policy())?
        } else {
            client.clone()
        };
        let basic_auth = match &config.auth {
            AuthMode::Basic { user, pass } => Some(Arc::from(auth::expected_header(user, pass))),
            AuthMode::NoAuth => None,
        };
        let cache = config.cache.as_ref().map(Cache::open).transpose()?;
        Ok(AppState {
            bridge,
            drain_started: Arc::default(),
            config: Arc::new(config),
            client,
            follow_client,
            token_client,
            basic_auth,
            tasks: cache
                .as_ref()
                .map(|cache| cache.tasks.clone())
                .unwrap_or_default(),
            cache,
            tokens: Arc::new(proxy::TokenCache::default()),
        })
    }
}

fn token_redirect_policy() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| {
        let target = attempt.url();
        if attempt.previous().len() >= 10 {
            return attempt.error("too many token service redirects");
        }
        if attempt
            .previous()
            .first()
            .is_some_and(|initial| target.origin() == initial.origin())
            && target.username().is_empty()
            && target.password().is_none()
        {
            attempt.follow()
        } else {
            attempt.error("token service redirect left the original origin")
        }
    })
}

/// Shared reqwest settings: rustls with bundled Mozilla roots, no automatic decompression,
/// no environment proxies, HTTP/1.1, connect and read-idle timeouts but no total timeout.
pub fn http_client_builder() -> reqwest::Result<reqwest::ClientBuilder> {
    let roots = webpki_root_certs::TLS_SERVER_ROOT_CERTS
        .iter()
        .map(|cert| reqwest::Certificate::from_der(cert.as_ref()))
        .collect::<reqwest::Result<Vec<_>>>()?;
    Ok(reqwest::Client::builder()
        .tls_certs_only(roots)
        .no_proxy()
        .connect_timeout(Duration::from_secs(10))
        .read_timeout(Duration::from_secs(60)))
}

pub fn router(state: AppState) -> Router {
    let proxied = Router::new()
        .fallback(proxy::handle)
        .layer(from_fn_with_state(state.clone(), block_user_agent))
        .layer(from_fn_with_state(state.clone(), auth::basic_auth))
        .layer(from_fn_with_state(state.clone(), admit))
        .layer(from_fn_with_state(state.clone(), proxy::protocol::classify))
        .with_state(state.clone());

    Router::new()
        .route("/healthz", get(healthz))
        .route("/readyz", get(readyz))
        .with_state(state)
        .fallback_service(proxied)
}

async fn readyz(State(state): State<AppState>) -> StatusCode {
    if state.tasks.is_closed() {
        StatusCode::SERVICE_UNAVAILABLE
    } else {
        StatusCode::OK
    }
}

#[derive(Clone, Copy)]
struct Accepted(Instant);

impl Connected<IncomingStream<'_, TcpListener>> for Accepted {
    fn connect_info(_: IncomingStream<'_, TcpListener>) -> Self {
        Self(Instant::now())
    }
}

async fn admit(State(state): State<AppState>, req: Request, next: Next) -> Response {
    let accepted = req
        .extensions()
        .get::<ConnectInfo<Accepted>>()
        .map(|ConnectInfo(Accepted(time))| *time);
    let mut response = if let Some(start) = state.drain_started.get()
        && accepted.is_none_or(|time| time >= *start)
    {
        proxy::protocol::Source::Proxy.mark(StatusCode::SERVICE_UNAVAILABLE.into_response())
    } else {
        next.run(req).await
    };
    if state.tasks.is_closed() {
        response.headers_mut().insert(
            header::CONNECTION,
            header::HeaderValue::from_static("close"),
        );
    }
    response
}

async fn healthz() -> &'static str {
    "ok"
}

async fn block_user_agent(State(state): State<AppState>, req: Request, next: Next) -> Response {
    let user_agent = req
        .headers()
        .get(header::USER_AGENT)
        .map(|value| String::from_utf8_lossy(value.as_bytes()).to_lowercase())
        .unwrap_or_default();
    if state
        .config
        .blocked_ua
        .iter()
        .any(|blocked| user_agent.contains(blocked.as_str()))
    {
        return proxy::protocol::Source::Request.mark(StatusCode::NOT_FOUND.into_response());
    }
    next.run(req).await
}
