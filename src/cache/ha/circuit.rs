//! Admission for new cache operations. In-flight work and lease cleanup keep their own deadlines.
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use tokio::time::Instant;
use tracing::{info, warn};

const THRESHOLD: u8 = 3;
const COOLDOWN: Duration = Duration::from_secs(10);

pub(super) struct Circuit {
    name: &'static str,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    generation: u64,
    failures: u8,
    retry_at: Option<Instant>,
    probing: bool,
}

impl State {
    fn blocked(&self) -> bool {
        self.probing || self.retry_at.is_some_and(|at| Instant::now() < at)
    }
}

impl Circuit {
    pub(super) fn new(name: &'static str) -> Arc<Self> {
        Arc::new(Self {
            name,
            state: Mutex::default(),
        })
    }

    pub(super) fn blocked(&self) -> bool {
        self.state.lock().unwrap().blocked()
    }

    pub(super) fn admit(self: &Arc<Self>) -> Option<Attempt> {
        let mut state = self.state.lock().unwrap();
        if state.blocked() {
            return None;
        }
        state.probing = state.retry_at.is_some();
        Some(Attempt {
            circuit: self.clone(),
            generation: state.generation,
            probe: state.probing,
        })
    }
}

pub(super) struct Attempt {
    circuit: Arc<Circuit>,
    generation: u64,
    probe: bool,
}

impl Attempt {
    pub(super) fn finish(mut self, success: bool) {
        let mut state = self.circuit.state.lock().unwrap();
        // Late results from before the outage must not interfere with a probe.
        if self.generation != state.generation {
            return;
        }
        state.probing = false;
        self.probe = false;
        if success {
            state.failures = 0;
            if state.retry_at.take().is_some() {
                info!(circuit = self.circuit.name, "cache circuit recovered");
            }
        } else {
            state.failures += 1;
            if state.retry_at.is_some() || state.failures >= THRESHOLD {
                state.generation += 1;
                state.failures = 0;
                state.retry_at = Some(Instant::now() + COOLDOWN);
                warn!(
                    circuit = self.circuit.name,
                    cooldown_s = COOLDOWN.as_secs(),
                    "cache circuit opened"
                );
            }
        }
    }
}

impl Drop for Attempt {
    fn drop(&mut self) {
        // A cancelled request says nothing about backend health. Let another probe through.
        if self.probe {
            self.circuit.state.lock().unwrap().probing = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn only_one_probe_and_stale_results_cannot_close_the_circuit() {
        let circuit = Circuit::new("test");
        let late = circuit.admit().unwrap();
        for _ in 0..THRESHOLD {
            circuit.admit().unwrap().finish(false);
        }
        assert!(circuit.admit().is_none());
        tokio::time::advance(COOLDOWN).await;
        let probe = circuit.admit().unwrap();
        late.finish(true);
        assert!(circuit.admit().is_none());
        drop(probe);
        circuit.admit().unwrap().finish(false);
        assert!(circuit.blocked());
        tokio::time::advance(COOLDOWN).await;
        circuit.admit().unwrap().finish(true);
        let _first = circuit.admit().unwrap();
        assert!(circuit.admit().is_some());
    }

    #[test]
    fn success_resets_only_its_own_failure_streak() {
        let reads = Circuit::new("read");
        let writes = Circuit::new("write");
        for _ in 0..THRESHOLD {
            reads.admit().unwrap().finish(false);
            reads.admit().unwrap().finish(true);
            writes.admit().unwrap().finish(false);
        }
        assert!(!reads.blocked());
        assert!(writes.blocked());
    }
}
