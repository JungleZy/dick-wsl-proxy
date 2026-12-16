//! Transport health of one resolver's direct DoH service. The chain is
//! independent. No query or network I/O runs under the state lock.
use super::{lock, millis};
use std::sync::Mutex;
use std::time::{Duration, Instant};

const FAILURES: u32 = 2;
const COOLDOWN: Duration = Duration::from_secs(30);

#[derive(Default)]
pub(super) struct Circuit(Mutex<State>);

#[derive(Default)]
struct State {
    generation: u64,
    failures: u32,
    mode: Mode,
    skipped: u64,
}

#[derive(Default)]
enum Mode {
    #[default]
    Ready,
    Open(Instant),
    Probing,
}

pub(super) struct Attempt<'a> {
    circuit: &'a Circuit,
    generation: u64,
    probe: bool,
}

impl Circuit {
    /// Ask before waiting for an exchange slot. After the cooldown exactly
    /// one real eligible question tests the route, with no periodic traffic.
    pub(super) fn begin(&self, now: Instant) -> Option<Attempt<'_>> {
        let mut state = lock(&self.0);
        let probe = match state.mode {
            Mode::Ready => false,
            Mode::Open(until) if now >= until => {
                state.mode = Mode::Probing;
                true
            }
            _ => {
                state.skipped += 1;
                return None;
            }
        };
        Some(Attempt {
            circuit: self,
            generation: state.generation,
            probe,
        })
    }

    pub(super) fn report(&self, now: Instant) -> serde_json::Value {
        let state = lock(&self.0);
        let remaining = match state.mode {
            Mode::Open(until) => millis(until.saturating_duration_since(now)),
            _ => 0,
        };
        serde_json::json!({
            "consecutive_failures": state.failures,
            "skipped": state.skipped,
            "retry_after_ms": remaining,
            "open": matches!(state.mode, Mode::Open(_)),
            "probing": matches!(state.mode, Mode::Probing),
        })
    }
}

impl Attempt<'_> {
    /// A queued question must not kick off another exchange after the
    /// previous group of requests opened the circuit.
    pub(super) fn current(&self) -> bool {
        let mut state = lock(&self.circuit.0);
        if self.generation != state.generation {
            state.skipped += 1;
            return false;
        }
        true
    }

    pub(super) fn finish(mut self, success: bool, now: Instant) {
        self.probe = false;
        let mut state = lock(&self.circuit.0);
        if self.generation != state.generation {
            return;
        }
        if success {
            state.failures = 0;
            state.mode = Mode::Ready;
        } else {
            state.failures = state.failures.saturating_add(1);
            if state.failures >= FAILURES {
                state.generation += 1;
                state.mode = Mode::Open(now + COOLDOWN);
            }
        }
    }
}

impl Drop for Attempt<'_> {
    fn drop(&mut self) {
        // No slot available or the worker exited during the probe. Do not
        // classify local saturation as a transport failure or strand the probe.
        if self.probe {
            lock(&self.circuit.0).mode = Mode::Open(Instant::now());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_single_probe_can_reopen_or_restore_the_route_and_old_results_are_ignored() {
        let circuit = Circuit::default();
        let now = Instant::now();
        let late = circuit.begin(now).unwrap();
        let queued = circuit.begin(now).unwrap();
        let old_failure = circuit.begin(now).unwrap();
        circuit.begin(now).unwrap().finish(false, now);
        circuit.begin(now).unwrap().finish(false, now);
        assert!(!queued.current());
        late.finish(true, now);
        assert!(
            circuit
                .begin(now + COOLDOWN - Duration::from_millis(1))
                .is_none()
        );
        let retry = now + COOLDOWN;
        let trial = circuit.begin(retry).unwrap();
        assert!(circuit.begin(retry).is_none());
        assert_eq!(circuit.report(retry)["probing"], true);
        trial.finish(false, retry);
        assert_eq!(circuit.report(retry)["retry_after_ms"], 30_000);
        assert!(circuit.begin(retry).is_none());
        let recovery = retry + COOLDOWN;
        circuit.begin(recovery).unwrap().finish(true, recovery);
        old_failure.finish(false, recovery);
        assert_eq!(circuit.report(recovery)["consecutive_failures"], 0);
        assert_eq!(circuit.report(recovery)["skipped"], 4);
        let first = circuit.begin(recovery).unwrap();
        assert!(circuit.begin(recovery).is_some());
        assert!(first.current());
    }

    #[test]
    fn concurrent_queries_after_cooldown_admit_exactly_one_probe() {
        let circuit = Circuit::default();
        let now = Instant::now();
        for _ in 0..FAILURES {
            circuit.begin(now).unwrap().finish(false, now);
        }
        let retry = now + COOLDOWN;
        std::thread::scope(|scope| {
            let workers: Vec<_> = (0..16)
                .map(|_| scope.spawn(|| circuit.begin(retry)))
                .collect();
            let mut trials: Vec<_> = workers
                .into_iter()
                .filter_map(|worker| worker.join().unwrap())
                .collect();
            assert_eq!(trials.len(), 1);
            assert_eq!(circuit.report(retry)["skipped"], 15);
            trials.pop().unwrap().finish(true, retry);
        });
        assert!(circuit.begin(retry).is_some());
    }

    #[test]
    fn saturation_does_not_count_as_an_outage_and_a_dropped_probe_can_retry() {
        let circuit = Circuit::default();
        let now = Instant::now();
        for _ in 0..4 {
            drop(circuit.begin(now).unwrap());
        }
        assert_eq!(circuit.report(now)["consecutive_failures"], 0);
        circuit.begin(now).unwrap().finish(false, now);
        circuit.begin(now).unwrap().finish(false, now);
        drop(circuit.begin(now + COOLDOWN).unwrap());
        let next = circuit.begin(Instant::now() + COOLDOWN).unwrap();
        assert!(circuit.begin(now + COOLDOWN).is_none());
        next.finish(true, now + COOLDOWN);
        assert_eq!(circuit.report(now + COOLDOWN)["probing"], false);
    }
}
