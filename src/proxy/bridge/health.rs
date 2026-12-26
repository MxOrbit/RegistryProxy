use std::{
    collections::HashMap,
    num::NonZeroUsize,
    time::{Duration, SystemTime},
};

use axum::http::{HeaderMap, header::RETRY_AFTER};
use lru::LruCache;
use tokio::time::Instant;
use tracing::{debug, warn};

const ROUTE_LIMIT: usize = 4096;
const MAX_RETRY: Duration = Duration::from_secs(600);

#[derive(Clone, Hash, PartialEq, Eq)]
pub(super) struct Route {
    pub endpoint: String,
    pub registry: String,
    pub declared: bool,
}

#[derive(Clone, Copy)]
struct Failure {
    until: Instant,
    version: u64,
}

pub(super) struct Health {
    version: u64,
    cooldown: Duration,
    endpoints: HashMap<String, Failure>,
    routes: LruCache<Route, Failure>,
    // Ordinary pressure must never evict a live Retry-After.
    limits: HashMap<Route, Instant>,
    declared_limits: HashMap<Route, Instant>,
    overflow: HashMap<String, Instant>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Eligibility {
    Ready,
    Cooling,
    Limited(Instant),
}

impl Health {
    pub fn new(cooldown: Duration) -> Self {
        Self {
            version: 0,
            cooldown,
            endpoints: HashMap::new(),
            routes: LruCache::new(NonZeroUsize::new(ROUTE_LIMIT).unwrap()),
            limits: HashMap::new(),
            declared_limits: HashMap::new(),
            overflow: HashMap::new(),
        }
    }

    pub fn eligibility(&self, route: &Route, now: Instant) -> Eligibility {
        let until = if route.declared {
            self.declared_limits.get(route)
        } else {
            self.limits
                .get(route)
                .max(self.overflow.get(&route.endpoint))
        };
        if let Some(&end) = until
            && end > now
        {
            return Eligibility::Limited(end);
        }
        if self
            .endpoints
            .get(&route.endpoint)
            .is_some_and(|f| f.until > now)
            || self.routes.peek(route).is_some_and(|f| f.until > now)
        {
            return Eligibility::Cooling;
        }
        Eligibility::Ready
    }

    pub fn begin(&self, route: &Route) -> Option<u64> {
        match self.eligibility(route, Instant::now()) {
            Eligibility::Limited(_) => None,
            _ => Some(self.version),
        }
    }

    pub fn success(&mut self, route: &Route, version: u64) {
        let mut recovered = false;
        if self
            .endpoints
            .get(&route.endpoint)
            .is_some_and(|f| f.version <= version)
        {
            self.endpoints.remove(&route.endpoint);
            recovered = true;
        }
        if self
            .routes
            .peek(route)
            .is_some_and(|f| f.version <= version)
        {
            self.routes.pop(route);
            recovered = true;
        }
        if recovered {
            debug!(
                endpoint = route.endpoint,
                registry = route.registry,
                "bridge recovered"
            );
        }
    }

    pub fn cool(&mut self, route: &Route, endpoint_wide: bool) {
        self.version += 1;
        let now = Instant::now();
        let failure = Failure {
            until: now.checked_add(self.cooldown).unwrap_or(now),
            version: self.version,
        };
        if endpoint_wide {
            self.endpoints.insert(route.endpoint.clone(), failure);
        } else {
            // Ordered by last failure, so expired entries are evicted first.
            self.routes.put(route.clone(), failure);
        }
        debug!(
            endpoint = route.endpoint,
            registry = route.registry,
            endpoint_wide,
            seconds = self.cooldown.as_secs(),
            "bridge cooldown"
        );
    }

    pub fn limit(&mut self, route: &Route, delay: Duration) {
        let now = Instant::now();
        let until = now + delay;
        if route.declared {
            let end = self.declared_limits.entry(route.clone()).or_insert(until);
            *end = (*end).max(until);
            debug!(
                endpoint = route.endpoint,
                registry = route.registry,
                wait_ms = (*end - now).as_millis(),
                "bridge rate limited"
            );
            return;
        }
        if self.limits.len() >= ROUTE_LIMIT && !self.limits.contains_key(route) {
            self.limits.retain(|_, end| *end > now);
            if self.limits.len() >= ROUTE_LIMIT {
                // A bounded, conservative fallback for an excess of simultaneously
                // throttled wildcard targets. Only configured endpoints can grow this map.
                let end = self.overflow.entry(route.endpoint.clone()).or_insert(until);
                *end = (*end).max(until);
                warn!(
                    endpoint = route.endpoint,
                    "bridge wildcard rate limit capacity reached"
                );
                return;
            }
        }
        let end = self.limits.entry(route.clone()).or_insert(until);
        *end = (*end).max(until);
        debug!(
            endpoint = route.endpoint,
            registry = route.registry,
            wait_ms = (*end - now).as_millis(),
            "bridge rate limited"
        );
    }
}

pub(super) fn retry_after(headers: &HeaderMap, now: SystemTime) -> Option<Duration> {
    let mut values = headers.get_all(RETRY_AFTER).iter();
    let raw = values.next()?.to_str().ok()?.trim();
    if values.next().is_some() || raw.is_empty() {
        return None;
    }
    let delay = if raw.bytes().all(|b| b.is_ascii_digit()) {
        // A decimal larger than u64 still denotes a valid delay above our cap.
        Duration::from_secs(raw.parse().unwrap_or(u64::MAX))
    } else {
        httpdate::parse_http_date(raw)
            .ok()?
            .duration_since(now)
            .ok()?
    };
    (!delay.is_zero()).then(|| delay.min(MAX_RETRY))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::time::advance;

    fn route(index: usize) -> Route {
        Route {
            endpoint: "proxy.test".into(),
            registry: format!("host-{index}.test"),
            declared: false,
        }
    }

    #[tokio::test(start_paused = true)]
    async fn recovery_only_clears_observed_failures() {
        let mut health = Health::new(Duration::from_secs(30));
        let key = route(0);
        let old = health.begin(&key).unwrap();
        health.cool(&key, true);
        let fresh = health.begin(&key).unwrap();
        health.cool(&key, false);
        health.success(&key, old);
        assert_eq!(
            health.eligibility(&route(1), Instant::now()),
            Eligibility::Cooling
        );
        health.success(&key, fresh);
        assert_eq!(
            health.eligibility(&route(1), Instant::now()),
            Eligibility::Ready
        );
        advance(Duration::from_millis(29999)).await;
        assert_eq!(
            health.eligibility(&key, Instant::now()),
            Eligibility::Cooling
        );
        advance(Duration::from_millis(1)).await;
        assert_eq!(health.eligibility(&key, Instant::now()), Eligibility::Ready);
        health.limit(&key, MAX_RETRY);
        health.limit(&key, Duration::from_secs(1));
        health.success(&key, fresh);
        advance(Duration::from_millis(599999)).await;
        assert!(health.begin(&key).is_none());
        advance(Duration::from_millis(1)).await;
        assert!(health.begin(&key).is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn wildcard_pressure_never_evicts_active_limits() {
        let mut health = Health::new(Duration::from_secs(30));
        health.limit(&route(0), MAX_RETRY);
        for i in 1..2 * ROUTE_LIMIT {
            health.cool(&route(i), false);
        }
        assert_eq!(health.routes.len(), ROUTE_LIMIT);
        assert!(health.begin(&route(0)).is_none());
        for i in 1..=ROUTE_LIMIT {
            health.limit(&route(i), Duration::from_secs(50));
        }
        assert_eq!(health.limits.len(), ROUTE_LIMIT);
        assert_eq!(health.overflow.len(), 1);
        let hub = Route {
            declared: true,
            registry: "registry-1.docker.io".into(),
            ..route(0)
        };
        assert!(health.begin(&hub).is_some());
        health.limit(&hub, Duration::from_secs(5));
        assert!(health.begin(&hub).is_none());
        advance(Duration::from_secs(5)).await;
        assert!(health.begin(&hub).is_some());
        assert!(health.begin(&route(ROUTE_LIMIT)).is_none());
        advance(Duration::from_secs(50)).await;
        health.limit(&route(ROUTE_LIMIT + 1), Duration::from_secs(20));
        assert_eq!(health.limits.len(), 2);
        assert!(health.begin(&route(0)).is_none());
        assert!(health.begin(&route(ROUTE_LIMIT)).is_some());
    }

    #[test]
    fn only_unambiguous_future_dates_and_positive_delays_are_mandatory() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_600_000_000);
        let parse = |raw: &str| {
            let mut headers = HeaderMap::new();
            headers.insert(RETRY_AFTER, raw.parse().unwrap());
            retry_after(&headers, now)
        };
        for invalid in [
            "",
            "0",
            "+1",
            "-5",
            "0.5",
            "invalid",
            &httpdate::fmt_http_date(now),
        ] {
            assert_eq!(parse(invalid), None);
        }
        for long in ["601", "9999999999999999999999999999999"] {
            assert_eq!(parse(long), Some(MAX_RETRY));
        }
        assert_eq!(parse("001"), Some(Duration::from_secs(1)));
        assert_eq!(
            parse(&httpdate::fmt_http_date(now + Duration::from_secs(901))),
            Some(MAX_RETRY)
        );
    }
}
