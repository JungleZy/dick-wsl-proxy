//! Per-environment protection checks. The scheduler never waits for a busy
//! command, a guest call, or another environment's check. A worker commits
//! under the same session lock as stop, after checking ownership again.
use crate::command::Failure;
use crate::controller::{RecoveryRound, SessionHandle, Sessions, WatchRound};
use crate::{desktop_store, host, kernel, protection_lost_message};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle, ScopedJoinHandle};
use std::time::{Duration, Instant};

// Docker creates a bridge before the next network observation can install its
// per-network rules. Keep this short so a new container network is covered in
// a few seconds instead of leaving its first connections in a 20–30 second
// retry window.
const INTERVAL: Duration = Duration::from_secs(3);
const RETRY: Duration = Duration::from_secs(1);
const TICK: Duration = Duration::from_millis(250);

pub(crate) struct ProtectionWatch {
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl ProtectionWatch {
    pub(crate) fn spawn(sessions: Sessions, store: Option<PathBuf>) -> Result<Self, Failure> {
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = Arc::clone(&stop);
        let worker = thread::Builder::new()
            .name("protection-watch".into())
            .spawn(move || supervise(sessions, store.as_deref(), &stopping))
            .map_err(|e| {
                Failure::new(
                    "protection_watch_failed",
                    format!("无法启动保护检查线程（{e}）"),
                )
            })?;
        Ok(Self {
            stop,
            worker: Some(worker),
        })
    }
}

impl Drop for ProtectionWatch {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            worker.thread().unpark();
            let _ = worker.join();
        }
    }
}

fn log(
    store: Option<&Path>,
    level: &str,
    message: &str,
    outcome: Option<&str>,
    target: Option<&str>,
) {
    if let Some(path) = store {
        let _ = desktop_store::append_runtime_log(
            path,
            level,
            "protection",
            message,
            outcome,
            target,
            None,
        );
    } else if level == "error" {
        eprintln!("{message}");
    }
}

enum Check {
    Live(WatchRound),
    Recovery(RecoveryRound),
}

impl Check {
    fn target(&self) -> &str {
        match self {
            Self::Live(round) => round.target(),
            Self::Recovery(round) => &round.plan().target.name,
        }
    }

    fn run(self, handle: SessionHandle, store: Option<&Path>, stop: &AtomicBool) {
        let target = self.target().to_owned();
        let observation = handle.observation();
        if stop.load(Ordering::Acquire) {
            return;
        }
        let (lost, note, block_note) = match self {
            Self::Live(round) => {
                if !handle.lock().watch_is_current(&round) {
                    return;
                }
                let finding = round.observe();
                // Do not discard a completed observation on lock contention.
                // finish_watch rechecks generation, cookie and pending operations.
                let mut session = handle.lock();
                if stop.load(Ordering::Acquire) {
                    return;
                }
                let outcome = session.finish_watch(round, finding);
                let block_note = outcome.block.and_then(|plan| {
                    let bridges = session.block_bridges(&plan);
                    let block = kernel::block(&plan, &bridges);
                    let failed = block.is_err();
                    let mut note = session.record_block(block);
                    if failed {
                        // A failed guest block cannot prove that unknown
                        // Docker bridges are fenced.  Terminate the WSL
                        // distribution as the last fail-closed action.
                        let termination = host::wsl_command(
                            &["--terminate".into(), plan.target.name.clone()],
                            None,
                            Duration::from_secs(30),
                        );
                        if let Some((_, message)) = &mut note {
                            *message = format!(
                                "{message} 已尝试终止目标发行版（结果：{termination:?}）。"
                            );
                        }
                    }
                    note
                });
                (outcome.lost, outcome.note, block_note)
            }
            Self::Recovery(round) => {
                if !round.current() || !round.due() {
                    return;
                }
                let mut session = handle.lock();
                if stop.load(Ordering::Acquire) {
                    return;
                }
                (None, None, session.finish_recovery(round))
            }
        };
        drop(observation);
        // No session lock during SQLite writes.
        if let Some(reason) = lost {
            log(
                store,
                "error",
                &protection_lost_message(&reason),
                Some("recovery_required"),
                Some(&target),
            );
        }
        for (level, message) in [note, block_note].into_iter().flatten() {
            log(store, level, &message, None, Some(&target));
        }
    }
}

#[derive(Default)]
struct Schedule<'a> {
    started: Option<Instant>,
    worker: Option<ScopedJoinHandle<'a, ()>>,
}

impl Schedule<'_> {
    fn due(&self, now: Instant, urgent: impl FnOnce() -> bool) -> bool {
        self.worker.is_none()
            && self.started.is_none_or(|started| {
                let elapsed = now.saturating_duration_since(started);
                elapsed >= INTERVAL || (elapsed >= RETRY && urgent())
            })
    }

    fn reap(&mut self, store: Option<&Path>, scope: &str) {
        if self
            .worker
            .as_ref()
            .is_some_and(|worker| worker.is_finished())
            && let Some(worker) = self.worker.take()
            && worker.join().is_err()
        {
            self.started = None;
            log(
                store,
                "error",
                &format!("环境 {scope} 的保护检查意外停止，将重新检查。"),
                None,
                None,
            );
        }
    }
}

fn supervise(sessions: Sessions, store: Option<&Path>, stop: &AtomicBool) {
    thread::scope(|threads| {
        let mut schedules = BTreeMap::<String, Schedule>::new();
        let mut discovery = Instant::now();
        while !stop.load(Ordering::Acquire) {
            // A failed tick must not disable monitoring of later takeovers.
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let now = Instant::now();
                if now >= discovery {
                    // A newly started daemon owns the journals of a crashed
                    // controller even before the first desktop status request.
                    for recovery in RecoveryRound::all_recorded() {
                        sessions.session(recovery.scope());
                    }
                    discovery = now + INTERVAL;
                }
                for (scope, handle) in sessions.snapshot() {
                    if stop.load(Ordering::Acquire) {
                        break;
                    }
                    let schedule = schedules.entry(scope.clone()).or_default();
                    schedule.reap(store, &scope);
                    let Some(mut session) = handle.try_lock() else {
                        continue;
                    };
                    if !schedule.due(now, || session.needs_early_check()) {
                        continue;
                    }
                    let check = if session.live.is_some() {
                        session.watch_round().map(Check::Live)
                    } else {
                        RecoveryRound::recorded(&scope).map(Check::Recovery)
                    };
                    drop(session);
                    let Some(check) = check else {
                        schedule.started = Some(now);
                        continue;
                    };
                    let target = check.target().to_owned();
                    match thread::Builder::new()
                        .name("protection-check".into())
                        .spawn_scoped(threads, move || check.run(handle, store, stop))
                    {
                        Ok(worker) => {
                            schedule.started = Some(now);
                            schedule.worker = Some(worker);
                        }
                        Err(error) => log(
                            store,
                            "error",
                            &format!("无法启动保护检查（{error}），稍后重试。"),
                            None,
                            Some(&target),
                        ),
                    }
                }
            }));
            if result.is_err() {
                log(
                    store,
                    "error",
                    "保护检查调度意外中断，将重新调度。",
                    None,
                    None,
                );
            }
            thread::park_timeout(TICK);
        }
        // Join every worker, including panicked workers, before releasing
        // the process-wide controller lock.
        for schedule in schedules.values_mut() {
            if let Some(worker) = schedule.worker.take() {
                let _ = worker.join();
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_suspected_restart_shortens_the_interval_without_busy_polling() {
        let now = Instant::now();
        let schedule = Schedule {
            started: Some(now),
            worker: None,
        };
        assert!(!schedule.due(now + TICK, || true));
        assert!(schedule.due(now + RETRY, || true));
        assert!(!schedule.due(now + RETRY, || false));
        assert!(schedule.due(now + INTERVAL, || false));
    }

    #[test]
    fn a_panicked_check_is_reaped_and_retried_before_the_next_interval() {
        thread::scope(|threads| {
            let now = Instant::now();
            let mut schedule = Schedule {
                started: Some(now),
                worker: Some(threads.spawn(|| panic!("simulated observation failure"))),
            };
            assert!(!schedule.due(now + INTERVAL, || true));
            while !schedule.worker.as_ref().unwrap().is_finished() {
                thread::yield_now();
            }
            schedule.reap(None, "test-environment");
            assert!(schedule.due(now, || false));
        });
    }

    #[test]
    fn a_busy_environment_cannot_prevent_other_checks_or_drop_a_result() {
        let registry = Sessions::default();
        let first = registry.session("first");
        let other = registry.session("other");
        let guard = first.lock();
        let snapshot = registry.snapshot();
        assert!(snapshot["first"].try_lock().is_none());
        assert!(snapshot["other"].try_lock().is_some());
        // The capability to commit a result belongs to this environment's
        // handle even when a command acquired it during observation.
        thread::scope(|threads| {
            let delayed =
                threads.spawn(|| snapshot["first"].lock().record_block(Err("test".into())));
            assert!(other.lock().record_block(Err("different".into())).is_some());
            drop(guard);
            assert!(delayed.join().unwrap().is_some());
        });
        assert!(first.lock().record_block(Err("test".into())).is_none());
    }
}
