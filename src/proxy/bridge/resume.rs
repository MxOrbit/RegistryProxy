use std::{
    sync::{Arc, Mutex},
    time::{Duration, SystemTime},
};

use axum::{
    body::Bytes,
    http::{
        HeaderMap, StatusCode,
        header::{CONTENT_RANGE, RANGE},
    },
};
use futures_util::{
    Stream, StreamExt,
    stream::{self, BoxStream},
};
use tokio::time::{Instant, timeout};
use tracing::{debug, info};

use super::super::cached::{declared_length, identity};
use super::{
    Action, BlobRead, Bridge, Candidate, Eligibility, Health, Proxy, Route, blob_digest, classify,
    report_slow, retry_after,
    transfer::{self, Event},
    transport_stream,
};

const PROBE_TIME: Duration = Duration::from_secs(3);
const PROBE_BYTES: usize = 256 * 1024;
const COOLDOWN: Duration = Duration::from_secs(60);
const MAX_SWITCHES: u8 = 3;

struct Peer {
    backup: bool,
    route: Route,
    request: reqwest::RequestBuilder,
}

pub(super) struct Plan {
    health: Arc<Mutex<Health>>,
    current: Peer,
    alternate: Peer,
    digest: String,
    total: u64,
    blob: BlobRead,
    group: usize,
}

fn compatible(headers: &HeaderMap, digest: &str) -> bool {
    identity(headers)
        && headers
            .get_all("docker-content-digest")
            .iter()
            .all(|v| v == digest)
}

impl Plan {
    pub(super) fn new(
        bridge: &Bridge,
        proxy: &Proxy<'_>,
        candidate: &Candidate<'_>,
        path: &str,
        query: &str,
        response: &reqwest::Response,
    ) -> Option<Self> {
        if candidate.blob.min_rate == 0
            || !proxy.conditions.is_empty()
            || response.status() != StatusCode::OK
            || response.headers().contains_key(CONTENT_RANGE)
        {
            return None;
        }
        let other = candidate.alternate?;
        if other.address == candidate.peer.address {
            return None;
        }
        let digest = format!("sha256:{}", blob_digest(path)?);
        let total = declared_length(response.headers())?;
        if total == 0 || !compatible(response.headers(), &digest) {
            return None;
        }
        let peer = |endpoint: &crate::config::BridgeEndpoint, backup| {
            Some(Peer {
                backup,
                route: Route {
                    endpoint: endpoint.address.clone(),
                    ..candidate.route.clone()
                },
                request: bridge.request(proxy, endpoint, path, query).ok()?,
            })
        };
        Some(Self {
            health: bridge.health.clone(),
            current: peer(candidate.peer, candidate.backup)?,
            alternate: peer(other, !candidate.backup)?,
            digest,
            total,
            blob: candidate.blob,
            group: candidate.group,
        })
    }

    pub(super) fn stream(
        self,
        body: impl Stream<Item = reqwest::Result<Bytes>> + Send + 'static,
    ) -> impl Stream<Item = reqwest::Result<Bytes>> {
        let input = transfer::samples(body.boxed(), self.blob.min_rate, true).boxed();
        let download = Download {
            plan: self,
            input,
            offset: 0,
            switches: 0,
            next_probe: Instant::now(),
            reported: false,
        };
        stream::try_unfold(download, |mut download| async move {
            download
                .next_chunk()
                .await
                .map(|chunk| chunk.map(|bytes| (bytes, download)))
        })
    }

    async fn range(&self, offset: u64) -> Option<reqwest::Response> {
        let route = &self.alternate.route;
        let version = {
            let health = self.health.lock().unwrap();
            if health.eligibility(route, Instant::now()) != Eligibility::Ready {
                return None;
            }
            health.begin(route)?
        };
        let request = self
            .alternate
            .request
            .try_clone()?
            .header(RANGE, format!("bytes={offset}-"));
        let response = match timeout(super::CONNECT, request.send()).await {
            Ok(Ok(response)) => response,
            failure => {
                self.health.lock().unwrap().cool(route, failure.is_ok());
                return None;
            }
        };
        let headers = response.headers();
        let status = response.status();
        let mut health = self.health.lock().unwrap();
        match classify(status, headers) {
            Action::Return if status == StatusCode::PARTIAL_CONTENT => {
                let expected = format!("bytes {offset}-{}/{}", self.total - 1, self.total);
                let mut ranges = headers.get_all(CONTENT_RANGE).iter();
                if ranges.next()?.as_bytes() != expected.as_bytes()
                    || ranges.next().is_some()
                    || response.content_length() != Some(self.total - offset)
                    || !compatible(headers, &self.digest)
                {
                    return None;
                }
                health.success(route, version);
                return Some(response);
            }
            Action::RetryOrigin => {
                if status == StatusCode::TOO_MANY_REQUESTS
                    && let Some(delay) = retry_after(headers, SystemTime::now())
                {
                    health.limit(route, delay);
                } else {
                    health.cool(route, false);
                }
            }
            Action::Endpoint => health.cool(route, true),
            Action::Transport | Action::Unsupported => health.cool(route, false),
            _ => {}
        }
        None
    }
}

struct Download {
    plan: Plan,
    input: BoxStream<'static, Event<reqwest::Error>>,
    offset: u64,
    switches: u8,
    next_probe: Instant,
    reported: bool,
}

impl Download {
    async fn next_chunk(&mut self) -> reqwest::Result<Option<Bytes>> {
        while self.offset < self.plan.total {
            match self.input.next().await {
                Some(Event::Data(Ok(bytes))) => {
                    self.offset += bytes.len() as u64;
                    return Ok(Some(bytes));
                }
                Some(Event::Data(Err(error))) => {
                    if !self.switch(None).await {
                        return Err(error);
                    }
                }
                Some(Event::Slow { bytes, consecutive }) => {
                    let plan = &self.plan;
                    let rate = plan.blob.min_rate;
                    if !self.reported {
                        report_slow(&plan.health, &plan.current.route, plan.blob, bytes, rate);
                        self.reported = true;
                    }
                    let quota = u64::from(rate) * transfer::WINDOW.as_secs();
                    let bps = bytes / transfer::WINDOW.as_secs();
                    if (consecutive || bytes * 10 < quota)
                        && Instant::now() >= self.next_probe
                        && plan.total - self.offset > bps * PROBE_TIME.as_secs()
                    {
                        self.switch(Some(bps)).await;
                    }
                }
                None => break,
            }
        }
        Ok(None)
    }

    // Keep the old stream at the committed offset until a replacement has
    // delivered useful bytes. A broken stream has no minimum replacement rate.
    async fn switch(&mut self, previous_bps: Option<u64>) -> bool {
        if self.switches >= MAX_SWITCHES {
            return false;
        }
        let plan = &mut self.plan;
        self.next_probe = Instant::now() + COOLDOWN;
        let Some(response) = plan.range(self.offset).await else {
            debug!(
                endpoint = plan.alternate.route.endpoint,
                offset = self.offset,
                "bridge resume unavailable"
            );
            return false;
        };
        let mut body =
            transport_stream(response, plan.alternate.route.clone(), plan.health.clone()).boxed();
        let mut prefix = Vec::new();
        let mut size = 0;
        let start = Instant::now();
        let sample = timeout(PROBE_TIME, async {
            while size < PROBE_BYTES && (size as u64) < plan.total - self.offset {
                let Some(Ok(chunk)) = body.next().await else {
                    return false;
                };
                size += chunk.len();
                prefix.push(Ok(chunk));
                if previous_bps.is_none() && size > 0 {
                    break;
                }
            }
            true
        })
        .await;
        let elapsed = start.elapsed().as_micros().max(1);
        let bps = (size as u128 * 1_000_000 / elapsed) as u64;
        if matches!(sample, Ok(false)) || size == 0 || previous_bps.is_some_and(|old| bps <= old) {
            return false;
        }
        info!(
            from = plan.current.route.endpoint,
            to = plan.alternate.route.endpoint,
            offset = self.offset,
            previous_bps,
            candidate_bps = bps,
            reason = if previous_bps.is_some() {
                "slow_read"
            } else {
                "interrupted"
            },
            "bridge blob failover"
        );
        std::mem::swap(&mut plan.current, &mut plan.alternate);
        plan.blob.choice = plan
            .health
            .lock()
            .unwrap()
            .blob_choice(plan.group, &plan.current.route.registry, Instant::now())
            .filter(|choice| choice.backup == plan.current.backup);
        self.input =
            transfer::samples(stream::iter(prefix).chain(body), plan.blob.min_rate, true).boxed();
        self.next_probe = Instant::now() + COOLDOWN;
        self.switches += 1;
        self.reported = false;
        true
    }
}
