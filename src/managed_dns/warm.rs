//! Keep two residential DoH connections ready for concurrent A and AAAA
//! lookups. Only a verified, active Hyper-V owner drives this work.
use super::{
    IdlePool, MAX_UPSTREAM_USES, ManagedDns, Message, REUSED_IO_DEADLINE, Resolver, Route,
    UPSTREAM_IDLE, lock,
};
use std::{
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const REFRESH: Duration = Duration::from_secs(38);
const SPACING: Duration = Duration::from_secs(16);
const BACKOFF: Duration = Duration::from_secs(60);
// IN SOA for the DNS root, with no client name, EDNS data or stable identifier.
// The response never reaches a client, cache, alias table or readiness probe.
const ROOT_SOA: &[u8] = &[0, 0, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 6, 0, 1];

#[derive(Default)]
pub(super) struct Stats {
    pub(super) epoch: AtomicU64,
    ready: AtomicU64,
    failed: AtomicU64,
    last_ms: AtomicU64,
}

impl Stats {
    pub(super) fn snapshot(&self) -> serde_json::Value {
        serde_json::json!({
            "ready": self.ready.load(Ordering::Relaxed),
            "failed": self.failed.load(Ordering::Relaxed),
            "last_ms": self.last_ms.load(Ordering::Relaxed),
        })
    }
}

pub(crate) struct VmWarmup<'a> {
    resolver: &'a Arc<Resolver>,
    next: Instant,
    job: Option<JoinHandle<bool>>,
}

impl ManagedDns {
    pub(crate) fn vm_warmup(&self) -> VmWarmup<'_> {
        VmWarmup {
            resolver: &self.resolver,
            next: Instant::now(),
            job: None,
        }
    }
}

impl Drop for VmWarmup<'_> {
    fn drop(&mut self) {
        // Invalidate late results even on an error path. A slow upstream
        // must never hold the owner's guest guard or shutdown loop.
        if let Some(vm) = &self.resolver.vm {
            vm.warm.epoch.fetch_add(1, Ordering::AcqRel);
        }
    }
}

impl VmWarmup<'_> {
    pub(crate) fn tick(&mut self) {
        let now = Instant::now();
        if self.job.as_ref().is_some_and(|j| !j.is_finished()) {
            return;
        }
        if let Some(job) = self.job.take()
            && !job.join().unwrap_or(false)
        {
            self.next = now + BACKOFF;
            return;
        }
        if now < self.next {
            return;
        }
        let r = self.resolver;
        let Some(vm) = &r.vm else { return };
        let epoch = vm.warm.epoch.load(Ordering::Acquire);
        if !r.can_warm(epoch) || r.chain_slots.busy() != 0 || !r.upstreams.needs_warmup(now) {
            return;
        }

        let resolver = Arc::clone(r);
        self.next = now + SPACING;
        self.job = thread::Builder::new()
            .name("vm-doh-warmup".into())
            .spawn(move || resolver.warm_one(epoch))
            .ok();
    }
}

impl<T> IdlePool<T> {
    fn needs_warmup(&self, now: Instant) -> bool {
        let idle = lock(&self.idle);
        idle.len() < 2 || now.saturating_duration_since(idle[idle.len() - 2].1) >= REFRESH
    }

    /// Leave the newest connection available to a foreground request.
    /// If there is no second connection, dial one on the same chain.
    fn spare(&self, now: Instant) -> Option<T> {
        let mut idle = lock(&self.idle);
        idle.retain(|(_, since)| now.saturating_duration_since(*since) < UPSTREAM_IDLE);
        let index = idle.len().checked_sub(2)?;
        Some(idle.remove(index).0)
    }
}

fn valid_reply(wire: &[u8]) -> bool {
    Message::query(ROOT_SOA)
        .and_then(|q| Message::response(wire, &q))
        .is_ok_and(|m| {
            m.flags & 0x020f == 0
                && m.answers
                    .iter()
                    .any(|r| r.name.is_empty() && r.kind == 6 && r.class == 1)
        })
}

impl Resolver {
    fn can_warm(&self, epoch: u64) -> bool {
        epoch != 0
            && self.vm.as_ref().is_some_and(|vm| {
                !vm.rechecking.load(Ordering::Acquire)
                    && vm.warm.epoch.load(Ordering::Acquire) == epoch
                    && self.policy.residential_open()
            })
    }

    fn warm_one(&self, epoch: u64) -> bool {
        let Some(vm) = &self.vm else { return true };
        let Some(_slot) = self.chain_slots.take_if_idle() else {
            return true;
        };
        let start = Instant::now();
        if !self.can_warm(epoch) || !self.upstreams.needs_warmup(start) {
            return true;
        }

        // Only this VM's residential pool and configured upstream are reachable.
        // Do not route by name or issue a direct request on any failure.
        let result = (|| {
            let spare = self
                .upstreams
                .spare(start)
                .filter(|u| u.uses + 1 < MAX_UPSTREAM_USES);
            let mut upstream = match spare {
                Some(upstream) => upstream,
                None => self.connect_upstream(Route::Chain).ok()?,
            };
            if !self.can_warm(epoch) {
                return None;
            }
            self.require_question(vm, "").ok()?;
            let response = upstream
                .post(self.tls_name(Route::Chain), ROOT_SOA, REUSED_IO_DEADLINE)
                .ok()?;
            if !upstream.reusable(&response) || !valid_reply(&response.body) {
                return None;
            }
            // Check the epoch under the same lock used to clear the pool on
            // quarantine. An old socket cannot be published after that clear.
            self.upstreams
                .put_if(upstream, Instant::now(), || self.can_warm(epoch))
                .then_some(())
        })();
        if !self.can_warm(epoch) {
            return true;
        }
        let ok = result.is_some();
        let count = if ok { &vm.warm.ready } else { &vm.warm.failed };
        count.fetch_add(1, Ordering::Relaxed);
        vm.warm
            .last_ms
            .store(super::millis(start.elapsed()), Ordering::Relaxed);
        ok
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{loopback::Server, managed_dns::tests::policy_via};
    use std::sync::{atomic::AtomicUsize, mpsc};

    fn epoch(r: &Resolver) -> u64 {
        r.vm.as_ref().unwrap().warm.epoch.load(Ordering::Acquire)
    }

    #[test]
    fn root_soa_contains_no_user_name_and_requires_a_complete_matching_answer() {
        let q = Message::query(ROOT_SOA).unwrap();
        assert!(q.question.name.is_empty());
        assert_eq!((q.question.kind, q.question.class), (6, 1));
        let mut reply = ROOT_SOA.to_vec();
        reply[2] = 0x81;
        assert!(!valid_reply(&reply));
        reply[7] = 1;
        reply.extend_from_slice(&[0, 0, 6, 0, 1, 0, 0, 0, 60, 0, 22]);
        reply.extend_from_slice(&[0; 22]);
        assert!(valid_reply(&reply));
        for (index, mask) in [(0, 1), (2, 2), (3, 2), (14, 1), (19, 1)] {
            let mut bad = reply.clone();
            bad[index] ^= mask;
            assert!(!valid_reply(&bad));
        }
        assert!(!valid_reply(&reply[..reply.len() - 1]));
    }

    #[test]
    fn maintenance_preserves_newest_and_never_extends_an_expired_connection() {
        let pool = IdlePool::new();
        let start = Instant::now();
        assert!(pool.needs_warmup(start));
        pool.put(1, start);
        assert_eq!(pool.spare(start), None);
        pool.put(2, start + SPACING);
        assert!(!pool.needs_warmup(start + SPACING));
        assert!(pool.needs_warmup(start + REFRESH));
        assert_eq!(pool.spare(start + REFRESH), Some(1));
        assert_eq!(pool.take(start + REFRESH).unwrap().0, 2);
        pool.put(3, start);
        pool.put(4, start + SPACING);
        assert_eq!(pool.spare(start + UPSTREAM_IDLE), None);
        assert_eq!(pool.take(start + UPSTREAM_IDLE).unwrap().0, 4);
        assert!(pool.take(start + UPSTREAM_IDLE).is_none());
    }

    #[test]
    fn only_activated_vm_may_warm_and_late_results_cannot_cross_a_pause_or_stop() {
        let policy = policy_via("127.0.0.1:19", false);
        let wsl = ManagedDns::new(policy.clone()).unwrap();
        assert!(!wsl.resolver.can_warm(1));
        let dns = ManagedDns::for_vm(policy.clone(), &std::env::temp_dir()).unwrap();
        let r = &dns.resolver;
        assert!(!r.can_warm(epoch(r)));
        dns.vm_rechecking(false);
        let active = epoch(r);
        assert!(r.can_warm(active));
        dns.vm_rechecking(true);
        assert!(!r.can_warm(epoch(r)));
        dns.vm_rechecking(false);
        let pool = IdlePool::new();
        assert!(!pool.put_if(1, Instant::now(), || r.can_warm(active)));
        assert!(pool.take(Instant::now()).is_none());
        let restored = epoch(r);
        assert!(r.can_warm(restored));
        drop(dns.vm_warmup());
        assert!(!r.can_warm(restored));
        policy.stop_dialing();
        assert!(!r.can_warm(epoch(r)));
    }

    #[test]
    fn failed_warmup_uses_only_the_proxy_and_never_satisfies_a_probe_or_populates_cache() {
        let count = Arc::new(AtomicUsize::new(0));
        let accepted = count.clone();
        let server = Server::start(move |_| {
            accepted.fetch_add(1, Ordering::Relaxed);
        });
        let policy = policy_via(&server.address().to_string(), false);
        let dns = ManagedDns::for_vm(policy.clone(), &std::env::temp_dir()).unwrap();
        dns.vm_rechecking(false);
        dns.arm_probe("wpl-check.example.com").unwrap();
        let r = &dns.resolver;
        let held = r.chain_slots.acquire().unwrap();
        assert!(r.warm_one(epoch(r)));
        assert_eq!(count.load(Ordering::Relaxed), 0);
        drop(held);
        assert!(!r.warm_one(epoch(r)));
        assert_eq!(count.load(Ordering::Relaxed), 1);
        assert_eq!(r.chain_slots.busy(), 0);
        assert!(!dns.probe_seen());
        let stats = dns.vm_isolation().unwrap();
        assert_eq!(stats["warmup"]["failed"], 1);
        for name in ["allowlist", "chain", "chain_ok", "failed", "denied_direct"] {
            assert_eq!(stats[name], 0);
        }
        for name in [
            "cache_entries",
            "idle_chain",
            "idle_direct",
            "upstream_asks",
        ] {
            assert_eq!(dns.report()[name], 0);
        }
        dns.vm_rechecking(true);
        assert!(r.warm_one(epoch(r)));
        dns.vm_rechecking(false);
        policy.stop_dialing();
        assert!(r.warm_one(epoch(r)));
        assert_eq!(count.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn one_worker_per_owner_and_failure_backs_off_without_blocking_foreground() {
        let (started, wait) = mpsc::channel();
        let (release, gate) = mpsc::channel();
        let gate = std::sync::Mutex::new(gate);
        let server = Server::start(move |_| {
            let _ = started.send(());
            let _ = gate.lock().unwrap().recv_timeout(Duration::from_secs(5));
        });
        let policy = policy_via(&server.address().to_string(), false);
        let dns = ManagedDns::for_vm(policy, &std::env::temp_dir()).unwrap();
        let mut keeper = dns.vm_warmup();
        keeper.tick();
        assert!(keeper.job.is_none());
        dns.vm_rechecking(false);
        keeper.tick();
        wait.recv_timeout(Duration::from_secs(3)).unwrap();
        let slot = dns.resolver.chain_slots.acquire().unwrap();
        assert_eq!(dns.resolver.chain_slots.busy(), 2);
        drop(slot);
        keeper.next = Instant::now();
        keeper.tick();
        assert!(wait.try_recv().is_err());
        release.send(()).unwrap();
        let until = Instant::now() + Duration::from_secs(3);
        while !keeper.job.as_ref().unwrap().is_finished() {
            assert!(Instant::now() < until);
            thread::sleep(Duration::from_millis(2));
        }
        let at = Instant::now();
        keeper.tick();
        assert!(keeper.job.is_none() && keeper.next >= at + BACKOFF);
        keeper.tick();
        assert!(keeper.job.is_none());
    }
}
