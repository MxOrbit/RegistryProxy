mod health;
mod resume;
mod transfer;

use std::{
    collections::HashSet,
    sync::{Arc, Mutex},
    time::{Duration, SystemTime},
};

use axum::{
    Json,
    http::{
        HeaderMap, HeaderValue, Method, StatusCode,
        header::{AUTHORIZATION, LOCATION, RETRY_AFTER},
    },
    response::{IntoResponse, Response},
};
use futures_util::StreamExt;
use reqwest::{Client, ClientBuilder, ResponseBuilderExt};
use serde_json::json;
use tokio::time::{Instant, timeout_at};
use tracing::{debug, info, warn};

use super::{
    Proxy, UpstreamError, blob_digest,
    protocol::{HOP, RESULT, Source},
    response::filtered_headers,
    upstream_url,
};
use crate::config::{BridgeConfig, BridgeEndpoint};
use health::{BlobChoice, Eligibility, Health, Route, retry_after};

const CONNECT: Duration = Duration::from_secs(5);
const HEADERS: Duration = Duration::from_secs(15);

fn header_deadline(now: Instant, deadline: Instant) -> Instant {
    deadline.min(now + HEADERS)
}

pub(crate) struct Bridge {
    client: Client,
    budget: Duration,
    health: Arc<Mutex<Health>>,
}

struct Candidate<'a> {
    group: usize,
    peer: &'a BridgeEndpoint,
    alternate: Option<&'a BridgeEndpoint>,
    backup: bool,
    route: Route,
    eligibility: Eligibility,
    blob: BlobRead,
}

#[derive(Clone, Copy)]
struct BlobRead {
    min_rate: u32,
    choice: Option<BlobChoice>,
}

type Content = (StatusCode, HeaderMap, reqwest::Response);

impl Bridge {
    pub(crate) fn new(settings: &BridgeConfig, builder: ClientBuilder) -> reqwest::Result<Self> {
        let client = builder
            .connect_timeout(CONNECT)
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .build()?;
        Ok(Self {
            client,
            budget: settings.retry_budget,
            health: Arc::new(Mutex::new(Health::new(settings.cooldown))),
        })
    }

    // Keep group boundaries until dispatch: a skipped peer can appear again
    // in a later group, and only actual attempts consume its address.
    fn candidates<'a>(&self, proxy: &'a Proxy<'_>) -> Vec<Candidate<'a>> {
        let mut candidates = Vec::new();
        let config = &proxy.state.config;
        let declared = config.is_allowed_upstream(&proxy.upstream)
            || config
                .bridge
                .as_ref()
                .is_some_and(|b| b.declares(&proxy.upstream));
        for (group, settings) in proxy
            .state
            .config
            .bridge_groups(&proxy.upstream)
            .enumerate()
        {
            for (index, peer) in settings.endpoints.iter().enumerate() {
                let alternate = match (settings.blob_failover, index, settings.endpoints.as_slice())
                {
                    (true, 0, [_, second, ..]) => Some(second),
                    (true, 1, [first, ..]) => Some(first),
                    _ => None,
                };
                candidates.push(Candidate {
                    group,
                    peer,
                    alternate,
                    backup: index == 1,
                    route: Route {
                        endpoint: peer.address.clone(),
                        registry: proxy.upstream.clone(),
                        declared,
                    },
                    eligibility: Eligibility::Ready,
                    blob: BlobRead {
                        min_rate: settings.min_blob_bytes_per_second,
                        choice: None,
                    },
                });
            }
        }
        let health = self.health.lock().unwrap();
        let now = Instant::now();
        for candidate in &mut candidates {
            candidate.eligibility = health.eligibility(&candidate.route, now);
        }
        candidates
    }

    fn order_blob_pair(&self, peers: &mut [Candidate<'_>]) {
        // Slow reads can only swap the first two configured peers. Recheck both
        // when entering the group, since earlier groups may have taken seconds.
        let [primary, backup, ..] = peers else { return };
        if primary.blob.min_rate == 0
            || primary.peer.address == backup.peer.address
            || primary.eligibility != Eligibility::Ready
            || backup.eligibility != Eligibility::Ready
        {
            return;
        }
        let health = self.health.lock().unwrap();
        let now = Instant::now();
        if health.eligibility(&primary.route, now) != Eligibility::Ready
            || health.eligibility(&backup.route, now) != Eligibility::Ready
        {
            return;
        }
        let choice = health.blob_choice(primary.group, &primary.route.registry, now);
        if choice.is_some_and(|choice| choice.backup) {
            std::mem::swap(primary, backup);
        }
        primary.blob.choice = choice;
    }

    fn all_limited(&self, candidates: &[Candidate<'_>]) -> Option<UpstreamError> {
        let health = self.health.lock().unwrap();
        let now = Instant::now();
        let mut earliest = None;
        for candidate in candidates {
            let Eligibility::Limited(until) = health.eligibility(&candidate.route, now) else {
                return None;
            };
            earliest = Some(earliest.map_or(until, |end: Instant| end.min(until)));
        }
        earliest.map(|until| {
            let delay = until - now;
            let seconds = delay.as_secs() + u64::from(delay.subsec_nanos() > 0);
            UpstreamError::Bridge(StatusCode::TOO_MANY_REQUESTS, Some(seconds))
        })
    }

    pub(super) async fn fetch(
        &self,
        proxy: &Proxy<'_>,
        path: &str,
        query: Option<&str>,
    ) -> Result<Content, UpstreamError> {
        let blob = proxy.method == Method::GET && blob_digest(path).is_some();
        let mut candidates = self.candidates(proxy);
        let ready = candidates
            .iter()
            .any(|c| c.eligibility == Eligibility::Ready);
        if !ready
            && candidates
                .iter()
                .any(|c| c.eligibility == Eligibility::Cooling)
        {
            debug!(registry = proxy.upstream, "bridge fail open");
        }
        let mut tried = HashSet::new();
        let mut skip = None;
        let mut last = None;
        let mut unsupported_only = true;
        let deadline = Instant::now()
            .checked_add(self.budget)
            .ok_or(UpstreamError::Bridge(StatusCode::GATEWAY_TIMEOUT, None))?;
        let mut reason = "no eligible peer";
        let mut parameters = query.unwrap_or_default().to_owned();
        form_urlencoded::Serializer::new(&mut parameters)
            .append_pair("ns", &proxy.upstream)
            .finish();

        let groups = candidates.chunk_by_mut(|a, b| a.group == b.group);
        for candidate in groups.flat_map(|peers| {
            if blob {
                self.order_blob_pair(peers);
            }
            peers.iter()
        }) {
            let group = candidate.group;
            let endpoint = candidate.peer.address.as_str();
            let route = &candidate.route;
            if skip == Some(group)
                || matches!(candidate.eligibility, Eligibility::Limited(_))
                || (ready && candidate.eligibility == Eligibility::Cooling)
                || tried.contains(endpoint)
            {
                continue;
            }
            let Some(version) = self.health.lock().unwrap().begin(route) else {
                continue;
            };
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            tried.insert(endpoint);
            debug!(
                group,
                endpoint,
                registry = proxy.upstream,
                remaining_ms = (deadline - now).as_millis(),
                "bridge attempt"
            );
            let attempt = self.send(proxy, candidate.peer, path, &parameters);
            let result = timeout_at(header_deadline(now, deadline), attempt).await;
            if Instant::now() >= deadline {
                break;
            }
            let response = match result {
                Ok(Ok(response)) => response,
                Ok(Err(UpstreamError::InvalidTarget)) => return Err(UpstreamError::InvalidTarget),
                _ => {
                    reason = match result {
                        Err(_) => "response header timeout",
                        Ok(Err(UpstreamError::Transport(cause))) => cause,
                        _ => "invalid peer request",
                    };
                    debug!(group, endpoint, reason, "bridge transport failed");
                    unsupported_only = false;
                    // The connection timeout is shorter than the header deadline.
                    // A peer waiting on a slow registry must not lose other routes.
                    self.health.lock().unwrap().cool(route, result.is_ok());
                    continue;
                }
            };
            let status = response.status();
            let action = classify(status, response.headers());
            debug!(
                group,
                endpoint,
                status = status.as_u16(),
                ?action,
                "bridge result"
            );
            unsupported_only &= action == Action::Unsupported;
            match action {
                Action::Return => {
                    if status.is_success() || status == StatusCode::NOT_MODIFIED {
                        self.health.lock().unwrap().success(route, version);
                    }
                    let plan = if blob && candidate.alternate.is_some() {
                        resume::Plan::new(self, proxy, candidate, path, &parameters, &response)
                    } else {
                        None
                    };
                    return Ok(self.selected(
                        response,
                        route,
                        blob.then_some(candidate.blob),
                        plan,
                    ));
                }
                Action::Endpoint => {
                    reason = "peer unavailable or invalid response";
                    self.health.lock().unwrap().cool(route, true);
                }
                Action::Transport => {
                    reason = "remote origin transport failed";
                    self.health.lock().unwrap().cool(route, false);
                }
                Action::RetryOrigin => {
                    let delay = if status == StatusCode::TOO_MANY_REQUESTS {
                        retry_after(response.headers(), SystemTime::now())
                    } else {
                        None
                    };
                    let mut health = self.health.lock().unwrap();
                    if let Some(delay) = delay {
                        health.limit(route, delay);
                    } else {
                        health.cool(route, false);
                    }
                    // Retain at most one unopened origin response for exhaustion.
                    last = Some((response, route.clone()));
                }
                Action::Unsupported | Action::Denied => {
                    if action == Action::Unsupported {
                        self.health.lock().unwrap().cool(route, false);
                    } else {
                        last = Some((response, route.clone()));
                    }
                    debug!(group, endpoint, "bridge skip group");
                    skip = Some(group);
                }
            }
        }
        if let Some(error) = self.all_limited(&candidates) {
            return Err(error);
        }
        if Instant::now() >= deadline {
            warn!(attempts = tried.len(), "bridge budget exhausted");
            return Err(UpstreamError::Bridge(StatusCode::GATEWAY_TIMEOUT, None));
        }
        if let Some((response, route)) = last {
            return Ok(self.selected(response, &route, None, None));
        }
        let status = if unsupported_only && !tried.is_empty() {
            StatusCode::FORBIDDEN
        } else {
            warn!(
                registry = proxy.upstream,
                attempts = tried.len(),
                reason,
                "bridge candidates exhausted"
            );
            StatusCode::BAD_GATEWAY
        };
        Err(UpstreamError::Bridge(status, None))
    }

    async fn send(
        &self,
        proxy: &Proxy<'_>,
        peer: &BridgeEndpoint,
        path: &str,
        query: &str,
    ) -> Result<reqwest::Response, UpstreamError> {
        self.request(proxy, peer, path, query)?
            .send()
            .await
            .map_err(|err| UpstreamError::Transport(super::transport_reason(&err)))
    }

    fn request(
        &self,
        proxy: &Proxy<'_>,
        peer: &BridgeEndpoint,
        path: &str,
        query: &str,
    ) -> Result<reqwest::RequestBuilder, UpstreamError> {
        let url = upstream_url(&format!("https://{}", peer.address), path, Some(query))?;
        let mut headers = proxy.content_headers();
        headers.insert(HOP, HeaderValue::from_static("1"));
        if let Some(auth) = &peer.authorization {
            headers.insert(AUTHORIZATION, auth.clone());
        }
        Ok(self
            .client
            .request(proxy.method.clone(), url)
            .headers(headers))
    }

    fn selected(
        &self,
        response: reqwest::Response,
        route: &Route,
        blob: Option<BlobRead>,
        plan: Option<resume::Plan>,
    ) -> Content {
        let status = response.status();
        let mut headers = filtered_headers(response.headers());
        for name in [HOP, RESULT, "location", "authorization", "set-cookie"] {
            headers.remove(name);
        }
        let builder = axum::http::Response::builder()
            .status(status)
            .url(response.url().clone());
        let stream = transport_stream(response, route.clone(), self.health.clone());
        let body = if let Some(plan) = plan {
            reqwest::Body::wrap_stream(plan.stream(stream))
        } else if let Some(blob) = blob
            && matches!(status, StatusCode::OK | StatusCode::PARTIAL_CONTENT)
        {
            let route = route.clone();
            let rate = match blob.min_rate {
                0 => transfer::DIAGNOSTIC_RATE,
                configured => configured,
            };
            let health = self.health.clone();
            reqwest::Body::wrap_stream(transfer::observe(stream, rate, move |bytes| {
                report_slow(&health, &route, blob, bytes, rate);
            }))
        } else {
            reqwest::Body::wrap_stream(stream)
        };
        let upstream = builder.body(body).unwrap();
        (status, headers, upstream.into())
    }
}

fn transport_stream(
    response: reqwest::Response,
    transport: Route,
    health: Arc<Mutex<Health>>,
) -> impl futures_util::Stream<Item = reqwest::Result<axum::body::Bytes>> {
    // Observe the transport itself, including reads by admitted cache fills.
    // Dropping a downstream body never runs this error handler.
    response.bytes_stream().inspect(move |item| {
        if let Err(error) = item {
            warn!(
                endpoint = transport.endpoint,
                registry = transport.registry,
                reason = if error.is_timeout() {
                    "read timeout"
                } else {
                    "incomplete body"
                },
                "bridge body interrupted"
            );
            health.lock().unwrap().cool(&transport, false);
        }
    })
}

fn report_slow(health: &Mutex<Health>, route: &Route, blob: BlobRead, bytes: u64, rate: u32) {
    if let Some(choice) = blob.choice {
        health.lock().unwrap().slow_blob(&route.registry, choice);
    }
    info!(
        endpoint = route.endpoint,
        registry = route.registry,
        bytes,
        read_wait_s = transfer::WINDOW.as_secs(),
        min_bytes_per_second = rate,
        "bridge blob slow"
    );
}

#[derive(Debug, PartialEq, Eq)]
enum Action {
    Return,
    Denied,
    Unsupported,
    RetryOrigin,
    Endpoint,
    Transport,
}

fn classify(status: StatusCode, headers: &HeaderMap) -> Action {
    if (status.is_redirection() && status != StatusCode::NOT_MODIFIED)
        || headers.contains_key(LOCATION)
    {
        return Action::Endpoint;
    }
    let mut values = headers.get_all(RESULT).iter();
    let source = values.next().and_then(|v| v.to_str().ok());
    if values.next().is_some() {
        return Action::Endpoint;
    }
    match source {
        Some("origin") => match status {
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN | StatusCode::NOT_FOUND => {
                Action::Denied
            }
            StatusCode::TOO_MANY_REQUESTS => Action::RetryOrigin,
            s if s.is_server_error() => Action::RetryOrigin,
            _ => Action::Return,
        },
        Some("unsupported") if status == StatusCode::FORBIDDEN => Action::Unsupported,
        Some("transport") if status == StatusCode::BAD_GATEWAY => Action::Transport,
        Some("request")
            if matches!(
                status,
                StatusCode::BAD_REQUEST | StatusCode::METHOD_NOT_ALLOWED | StatusCode::NOT_FOUND
            ) =>
        {
            Action::Return
        }
        _ => Action::Endpoint,
    }
}

pub(super) fn error_response(status: StatusCode, retry: Option<u64>) -> Response {
    let mut response = match status {
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
            super::denied_response("upstream access denied")
        }
        StatusCode::BAD_GATEWAY => super::bad_gateway_response("bridge unavailable".into()),
        _ => (
            status,
            Json(json!({"error":status.canonical_reason().unwrap_or("upstream error")})),
        )
            .into_response(),
    };
    if let Some(seconds) = retry {
        response.headers_mut().insert(RETRY_AFTER, seconds.into());
    }
    Source::Proxy.mark(response)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::time::advance;

    #[tokio::test(start_paused = true)]
    async fn connection_and_headers_consume_the_same_budget() {
        let start = Instant::now();
        let deadline = start + Duration::from_secs(30);
        let first = header_deadline(start, deadline);
        advance(CONNECT).await;
        assert_eq!(Instant::now() - start, Duration::from_secs(5));
        assert_eq!(first - Instant::now(), Duration::from_secs(10));
        assert!(
            timeout_at(first, std::future::pending::<()>())
                .await
                .is_err()
        );
        assert_eq!(Instant::now() - start, Duration::from_secs(15));
        advance(Duration::from_secs(6)).await;
        let last = header_deadline(Instant::now(), deadline);
        assert_eq!(last - Instant::now(), Duration::from_secs(9));
        assert!(
            timeout_at(last, std::future::pending::<()>())
                .await
                .is_err()
        );
        assert_eq!(Instant::now() - start, Duration::from_secs(30));
    }
}
