mod bridge;
pub(crate) use bridge::Bridge;
mod cached;
pub(crate) use cached::object_headers;
mod denial;
mod pagination;
pub(crate) mod protocol;
mod query;
mod representation;
mod response;
mod token;

use std::borrow::Cow;

use axum::{
    Json,
    extract::{Request, State},
    http::{
        HeaderMap, HeaderValue, Method, StatusCode,
        header::{
            ACCEPT, ACCEPT_ENCODING, ACCEPT_LANGUAGE, ACCESS_CONTROL_ALLOW_METHODS,
            ACCESS_CONTROL_ALLOW_ORIGIN, ACCESS_CONTROL_MAX_AGE, ACCESS_CONTROL_REQUEST_HEADERS,
            ALLOW, AUTHORIZATION, CACHE_CONTROL, HOST, USER_AGENT,
        },
        request::Parts,
    },
    response::{IntoResponse, Response},
};
use reqwest::Url;
use serde_json::json;
use tracing::{debug, warn};

use crate::{
    AppState,
    cache::is_digest_hex,
    config::{DOCKER_HUB, TargetError, UpstreamCredential},
};

use denial::Reason;
use protocol::Source;
pub(crate) use token::TokenCache;

pub(crate) async fn handle(State(state): State<AppState>, req: Request) -> Response {
    let (parts, _body) = req.into_parts();
    if is_preflight(&parts) {
        return preflight_response();
    }

    let path = parts.uri.path();
    let client_query = parts.uri.query();
    if !is_canonical_target(path, client_query) {
        return invalid_target_response();
    }
    let ping = matches!(path, "/v2" | "/v2/");
    if !ping && path != "/v2/_catalog" && repository(path).is_none() {
        return StatusCode::NOT_FOUND.into_response();
    }
    let Ok(query) = query::upstream_query(path, client_query) else {
        return invalid_target_response();
    };
    let host = request_host(&parts);
    if state.config.bridge.is_some() && parts.headers.contains_key(protocol::HOP) {
        return Source::Proxy.mark(bad_gateway_response("bridge loop rejected".into()));
    }
    if ping && state.config.bridge.is_some() && client_query.is_none() {
        return registry_ping(&parts.method);
    }
    let upstream = match state.config.resolve_target(
        client_query,
        Some(&host),
        protocol::is_peer(&parts.headers),
    ) {
        Ok(upstream) => upstream,
        Err(error) => {
            match error {
                TargetError::InvalidHost => Reason::InvalidHost,
                TargetError::NoBridgeGroup => Reason::NoBridgeGroup,
                TargetError::NotAllowed(_) => Reason::Target,
            }
            .record();
            return Source::Unsupported.mark(denied_response("upstream registry not allowed"));
        }
    };
    if ping {
        return registry_ping(&parts.method);
    }

    let proxy = Proxy::new(&state, &parts, upstream);
    let started = std::time::Instant::now();
    let result = proxy.forward(path, query.as_deref()).await;
    if let Ok(response) = &result {
        let bytes = response
            .headers()
            .get(axum::http::header::CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse::<u64>().ok());
        debug!(method=%parts.method,status=response.status().as_u16(),bytes,elapsed_ms=started.elapsed().as_millis(),"response headers ready");
    }
    match result {
        Ok(response) => {
            if response.status() == StatusCode::FORBIDDEN {
                if state.config.bridge.is_some() {
                    Reason::BridgeOrigin.record();
                } else {
                    Reason::Origin.record();
                }
            }
            Source::Origin.mark(response)
        }
        Err(UpstreamError::InvalidTarget) => invalid_target_response(),
        Err(UpstreamError::Bridge(status, retry)) => {
            let response = bridge::error_response(status, retry);
            if response.status() == StatusCode::FORBIDDEN {
                Reason::Bridge.record();
            }
            response
        }
        Err(UpstreamError::AccessDenied(reason)) => {
            Reason::Authentication.record();
            Source::Origin.mark(denied_response(reason))
        }
        Err(UpstreamError::Transport(reason)) => {
            warn!(
                upstream = proxy.upstream,
                reason, "registry transport failed"
            );
            Source::Transport.mark(bad_gateway_response(reason.into()))
        }
        Err(UpstreamError::Failed(message)) => {
            warn!(
                method = %parts.method,
                upstream = proxy.upstream,
                "upstream request failed"
            );
            Source::Proxy.mark(bad_gateway_response(message))
        }
    }
}

#[derive(Clone, Debug)]
enum UpstreamError {
    Bridge(StatusCode, Option<u64>),
    Transport(&'static str),
    /// The request path or query is unsupported; answered with `400`.
    InvalidTarget,
    /// The configured upstream identity cannot access the resource; answered with `403`.
    AccessDenied(&'static str),
    /// A failure that happened before the client response started; answered with `502`.
    Failed(String),
}

impl<E: std::error::Error> From<E> for UpstreamError {
    fn from(err: E) -> Self {
        let mut message = err.to_string();
        let mut source = err.source();
        while let Some(cause) = source {
            message.push_str(": ");
            message.push_str(&cause.to_string());
            source = cause.source();
        }
        UpstreamError::Failed(message)
    }
}

struct Proxy<'a> {
    state: &'a AppState,
    method: Method,
    upstream: String,
    hub: bool,
    base_headers: HeaderMap,
    conditions: HeaderMap,
}

impl<'a> Proxy<'a> {
    fn new(state: &'a AppState, parts: &Parts, upstream: String) -> Self {
        Proxy {
            state,
            method: parts.method.clone(),
            hub: upstream
                .strip_suffix(":443")
                .unwrap_or(&upstream)
                .eq_ignore_ascii_case(DOCKER_HUB),
            upstream,
            base_headers: base_headers(&parts.headers),
            conditions: if matches!(
                parts.uri.path().rsplit('/').nth(1),
                Some("blobs" | "manifests")
            ) {
                content_conditions(&parts.headers)
            } else {
                HeaderMap::new()
            },
        }
    }

    async fn forward(
        &self,
        client_path: &str,
        query: Option<&str>,
    ) -> Result<Response, UpstreamError> {
        let path = if self.hub {
            with_library_prefix(client_path)
        } else {
            Cow::Borrowed(client_path)
        };
        if let Some(cache) = &self.state.cache
            && (self.method == Method::GET || self.method == Method::HEAD)
            && query.is_none()
            && let Ok(range) = representation::range(&self.conditions)
            && let Some(target) = cached::Target::parse(&path)
        {
            return self.cached(cache, target, range, &path).await;
        }
        let (status, mut headers, upstream) = self.fetch_content(&path, query).await?;
        if status.is_success() && query::is_pagination_path(client_path) {
            pagination::rewrite_next_links(
                &mut headers,
                upstream.url(),
                client_path,
                &self.upstream,
            );
        }
        Ok(self.client_response(status, headers, upstream))
    }

    /// Requests a registry resource with a proxy-owned upstream identity.
    async fn fetch_content(
        &self,
        path: &str,
        query: Option<&str>,
    ) -> Result<(StatusCode, HeaderMap, reqwest::Response), UpstreamError> {
        if let Some(bridge) = &self.state.bridge {
            return bridge.fetch(self, path, query).await;
        }
        self.fetch_direct(path, query)
            .await
            .map_err(|error| match error {
                UpstreamError::Failed(_) => UpstreamError::Transport("invalid registry response"),
                other => other,
            })
    }

    async fn fetch_direct(
        &self,
        path: &str,
        query: Option<&str>,
    ) -> Result<(StatusCode, HeaderMap, reqwest::Response), UpstreamError> {
        let url = self.registry_url(path, query)?;
        let repo = repository(path);
        let token = match repo {
            Some(repo) => self.pull_token(repo).await?,
            None => None,
        };
        let mut upstream = self
            .registry_request(url.clone(), token.as_deref().map(token::PullToken::header))
            .await?;

        let credential = self.pull_credential();
        if upstream.status() == StatusCode::UNAUTHORIZED {
            let challenge = token::bearer_challenge(upstream.headers());
            if let Some(credential) = credential
                && (challenge.is_none() || repo.is_none())
                && token::has_basic_challenge(upstream.headers())
            {
                if url.scheme() != "https" {
                    return Err(UpstreamError::AccessDenied(
                        "upstream Basic authentication requires HTTPS",
                    ));
                }
                if let (Some(repo), Some(rejected)) = (repo, token.as_ref()) {
                    self.invalidate_pull_token(repo, rejected);
                }
                drop(upstream);
                upstream = self
                    .registry_request(url, Some(credential.authorization()))
                    .await?;
            } else if let Some(repo) = repo
                && let Some(fresh) = self
                    .refresh_pull_token(repo, token.as_ref(), challenge)
                    .await?
            {
                drop(upstream);
                upstream = self.registry_request(url, Some(fresh.header())).await?;
                if upstream.status() == StatusCode::UNAUTHORIZED {
                    self.invalidate_pull_token(repo, &fresh);
                }
            }
        }
        if credential.is_some()
            && matches!(
                upstream.status(),
                StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
            )
        {
            return Err(UpstreamError::AccessDenied(
                "upstream registry rejected configured credentials",
            ));
        }
        self.prepare(upstream).await
    }

    fn pull_credential(&self) -> Option<&UpstreamCredential> {
        if self.method == Method::GET || self.method == Method::HEAD {
            self.state.config.upstream_credential(&self.upstream)
        } else {
            None
        }
    }

    async fn registry_request(
        &self,
        url: Url,
        token: Option<&HeaderValue>,
    ) -> Result<reqwest::Response, UpstreamError> {
        let mut headers = self.content_headers();
        if let Some(token) = token {
            headers.insert(AUTHORIZATION, token.clone());
        }
        self.send(&self.state.client, self.method.clone(), url, headers)
            .await
    }

    fn content_headers(&self) -> HeaderMap {
        let mut headers = self.base_headers.clone();
        headers.extend(self.conditions.clone());
        headers
    }

    async fn send(
        &self,
        client: &reqwest::Client,
        method: Method,
        url: Url,
        headers: HeaderMap,
    ) -> Result<reqwest::Response, UpstreamError> {
        client
            .request(method, url)
            .headers(headers)
            .send()
            .await
            .map_err(|err| UpstreamError::Transport(transport_reason(&err)))
    }

    fn registry_origin(&self) -> String {
        format!("{}://{}", self.state.config.upstream_scheme, self.upstream)
    }

    fn registry_url(&self, path: &str, query: Option<&str>) -> Result<Url, UpstreamError> {
        upstream_url(&self.registry_origin(), path, query)
    }
}

// Report typed causes only: arbitrary error chains can contain signed URLs.
fn transport_reason(err: &reqwest::Error) -> &'static str {
    use std::{error::Error, io};
    if err.is_timeout() {
        return "connection or read timeout";
    }
    if err.is_redirect() {
        return "redirect rejected";
    }
    if !err.is_connect() {
        return "HTTP transport failure";
    }
    let mut cause = err.source();
    while let Some(error) = cause {
        if let Some(inner) = error.downcast_ref::<io::Error>() {
            match inner.kind() {
                io::ErrorKind::InvalidData => return "TLS handshake failed",
                io::ErrorKind::ConnectionRefused => return "connection refused",
                io::ErrorKind::UnexpectedEof => return "connection closed during handshake",
                _ => {
                    cause = inner.get_ref().map(|e| e as &dyn Error);
                    continue;
                }
            }
        }
        cause = error.source();
    }
    "DNS resolution or connection failed"
}

fn registry_ping(method: &Method) -> Response {
    if *method != Method::GET && *method != Method::HEAD {
        return (StatusCode::METHOD_NOT_ALLOWED, [(ALLOW, "GET, HEAD")]).into_response();
    }
    (
        [("docker-distribution-api-version", "registry/2.0")],
        Json(json!({})),
    )
        .into_response()
}

fn is_preflight(parts: &Parts) -> bool {
    parts.method == Method::OPTIONS && parts.headers.contains_key(ACCESS_CONTROL_REQUEST_HEADERS)
}

fn preflight_response() -> Response {
    (
        StatusCode::NO_CONTENT,
        [
            (ACCESS_CONTROL_ALLOW_ORIGIN, "*"),
            (
                ACCESS_CONTROL_ALLOW_METHODS,
                "GET,POST,PUT,PATCH,TRACE,DELETE,HEAD,OPTIONS",
            ),
            (ACCESS_CONTROL_MAX_AGE, "1728000"),
        ],
    )
        .into_response()
}

fn denied_response(message: &str) -> Response {
    (
        StatusCode::FORBIDDEN,
        Json(json!({
            "errors": [{ "code": "DENIED", "message": message }]
        })),
    )
        .into_response()
}

fn invalid_target_response() -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({
            "errors": [{ "code": "UNSUPPORTED", "message": "invalid request path or query" }]
        })),
    )
        .into_response()
}

fn bad_gateway_response(message: String) -> Response {
    (
        StatusCode::BAD_GATEWAY,
        Json(json!({ "error": "Bad Gateway", "message": message })),
    )
        .into_response()
}

/// Raw `Host` header, else the URI authority, else empty.
fn request_host(parts: &Parts) -> String {
    match parts.headers.get(HOST) {
        Some(value) => String::from_utf8_lossy(value.as_bytes()).into_owned(),
        None => parts
            .uri
            .authority()
            .map(|authority| authority.as_str().to_string())
            .unwrap_or_default(),
    }
}

fn content_conditions(client: &HeaderMap) -> HeaderMap {
    use axum::http::header::*;
    let mut headers = HeaderMap::new();
    for name in [
        RANGE,
        IF_RANGE,
        IF_MATCH,
        IF_NONE_MATCH,
        IF_MODIFIED_SINCE,
        IF_UNMODIFIED_SINCE,
    ] {
        for value in client.get_all(&name) {
            headers.append(name.clone(), value.clone());
        }
    }
    headers
}

fn base_headers(client: &HeaderMap) -> HeaderMap {
    let mut headers = HeaderMap::new();
    let user_agent = client
        .get(USER_AGENT)
        .cloned()
        .unwrap_or_else(|| HeaderValue::from_static("Docker-Client"));
    headers.insert(USER_AGENT, user_agent);
    for name in [ACCEPT, ACCEPT_LANGUAGE, ACCEPT_ENCODING] {
        for value in client.get_all(&name) {
            headers.append(name.clone(), value.clone());
        }
    }
    if !headers.contains_key(ACCEPT) {
        headers.insert(ACCEPT, HeaderValue::from_static("*/*"));
    }
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("max-age=0"));
    headers
}

/// Builds `{origin}{path}{?query}`, rejecting targets the URL parser would rewrite
/// (dot segments, backslashes, characters it percent-encodes) so that routing
/// decisions made on the raw path always match what is sent upstream.
fn upstream_url(origin: &str, path: &str, query: Option<&str>) -> Result<Url, UpstreamError> {
    if !is_canonical_target(path, query) {
        return Err(UpstreamError::InvalidTarget);
    }
    let suffix = query.map(|query| format!("?{query}")).unwrap_or_default();
    Ok(Url::parse(&format!("{origin}{path}{suffix}"))?)
}

fn is_canonical_target(path: &str, query: Option<&str>) -> bool {
    let suffix = query.map(|query| format!("?{query}")).unwrap_or_default();
    Url::parse(&format!("http://registry.invalid{path}{suffix}"))
        .is_ok_and(|url| url.path() == path && url.query() == query)
}

fn with_library_prefix(path: &str) -> Cow<'_, str> {
    match path.strip_prefix("/v2/") {
        Some(rest)
            if !path.starts_with("/v2/library/")
                && rest.split('/').count() == 3
                && rest.split('/').all(|segment| !segment.is_empty()) =>
        {
            Cow::Owned(format!("/v2/library/{rest}"))
        }
        _ => Cow::Borrowed(path),
    }
}

/// The repository in a manifest, blob, tags or referrers request.
fn repository(path: &str) -> Option<&str> {
    let (prefix, reference) = path.strip_prefix("/v2/")?.rsplit_once('/')?;
    let (repo, kind) = prefix.rsplit_once('/')?;
    if repo.is_empty() || reference.is_empty() {
        return None;
    }
    match kind {
        "manifests" | "blobs" | "referrers" => Some(repo),
        "tags" if reference == "list" => Some(repo),
        _ => None,
    }
}

/// The hex digest of `/v2/<repo>/blobs/sha256:<64 lowercase hex>`.
fn blob_digest(path: &str) -> Option<&str> {
    let repo = repository(path)?;
    let hex = path
        .strip_prefix("/v2/")?
        .strip_prefix(repo)?
        .strip_prefix("/blobs/sha256:")?;
    is_digest_hex(hex).then_some(hex)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_blob_digests() {
        let hex = "0123456789abcdef".repeat(4);
        assert_eq!(
            blob_digest(&format!("/v2/library/nginx/blobs/sha256:{hex}")),
            Some(hex.as_str())
        );
        assert_eq!(
            blob_digest(&format!("/v2/a/b/c/blobs/sha256:{hex}")),
            Some(hex.as_str())
        );
        assert_eq!(
            blob_digest(&format!("/v2/org/manifests/image/blobs/sha256:{hex}")),
            Some(hex.as_str())
        );
        for path in [
            format!("/v2/nginx/blobs/sha256:{}", hex.to_uppercase()),
            format!("/v2/nginx/blobs/sha256:{hex}0"),
            format!("/v2/nginx/blobs/sha512:{hex}"),
            format!("/v2/nginx/blobs/sha256:{hex}/x"),
            format!("/v2/nginx/manifests/sha256:{hex}"),
            format!("/v2/blobs/sha256:{hex}"),
            "/v2/nginx/blobs/uploads/".to_string(),
        ] {
            assert_eq!(blob_digest(&path), None, "{path}");
        }
    }

    #[test]
    fn adds_library_prefix_to_single_segment_repositories() {
        assert_eq!(
            with_library_prefix("/v2/nginx/manifests/latest"),
            "/v2/library/nginx/manifests/latest"
        );
        assert_eq!(
            with_library_prefix("/v2/librarything/manifests/latest"),
            "/v2/library/librarything/manifests/latest"
        );
        for unchanged in [
            "/v2/library/nginx/manifests/latest",
            "/v2/user/repo/manifests/latest",
            "/v2/nginx//latest",
            "/v2/nginx/manifests/",
        ] {
            assert_eq!(with_library_prefix(unchanged), unchanged);
        }
    }

    #[test]
    fn extracts_repository_from_registry_endpoint() {
        assert_eq!(
            repository("/v2/library/nginx/manifests/latest"),
            Some("library/nginx")
        );
        assert_eq!(repository("/v2/a/b/c/blobs/sha256:abc"), Some("a/b/c"));
        assert_eq!(repository("/v2/repo/tags/list"), Some("repo"));
        assert_eq!(
            repository("/v2/repo/manifests/x/blobs/y"),
            Some("repo/manifests/x")
        );
        assert_eq!(repository("/v2/repo/manifests/token"), Some("repo"));
        assert_eq!(repository("/v2/repo/referrers/sha256:abc"), Some("repo"));
        assert_eq!(repository("/v2/token"), None);
        assert_eq!(repository("/v2/blobs/blobs/x"), Some("blobs"));
        assert_eq!(repository("/v2/manifests/latest"), None);
        assert_eq!(repository("/v2//manifests/latest"), None);
        assert_eq!(repository("/v3/repo/manifests/latest"), None);
    }

    #[test]
    fn detects_non_canonical_targets() {
        assert!(is_canonical_target(
            "/v2/library/nginx/manifests/sha256:abc",
            None
        ));
        assert!(is_canonical_target(
            "/v2/library/nginx/tags/list",
            Some("n=10&last=v1.0")
        ));
        assert!(is_canonical_target("/v2/", Some("")));
        for (path, query) in [
            ("/v2/library/nginx/manifests/../../../_catalog", None),
            ("/v2/library/nginx/manifests/%2e%2E/x", None),
            ("/v2/foo\\bar/manifests/latest", None),
            ("/v2/foo{bar}/manifests/latest", None),
            ("/v2/_catalog", Some("n='1'")),
        ] {
            assert!(!is_canonical_target(path, query), "{path} {query:?}");
        }
    }

    #[test]
    fn collects_error_sources() {
        #[derive(Debug)]
        struct RequestFailed(std::io::Error);
        impl std::fmt::Display for RequestFailed {
            fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("request failed")
            }
        }
        impl std::error::Error for RequestFailed {
            fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
                Some(&self.0)
            }
        }

        let err = RequestFailed(std::io::Error::other("connection refused"));
        assert!(matches!(
            UpstreamError::from(err),
            UpstreamError::Failed(message) if message == "request failed: connection refused"
        ));
    }
}
