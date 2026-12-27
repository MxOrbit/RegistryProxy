use std::sync::Mutex;
use std::time::{Duration, Instant};

use tracing::warn;

pub(super) enum Reason {
    InvalidHost,
    NoBridgeGroup,
    Target,
    Bridge,
    BridgeOrigin,
    Authentication,
    Origin,
}

#[derive(Default)]
struct Counter {
    total: u64,
    last_log: Option<Instant>,
}

impl Counter {
    fn record(&mut self, now: Instant) -> Option<u64> {
        self.total = self.total.saturating_add(1);
        if self
            .last_log
            .is_some_and(|last| now.duration_since(last) < Duration::from_secs(60))
        {
            return None;
        }
        self.last_log = Some(now);
        Some(self.total)
    }
}

impl Reason {
    fn bucket(&self) -> (&'static str, &'static Mutex<Counter>) {
        static INVALID: Mutex<Counter> = new_counter();
        static NO_GROUP: Mutex<Counter> = new_counter();
        static TARGET: Mutex<Counter> = new_counter();
        static BRIDGE: Mutex<Counter> = new_counter();
        static BRIDGE_ORIGIN: Mutex<Counter> = new_counter();
        static AUTH: Mutex<Counter> = new_counter();
        static ORIGIN: Mutex<Counter> = new_counter();
        match self {
            Self::InvalidHost => ("invalid_registry_host", &INVALID),
            Self::NoBridgeGroup => ("no_matching_bridge_group", &NO_GROUP),
            Self::Target => ("target_not_allowed", &TARGET),
            Self::Bridge => ("bridge_unsupported", &BRIDGE),
            Self::BridgeOrigin => ("bridge_origin_denied", &BRIDGE_ORIGIN),
            Self::Authentication => ("upstream_auth_denied", &AUTH),
            Self::Origin => ("upstream_denied", &ORIGIN),
        }
    }

    pub(super) fn record(self) {
        let (reason, counter) = self.bucket();
        let total = counter.lock().unwrap().record(Instant::now());
        if let Some(total) = total {
            warn!(status = 403, reason, total, "registry access denied");
        }
    }
}

const fn new_counter() -> Mutex<Counter> {
    Mutex::new(Counter {
        total: 0,
        last_log: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_suppressed_denials_without_extending_window() {
        let mut counter = Counter::default();
        let now = Instant::now();
        assert_eq!(counter.record(now), Some(1));
        assert_eq!(counter.record(now + Duration::from_secs(59)), None);
        assert_eq!(counter.record(now + Duration::from_secs(60)), Some(3));
        assert!(!std::ptr::eq(
            Reason::Bridge.bucket().1,
            Reason::Origin.bucket().1
        ));
    }
}
