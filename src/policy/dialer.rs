//! An authenticated residential proxy -> destination, with a small pool of
//! tunnels ready at the residential proxy. The runtime can open the residential
//! transport directly when its probe succeeds, or through the configured first
//! hop otherwise. A pooled SOCKS5 tunnel is
//! already authenticated and only needs its CONNECT, which saves the
//! transport and residential method and authentication round trips of a fresh
//! chain. An HTTP proxy takes the credentials with every CONNECT.
use super::http_connect;
use super::{
    AuthPacket, SETUP_TIMEOUT, WipedBytes, connect_reply, connect_request, connect_residential,
    expect, receive, remaining, send,
};
use crate::credential::Endpoint;
use crate::credential::{Protocol, Residential};
use std::collections::VecDeque;
use std::io;
use std::net::ToSocketAddrs;
use std::net::{SocketAddr, SocketAddrV4, TcpStream};
use std::sync::atomic::AtomicU8;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// Which transport carries the connection to the residential proxy for this
/// takeover. A successful direct probe fixes the direct path for this
/// takeover, otherwise the first-hop path is used.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ResidentialPath {
    FirstHop,
    Direct,
}

impl ResidentialPath {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::FirstHop => "first_hop",
            Self::Direct => "direct",
        }
    }
}

const PATH_FIRST_HOP: u8 = 0;
const PATH_DIRECT: u8 = 1;

/// Pool settings. A policy's pool is always adaptive: the ceiling follows
/// the largest recent burst of chain requests up to `AUTO_MAX`, and the
/// demand window follows how far apart episodes of activity usually are.
/// Tests fix either value (a `max` of 0 turns the pool off).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct PoolSettings {
    pub(super) max: Option<usize>,
    pub(super) demand_window: Option<Duration>,
}

impl PoolSettings {
    pub(super) const ADAPTIVE: Self = Self {
        max: None,
        demand_window: None,
    };
}

/// The settings a policy's dialer runs with. Unit tests that build a policy
/// exercise exact handshake sequences, so the pool stays off for them; the
/// pool's own tests build a dialer directly.
pub(super) fn effective(settings: PoolSettings) -> PoolSettings {
    if cfg!(test) {
        PoolSettings {
            max: Some(0),
            ..settings
        }
    } else {
        settings
    }
}

/// Hard ceiling of an adaptive pool, a guard against runaway growth.
pub(super) const AUTO_MAX: usize = 64;
/// An adaptive demand window stays between these.
const AUTO_DEMAND_MIN: Duration = Duration::from_secs(60);
const AUTO_DEMAND_MAX: Duration = Duration::from_secs(900);
/// A quiet spell longer than this separates two episodes of activity; the
/// lengths of those spells set an adaptive demand window.
const EPISODE_GAP: Duration = Duration::from_secs(5);
/// Episode gaps remembered for the adaptive demand window.
const GAP_HISTORY: usize = 16;

const POOL_MIN: usize = 2;
/// Chain requests this close together count as one burst.
const BURST_WINDOW: Duration = Duration::from_secs(3);
/// A pooled tunnel is closed after at most this long unused. Proxies drop
/// sessions that stay quiet after authentication on their own schedule, so
/// the limit shrinks to 80% of the shortest idle time at which the chain
/// was seen to close one, but never below `MIN_POOL_IDLE`. Only a tunnel
/// found closed while it sat in the pool counts (decision 30).
const POOL_IDLE: Duration = Duration::from_secs(20);
const MIN_POOL_IDLE: Duration = Duration::from_secs(2);
/// A learned idle limit returns to `POOL_IDLE` once this long has passed
/// without another tunnel closing while pooled: a one-off batch close (the
/// first hop restarting) must not shorten every later tunnel's life for the
/// rest of the takeover (decision 30).
const IDLE_RECOVERY: Duration = Duration::from_secs(600);
/// How long a pipelined CONNECT waits for its first reply byte while
/// pipelining has not yet worked on this takeover (decision 22). A proxy
/// that drops the CONNECT read with the credentials and hangs would
/// otherwise hold the first chain for the full setup deadline, longer than
/// the readiness DNS probe waits. A slow target misjudged here only turns
/// pipelining off for this takeover.
const UNPROVEN_REPLY_WAIT: Duration = Duration::from_secs(4);
/// Give a quiet pooled tunnel a bounded chance to start answering. Once
/// the reply starts, its remaining bytes get the usual setup deadline.
const POOLED_REPLY_WAIT: Duration = Duration::from_secs(4);

/// How a residential handshake failed: refused or broken for real, or in a
/// way that only shows the proxy could not take pipelined requests.
pub(super) enum Setup {
    Failed(String),
    Incompatible(String),
    /// Pipelined: authentication was accepted, but not one byte came back
    /// for the CONNECT sent behind it. Either the target cannot be reached,
    /// or the proxy dropped the CONNECT it read together with the credentials.
    Unanswered(String),
    /// Pipelined: the authentication reply refused the credentials. Either
    /// they are wrong, or the proxy cannot parse credentials that arrive
    /// together with the CONNECT behind them.
    Rejected(String),
}

impl Setup {
    fn into_message(self) -> String {
        match self {
            Self::Failed(message)
            | Self::Incompatible(message)
            | Self::Unanswered(message)
            | Self::Rejected(message) => message,
        }
    }
}

/// How a CONNECT on a pooled tunnel failed.
enum PooledFailure {
    /// The tunnel could not even take the request: it closed while pooled.
    Closed,
    /// Sent, then no reply byte before the deadline, or the tunnel closed
    /// first. A slow or unreachable target, or a proxy that closes on a
    /// CONNECT it cannot complete, looks the same as a tunnel the chain had
    /// closed, so this teaches the idle limit nothing (decision 30).
    Unanswered,
    /// The proxy answered: refused, or with a malformed reply.
    Failed(String),
}

struct Pooled {
    id: u64,
    stream: TcpStream,
    since: Instant,
}

/// The idle limit and when a tunnel last closed while pooled.
struct IdleLimit {
    limit: Duration,
    last_close: Option<Instant>,
}

impl IdleLimit {
    /// Back to `POOL_IDLE` once `IDLE_RECOVERY` passed without a close.
    fn recover(&mut self, now: Instant) {
        if self
            .last_close
            .is_some_and(|at| now.saturating_duration_since(at) >= IDLE_RECOVERY)
        {
            self.limit = POOL_IDLE;
            self.last_close = None;
        }
    }
}

pub(super) struct Dialer {
    first_hop: SocketAddrV4,
    residential: Residential,
    /// Selected once before a managed runtime starts forwarding. Keeping the
    /// path fixed for the takeover avoids changing the observed source route
    /// halfway through a session when either network path briefly flaps.
    path: AtomicU8,
    /// Whether residential handshakes still send authentication and CONNECT
    /// in one write. Cleared for the rest of this takeover the first time the
    /// proxy cannot follow that.
    pub(super) pipeline: AtomicBool,
    /// Set once a pipelined CONNECT has been answered on this takeover. From
    /// then on an unanswered one is the target's failure, not the proxy's.
    pipeline_proven: AtomicBool,
    /// Upper bound on the pool; 0 disables it.
    max: usize,
    adaptive_max: bool,
    /// A fixed demand window, or `None` to learn it from `gaps`.
    fixed_demand: Option<Duration>,
    /// Recent quiet spells between episodes of activity, newest last.
    gaps: Mutex<VecDeque<Duration>>,
    pool: Mutex<Vec<Pooled>>,
    next_id: AtomicUsize,
    in_flight: AtomicUsize,
    /// Background threads still watching a pooled tunnel for its idle limit.
    watching: AtomicUsize,
    /// When chains were asked for recently, oldest first.
    demand: Mutex<VecDeque<Instant>>,
    closed: AtomicBool,
    /// The current idle limit; see `POOL_IDLE`.
    idle_limit: Mutex<IdleLimit>,
    stats: Stats,
}

/// What the pool did, for the status report.
#[derive(Default)]
struct Stats {
    hits: AtomicU64,
    fresh: AtomicU64,
    /// Chains asked for by name (fake-ip) rather than by address.
    by_name: AtomicU64,
    /// Pooled tunnels found closed, talking or too old when taken.
    discarded: AtomicU64,
    /// Pooled tunnels found closed when their CONNECT was sent.
    stale_on_connect: AtomicU64,
    /// Pooled tunnels whose CONNECT went unanswered; a fresh chain followed.
    unanswered_on_connect: AtomicU64,
    /// Fresh chains asked again step by step because a pipelined CONNECT
    /// went unanswered before pipelining had ever worked.
    unanswered_retries: AtomicU64,
    /// Fresh chains asked again step by step because the proxy refused the
    /// credentials sent together with their CONNECT.
    rejected_retries: AtomicU64,
    prepared: AtomicU64,
    prepare_failures: AtomicU64,
    last_prepare_error: Mutex<Option<String>>,
    /// How long recently used and discarded tunnels had been idle, newest last.
    hit_ages_ms: Mutex<VecDeque<u64>>,
    discard_ages_ms: Mutex<VecDeque<u64>>,
}

fn remember(ages: &Mutex<VecDeque<u64>>, age: Duration) {
    let mut ages = ages.lock().unwrap_or_else(|e| e.into_inner());
    if ages.len() == 16 {
        ages.pop_front();
    }
    ages.push_back(u64::try_from(age.as_millis()).unwrap_or(u64::MAX));
}

impl Dialer {
    pub(super) fn new(
        first_hop: SocketAddrV4,
        residential: Residential,
        settings: PoolSettings,
    ) -> Self {
        Self {
            first_hop,
            residential,
            path: AtomicU8::new(PATH_FIRST_HOP),
            pipeline: AtomicBool::new(true),
            pipeline_proven: AtomicBool::new(false),
            max: settings.max.unwrap_or(AUTO_MAX),
            adaptive_max: settings.max.is_none(),
            fixed_demand: settings.demand_window,
            gaps: Mutex::new(VecDeque::new()),
            pool: Mutex::new(Vec::new()),
            next_id: AtomicUsize::new(0),
            in_flight: AtomicUsize::new(0),
            watching: AtomicUsize::new(0),
            demand: Mutex::new(VecDeque::new()),
            closed: AtomicBool::new(false),
            idle_limit: Mutex::new(IdleLimit {
                limit: POOL_IDLE,
                last_close: None,
            }),
            stats: Stats::default(),
        }
    }

    pub(super) fn report(&self) -> serde_json::Value {
        let ages = |ages: &Mutex<VecDeque<u64>>| {
            ages.lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .copied()
                .collect::<Vec<_>>()
        };
        let count = |value: &AtomicU64| value.load(Ordering::Relaxed);
        serde_json::json!({
            "pooled": self.pool.lock().unwrap_or_else(|e| e.into_inner()).len(),
            "target": self.target(Instant::now()),
            "max": self.max,
            "max_adaptive": self.adaptive_max,
            "demand_window_seconds": self.demand_window().as_secs(),
            "demand_window_adaptive": self.fixed_demand.is_none(),
            "episode_gaps_s": self
                .gaps
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .map(|gap| gap.as_secs())
                .collect::<Vec<_>>(),
            "protocol": self.residential.protocol().as_str(),
            "path": self.path().as_str(),
            "pipelined": self.pipeline.load(Ordering::Relaxed),
            "idle_limit_ms": u64::try_from(self.idle_limit().as_millis()).unwrap_or(u64::MAX),
            "hits": count(&self.stats.hits),
            "fresh": count(&self.stats.fresh),
            "by_name": count(&self.stats.by_name),
            "discarded": count(&self.stats.discarded),
            "stale_on_connect": count(&self.stats.stale_on_connect),
            "unanswered_on_connect": count(&self.stats.unanswered_on_connect),
            "unanswered_retries": count(&self.stats.unanswered_retries),
            "rejected_retries": count(&self.stats.rejected_retries),
            "prepared": count(&self.stats.prepared),
            "prepare_failures": count(&self.stats.prepare_failures),
            "last_prepare_error": *self.stats.last_prepare_error.lock().unwrap_or_else(|e| e.into_inner()),
            "hit_idle_ms": ages(&self.stats.hit_ages_ms),
            "discard_idle_ms": ages(&self.stats.discard_ages_ms),
        })
    }

    /// Drops every pooled tunnel; tunnels still being built are dropped when
    /// they finish. Called when the policy is dropped.
    pub(super) fn close(&self) {
        self.closed.store(true, Ordering::Release);
        self.pool.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }

    pub(super) fn ensure_open(&self) -> Result<(), String> {
        if self.closed.load(Ordering::Acquire) {
            Err("residential_dialer_closed".into())
        } else {
            Ok(())
        }
    }

    pub(super) fn path(&self) -> ResidentialPath {
        match self.path.load(Ordering::Acquire) {
            PATH_DIRECT => ResidentialPath::Direct,
            _ => ResidentialPath::FirstHop,
        }
    }

    /// Switches this dialer to direct residential connections. Any tunnel
    /// prepared before the selection is discarded so a takeover cannot reuse a
    /// first-hop stream after the direct probe succeeds.
    pub(super) fn use_direct(&self) {
        self.path.store(PATH_DIRECT, Ordering::Release);
        self.pool.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }

    /// A chain to `dest`: on a pooled tunnel when one is alive, otherwise a
    /// fresh one. A silent pooled tunnel cannot spend the fresh setup budget.
    pub(super) fn chain(self: &Arc<Self>, target: &ChainTarget) -> Result<TcpStream, String> {
        self.ensure_open()?;
        self.chain_with_pooled_timeout(target, SETUP_TIMEOUT)
    }

    fn chain_with_pooled_timeout(
        self: &Arc<Self>,
        target: &ChainTarget,
        pooled_timeout: Duration,
    ) -> Result<TcpStream, String> {
        self.record_demand(Instant::now());
        if matches!(target, ChainTarget::Name(..)) {
            self.stats.by_name.fetch_add(1, Ordering::Relaxed);
        }
        let pooled = self.take();
        self.refill();
        if let Some((mut stream, idle)) = pooled {
            let deadline = Instant::now() + pooled_timeout;
            match pooled_connect(&mut stream, target, &self.residential, deadline) {
                Ok(()) => {
                    self.stats.hits.fetch_add(1, Ordering::Relaxed);
                    return finish(stream);
                }
                Err(PooledFailure::Failed(message)) => return Err(message),
                // The tunnel went stale while pooled: build a fresh chain.
                Err(PooledFailure::Closed) => {
                    self.stats.stale_on_connect.fetch_add(1, Ordering::Relaxed);
                    self.closed_after(idle);
                }
                // Maybe the target, maybe the tunnel: try a fresh chain, but
                // learn nothing from it.
                Err(PooledFailure::Unanswered) => {
                    self.stats
                        .unanswered_on_connect
                        .fetch_add(1, Ordering::Relaxed);
                }
            }
        }
        self.stats.fresh.fetch_add(1, Ordering::Relaxed);
        self.fresh(target, Instant::now() + SETUP_TIMEOUT)
            .and_then(finish)
    }

    fn fresh(&self, target: &ChainTarget, deadline: Instant) -> Result<TcpStream, String> {
        if self.residential.protocol() == Protocol::Http {
            let mut stream = self.open_residential(deadline)?;
            http_connect::connect(&mut stream, target, &self.residential, deadline)
                .map_err(|refusal| refusal.message())?;
            return Ok(stream);
        }
        let pipelined = self.pipeline.load(Ordering::Relaxed);
        let mut stream = self.open_residential(deadline)?;
        match self.residential_connect(&mut stream, target, deadline, pipelined) {
            Ok(()) => {
                if pipelined {
                    self.pipeline_proven.store(true, Ordering::Relaxed);
                }
                Ok(stream)
            }
            Err(Setup::Incompatible(_)) if pipelined => {
                self.pipeline.store(false, Ordering::Relaxed);
                let mut stream = self.open_residential(deadline)?;
                self.residential_connect(&mut stream, target, deadline, false)
                    .map_err(Setup::into_message)?;
                Ok(stream)
            }
            // Until a pipelined CONNECT has worked, an unanswered one may be
            // a proxy that drops what follows the credentials; then every
            // pipelined chain would hang until its deadline. Ask once more
            // step by step, with a deadline of its own since the first one
            // may be spent, and stop pipelining only if that is answered: a
            // target that cannot be reached fails both ways and changes
            // nothing.
            Err(Setup::Unanswered(message))
                if pipelined && !self.pipeline_proven.load(Ordering::Relaxed) =>
            {
                self.stats
                    .unanswered_retries
                    .fetch_add(1, Ordering::Relaxed);
                let deadline = Instant::now() + SETUP_TIMEOUT;
                let mut stream = self
                    .open_residential(deadline)
                    .map_err(|_| message.clone())?;
                self.residential_connect(&mut stream, target, deadline, false)
                    .map_err(|_| message)?;
                self.pipeline.store(false, Ordering::Relaxed);
                Ok(stream)
            }
            // Some proxies refuse credentials that arrive in the same read as
            // the CONNECT behind them, and accept the same ones step by step.
            // Whether both land in one read depends on how the first hop
            // relays them, so this is asked again even after pipelining has
            // worked. The refusal comes back within one round trip, so the
            // same deadline covers the retry. Pipelining stops only if the
            // retry is accepted: wrong credentials fail both ways and change
            // nothing.
            Err(Setup::Rejected(_)) if pipelined => {
                self.stats.rejected_retries.fetch_add(1, Ordering::Relaxed);
                let mut stream = self.open_residential(deadline)?;
                self.residential_connect(&mut stream, target, deadline, false)
                    .map_err(Setup::into_message)?;
                self.pipeline.store(false, Ordering::Relaxed);
                Ok(stream)
            }
            Err(error) => Err(error.into_message()),
        }
    }

    /// The newest pooled tunnel that is still open and not past its idle
    /// limit, with how long it had been idle.
    fn take(&self) -> Option<(TcpStream, Duration)> {
        let mut pool = self.pool.lock().unwrap_or_else(|e| e.into_inner());
        while let Some(entry) = pool.pop() {
            let idle = entry.since.elapsed();
            if idle >= self.idle_limit() {
                self.stats.discarded.fetch_add(1, Ordering::Relaxed);
                remember(&self.stats.discard_ages_ms, idle);
                continue;
            }
            if alive(&entry.stream) {
                remember(&self.stats.hit_ages_ms, idle);
                return Some((entry.stream, idle));
            }
            self.stats.discarded.fetch_add(1, Ordering::Relaxed);
            remember(&self.stats.discard_ages_ms, idle);
            self.closed_after(idle);
        }
        None
    }

    fn idle_limit(&self) -> Duration {
        self.idle_limit_at(Instant::now())
    }

    fn idle_limit_at(&self, now: Instant) -> Duration {
        let mut idle = self.idle_limit.lock().unwrap_or_else(|e| e.into_inner());
        idle.recover(now);
        idle.limit
    }

    /// The chain closed a tunnel that had been idle for `idle` while it sat
    /// in the pool: keep later tunnels well inside that.
    fn closed_after(&self, idle: Duration) {
        self.closed_after_at(idle, Instant::now());
    }

    fn closed_after_at(&self, idle: Duration, now: Instant) {
        let mut learned = self.idle_limit.lock().unwrap_or_else(|e| e.into_inner());
        learned.recover(now);
        learned.limit = learned.limit.min(idle.mul_f64(0.8).max(MIN_POOL_IDLE));
        learned.last_close = Some(now);
    }

    /// Starts background dials until pooled plus in-flight tunnels reach the
    /// target, while chains are still being asked for.
    fn refill(self: &Arc<Self>) {
        let target = self.target(Instant::now());
        if target == 0 || self.closed.load(Ordering::Acquire) {
            return;
        }
        let pooled = self.pool.lock().unwrap_or_else(|e| e.into_inner()).len();
        loop {
            let in_flight = self.in_flight.load(Ordering::Acquire);
            if pooled + in_flight >= target {
                return;
            }
            if self
                .in_flight
                .compare_exchange(
                    in_flight,
                    in_flight + 1,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .is_err()
            {
                continue;
            }
            let dialer = Arc::clone(self);
            let spawned = thread::Builder::new()
                .name("chain-pool".into())
                .spawn(move || dialer.prepare());
            if spawned.is_err() {
                self.in_flight.fetch_sub(1, Ordering::AcqRel);
                return;
            }
        }
    }

    fn record_demand(&self, now: Instant) {
        let keep = self.fixed_demand.unwrap_or(AUTO_DEMAND_MAX);
        let mut demand = self.demand.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(previous) = demand.back() {
            let gap = now.saturating_duration_since(*previous);
            if gap >= EPISODE_GAP {
                let mut gaps = self.gaps.lock().unwrap_or_else(|e| e.into_inner());
                if gaps.len() == GAP_HISTORY {
                    gaps.pop_front();
                }
                gaps.push_back(gap);
            }
        }
        while demand
            .front()
            .is_some_and(|at| now.saturating_duration_since(*at) >= keep)
        {
            demand.pop_front();
        }
        // Enough history to see the largest burst the pool can follow.
        if demand.len() >= 1024 {
            demand.pop_front();
        }
        demand.push_back(now);
    }

    /// How long tunnels stay ready after the last chain request: fixed by
    /// the policy, or 1.2 times the 75th percentile of recent quiet spells
    /// between episodes of activity, so the next episode usually still finds
    /// the pool ready. Between `AUTO_DEMAND_MIN` and `AUTO_DEMAND_MAX`.
    fn demand_window(&self) -> Duration {
        if let Some(fixed) = self.fixed_demand {
            return fixed;
        }
        let mut gaps: Vec<Duration> = self
            .gaps
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .copied()
            .collect();
        if gaps.is_empty() {
            return AUTO_DEMAND_MIN;
        }
        gaps.sort();
        let p75 = gaps[(gaps.len() * 3).div_ceil(4) - 1];
        p75.mul_f64(1.2).clamp(AUTO_DEMAND_MIN, AUTO_DEMAND_MAX)
    }

    /// How many tunnels to keep ready: the largest burst of chain requests
    /// within `BURST_WINDOW` during the demand window, between `POOL_MIN`
    /// and the maximum. None at all without requests in that window.
    fn target(&self, now: Instant) -> usize {
        if self.max == 0 {
            return 0;
        }
        let window = self.demand_window();
        let demand = self.demand.lock().unwrap_or_else(|e| e.into_inner());
        let recent: Vec<Instant> = demand
            .iter()
            .copied()
            .filter(|at| now.saturating_duration_since(*at) < window)
            .collect();
        if recent.is_empty() {
            return 0;
        }
        let mut largest = 0;
        let mut start = 0;
        for end in 0..recent.len() {
            while recent[end].saturating_duration_since(recent[start]) >= BURST_WINDOW {
                start += 1;
            }
            largest = largest.max(end - start + 1);
        }
        largest.clamp(POOL_MIN.min(self.max), self.max)
    }

    /// Background: builds one tunnel (authenticated, for SOCKS5), pools it,
    /// and closes it again if it is still unused when its idle limit passes.
    fn prepare(self: Arc<Self>) {
        let path = self.path();
        let deadline = Instant::now() + SETUP_TIMEOUT;
        let built = self.open_residential(deadline).and_then(|mut stream| {
            if self.residential.protocol() == Protocol::Http {
                return Ok(stream);
            }
            authenticate(&mut stream, &self.residential, deadline)
                .map_err(Setup::into_message)
                .map(|()| stream)
        });
        let id = self.next_id.fetch_add(1, Ordering::Relaxed) as u64;
        match &built {
            Ok(_) => {
                self.stats.prepared.fetch_add(1, Ordering::Relaxed);
            }
            Err(error) => {
                self.stats.prepare_failures.fetch_add(1, Ordering::Relaxed);
                *self
                    .stats
                    .last_prepare_error
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = Some(error.clone());
            }
        }
        let pooled = built.is_ok_and(|stream| {
            // A route selection made while this background dial was in flight
            // invalidates the old transport. Drop it instead of reintroducing
            // a first-hop tunnel after direct mode was selected.
            self.path() == path && self.store_prepared(id, stream)
        });
        self.in_flight.fetch_sub(1, Ordering::AcqRel);
        if !pooled {
            return;
        }
        self.watching.fetch_add(1, Ordering::AcqRel);
        let watched = self.watch_until_idle(id);
        self.watching.fetch_sub(1, Ordering::AcqRel);
        if !watched {
            return;
        }
        let expired = {
            let mut pool = self.pool.lock().unwrap_or_else(|e| e.into_inner());
            let before = pool.len();
            pool.retain(|entry| entry.id != id);
            pool.len() != before
        };
        if expired {
            self.refill();
        }
    }

    fn store_prepared(&self, id: u64, stream: TcpStream) -> bool {
        let target = self.target(Instant::now());
        let mut pool = self.pool.lock().unwrap_or_else(|e| e.into_inner());
        // close() clears the pool under this same lock. A dial finishing
        // concurrently must never put a socket back after that clear.
        if self.closed.load(Ordering::Acquire) || pool.len() >= target {
            return false;
        }
        pool.push(Pooled {
            id,
            stream,
            since: Instant::now(),
        });
        true
    }

    /// Sleeps until pooled tunnel `id` reaches its idle limit or the dialer
    /// closes. Returns false as soon as the tunnel has been taken: it is the
    /// caller's now, and leaving at once keeps these threads from piling up
    /// at the rate chains are asked for.
    fn watch_until_idle(&self, id: u64) -> bool {
        // Re-read after each wake: the limit may have shrunk meanwhile.
        let since = Instant::now();
        loop {
            let left = self.idle_limit().saturating_sub(since.elapsed());
            if left.is_zero() || self.closed.load(Ordering::Acquire) {
                return true;
            }
            thread::sleep(left.min(Duration::from_millis(500)));
            let pooled = self
                .pool
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .any(|entry| entry.id == id);
            if !pooled {
                return false;
            }
        }
    }

    /// Opens the transport to the residential proxy along the selected path.
    /// Direct mode resolves a configured host name on Windows because the
    /// first hop is no longer used for that transport.
    pub(super) fn open_residential(&self, deadline: Instant) -> Result<TcpStream, String> {
        self.ensure_open()?;
        if self.path() == ResidentialPath::Direct {
            return self.open_residential_direct(deadline);
        }
        self.open_residential_first_hop(deadline)
    }

    /// A first-hop tunnel to the residential proxy. No residential bytes,
    /// least of all credentials, are sent before this outer CONNECT succeeds.
    fn open_residential_first_hop(&self, deadline: Instant) -> Result<TcpStream, String> {
        let mut stream =
            TcpStream::connect_timeout(&SocketAddr::V4(self.first_hop), remaining(deadline)?)
                .map_err(|_| "cannot connect to first-hop SOCKS5 endpoint")?;
        stream
            .set_nodelay(true)
            .map_err(|_| "cannot configure chain socket")?;
        send(&mut stream, &[5, 1, 0], deadline)?;
        expect(
            &mut stream,
            &[5, 0],
            deadline,
            "first-hop SOCKS5 method rejected",
        )?;
        connect_residential(&mut stream, self.residential.endpoint(), deadline)?;
        Ok(stream)
    }

    fn open_residential_direct(&self, deadline: Instant) -> Result<TcpStream, String> {
        let addresses = direct_addresses(self.residential.endpoint(), deadline)?;
        for address in addresses {
            let Ok(stream) = TcpStream::connect_timeout(
                &SocketAddr::V4(address),
                remaining(deadline).unwrap_or_default(),
            ) else {
                continue;
            };
            stream
                .set_nodelay(true)
                .map_err(|_| "cannot configure direct residential socket")?;
            return Ok(stream);
        }
        Err("cannot connect to residential proxy directly".into())
    }

    /// Residential method selection, username/password authentication and
    /// CONNECT. Pipelined, authentication and CONNECT go out in one write
    /// once the proxy has selected authentication, saving one residential
    /// round trip. A pipelined refusal is `Setup::Rejected`, for the caller
    /// to ask again step by step.
    fn residential_connect(
        &self,
        stream: &mut TcpStream,
        target: &ChainTarget,
        deadline: Instant,
        pipelined: bool,
    ) -> Result<(), Setup> {
        let request = target_request(target).map_err(Setup::Failed)?;
        if !pipelined {
            authenticate(stream, &self.residential, deadline)?;
            send(stream, &request, deadline).map_err(Setup::Failed)?;
            return connect_reply(stream, deadline).map_err(Setup::Failed);
        }
        select_authentication(stream, deadline)?;
        let mut packet = AuthPacket([0; 513]);
        let auth = self.residential.auth_packet(&mut packet.0);
        let mut batch = WipedBytes(Vec::with_capacity(auth + request.len()));
        batch.0.extend_from_slice(&packet.0[..auth]);
        batch.0.extend_from_slice(&request);
        send(stream, &batch.0, deadline).map_err(Setup::Failed)?;
        // A connection that breaks before the authentication reply means the
        // proxy could not take CONNECT behind the credentials, not that either
        // was refused.
        let mut status = [0; 2];
        receive(stream, &mut status, deadline).map_err(Setup::Incompatible)?;
        if status != [1, 0] {
            return Err(Setup::Rejected(
                "residential SOCKS5 authentication rejected".into(),
            ));
        }
        let first_deadline = if self.pipeline_proven.load(Ordering::Relaxed) {
            deadline
        } else {
            deadline.min(Instant::now() + UNPROVEN_REPLY_WAIT)
        };
        let mut first = [0; 1];
        receive(stream, &mut first, first_deadline).map_err(Setup::Unanswered)?;
        if first[0] != 5 {
            return Err(Setup::Failed("SOCKS5 CONNECT rejected or malformed".into()));
        }
        connect_reply_rest(stream, deadline).map_err(Setup::Failed)
    }
}

/// Resolves the residential endpoint for the direct path without allowing a
/// system resolver call to hold a forwarding worker past its setup deadline.
/// IPv6 answers are ignored because residential credentials currently accept
/// an IPv4 endpoint only.
pub(super) fn direct_addresses(
    endpoint: &Endpoint,
    deadline: Instant,
) -> Result<Vec<SocketAddrV4>, String> {
    match endpoint {
        Endpoint::Address(address) => Ok(vec![*address]),
        Endpoint::Name(name, port) => {
            let name = name.clone();
            let port = *port;
            let (sender, receiver) = std::sync::mpsc::channel();
            thread::spawn(move || {
                let addresses = (name.as_str(), port)
                    .to_socket_addrs()
                    .ok()
                    .into_iter()
                    .flatten()
                    .filter_map(|address| match address {
                        SocketAddr::V4(address) => Some(address),
                        SocketAddr::V6(_) => None,
                    })
                    .collect::<Vec<_>>();
                let _ = sender.send(addresses);
            });
            receiver
                .recv_timeout(
                    remaining(deadline)
                        .map_err(|_| "residential hostname resolution timed out".to_owned())?,
                )
                .map_err(|_| "residential hostname resolution timed out".to_owned())
                .and_then(|addresses| {
                    if addresses.is_empty() {
                        Err("residential hostname could not be resolved directly".into())
                    } else {
                        Ok(addresses)
                    }
                })
        }
    }
}

/// Where a chain goes: a literal address, or a name the residential proxy
/// resolves itself (SOCKS5 address type 3).
pub(crate) enum ChainTarget {
    Address(SocketAddr),
    Name(String, u16),
}

/// The CONNECT request for `target`.
pub(super) fn target_request(target: &ChainTarget) -> Result<Vec<u8>, String> {
    match target {
        ChainTarget::Address(address) => Ok(connect_request(*address)),
        ChainTarget::Name(name, port) => {
            let bytes = name.as_bytes();
            if bytes.is_empty() || bytes.len() > 255 || !name.is_ascii() {
                return Err("chain name must be 1-255 ASCII bytes".into());
            }
            let mut request = vec![5, 1, 0, 3, bytes.len() as u8];
            request.extend_from_slice(bytes);
            request.extend_from_slice(&port.to_be_bytes());
            Ok(request)
        }
    }
}

impl Dialer {
    /// Diagnostic only: builds an authenticated tunnel without timing it,
    /// then times one CONNECT to `target` from request to reply. The tunnel
    /// is closed without sending anything through it.
    pub(super) fn probe_connect(&self, target: &ChainTarget) -> Result<Duration, String> {
        let deadline = Instant::now() + SETUP_TIMEOUT;
        let mut stream = self.open_residential(deadline)?;
        if self.residential.protocol() == Protocol::Http {
            // The credentials ride on the CONNECT itself, so the time covers
            // the proxy checking them as well as reaching the target.
            let started = Instant::now();
            http_connect::connect(&mut stream, target, &self.residential, deadline)
                .map_err(|refusal| refusal.message())?;
            return Ok(started.elapsed());
        }
        authenticate(&mut stream, &self.residential, deadline).map_err(Setup::into_message)?;
        let request = target_request(target)?;
        let started = Instant::now();
        send(&mut stream, &request, deadline)?;
        let mut header = [0; 4];
        receive(&mut stream, &mut header, deadline)?;
        if header[0] != 5 {
            return Err("probe CONNECT reply is not SOCKS5".into());
        }
        if header[1] != 0 {
            return Err(format!(
                "probe CONNECT refused with reply code {}",
                header[1]
            ));
        }
        let elapsed = started.elapsed();
        Ok(elapsed)
    }
}

/// Credentials go out only after the proxy has selected username/password
/// authentication.
fn select_authentication(stream: &mut TcpStream, deadline: Instant) -> Result<(), Setup> {
    send(stream, &[5, 1, 2], deadline).map_err(Setup::Failed)?;
    expect(
        stream,
        &[5, 2],
        deadline,
        "residential SOCKS5 authentication method rejected",
    )
    .map_err(Setup::Failed)
}

fn authenticate(
    stream: &mut TcpStream,
    residential: &Residential,
    deadline: Instant,
) -> Result<(), Setup> {
    select_authentication(stream, deadline)?;
    let mut packet = AuthPacket([0; 513]);
    let auth = residential.auth_packet(&mut packet.0);
    send(stream, &packet.0[..auth], deadline).map_err(Setup::Failed)?;
    expect(
        stream,
        &[1, 0],
        deadline,
        "residential SOCKS5 authentication rejected",
    )
    .map_err(Setup::Failed)
}

/// CONNECT on a pooled tunnel. A tunnel that cannot take the request closed
/// while pooled; one that takes it and then gives no reply is unanswered; a
/// reply that refuses is final.
fn pooled_connect(
    stream: &mut TcpStream,
    target: &ChainTarget,
    residential: &Residential,
    deadline: Instant,
) -> Result<(), PooledFailure> {
    let first_deadline = deadline.min(Instant::now() + POOLED_REPLY_WAIT);
    let http = residential.protocol() == Protocol::Http;
    let sent = if http {
        send(
            stream,
            &http_connect::request(target, residential).0,
            first_deadline,
        )
    } else {
        let request = target_request(target).map_err(PooledFailure::Failed)?;
        send(stream, &request, first_deadline)
    };
    sent.map_err(|_| PooledFailure::Closed)?;
    let mut first = [0; 1];
    receive(stream, &mut first, first_deadline).map_err(|_| PooledFailure::Unanswered)?;
    if http {
        return http_connect::reply_rest(stream, first[0], deadline)
            .map_err(|refusal| PooledFailure::Failed(refusal.message()));
    }
    if first[0] != 5 {
        return Err(PooledFailure::Failed(
            "SOCKS5 CONNECT rejected or malformed".into(),
        ));
    }
    connect_reply_rest(stream, deadline).map_err(PooledFailure::Failed)
}

/// The rest of a CONNECT reply whose version byte was already read.
fn connect_reply_rest(stream: &mut TcpStream, deadline: Instant) -> Result<(), String> {
    let mut header = [0; 3];
    receive(stream, &mut header, deadline)?;
    if header[0] != 0 || header[1] != 0 {
        return Err("SOCKS5 CONNECT rejected or malformed".into());
    }
    let length = match header[2] {
        1 => 6,
        4 => 18,
        3 => {
            let mut length = [0];
            receive(stream, &mut length, deadline)?;
            if length[0] == 0 {
                return Err("SOCKS5 CONNECT returned an invalid bound address".into());
            }
            usize::from(length[0]) + 2
        }
        _ => return Err("SOCKS5 CONNECT returned an unsupported address type".into()),
    };
    let mut bound = [0; 257];
    receive(stream, &mut bound[..length], deadline)
}

/// An idle tunnel that has neither closed nor sent anything since it was
/// authenticated.
fn alive(stream: &TcpStream) -> bool {
    if stream.set_nonblocking(true).is_err() {
        return false;
    }
    let mut byte = [0];
    let quiet =
        matches!(stream.peek(&mut byte), Err(error) if error.kind() == io::ErrorKind::WouldBlock);
    quiet && stream.set_nonblocking(false).is_ok()
}

fn finish(stream: TcpStream) -> Result<TcpStream, String> {
    stream
        .set_read_timeout(None)
        .map_err(|_| "cannot configure chain socket")?;
    stream
        .set_write_timeout(None)
        .map_err(|_| "cannot configure chain socket")?;
    Ok(stream)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::loopback::Server;
    use std::io::{Read, Write};
    use std::net::{Ipv4Addr, Shutdown, TcpListener};

    fn local(listener: &TcpListener) -> SocketAddrV4 {
        match listener.local_addr().unwrap() {
            SocketAddr::V4(address) => address,
            SocketAddr::V6(_) => unreachable!(),
        }
    }

    fn read_exact<const N: usize>(stream: &mut TcpStream) -> [u8; N] {
        let mut bytes = [0; N];
        stream.read_exact(&mut bytes).unwrap();
        bytes
    }

    fn relay(mut left: TcpStream, mut right: TcpStream) {
        let mut reader = left.try_clone().unwrap();
        let mut writer = right.try_clone().unwrap();
        let forward = thread::spawn(move || {
            let _ = std::io::copy(&mut reader, &mut writer);
            let _ = writer.shutdown(Shutdown::Write);
        });
        let _ = std::io::copy(&mut right, &mut left);
        let _ = left.shutdown(Shutdown::Write);
        let _ = forward.join();
    }

    /// A CONNECT request after its first four bytes, by address type.
    fn read_target(stream: &mut TcpStream, header: [u8; 4]) -> Option<Vec<u8>> {
        let rest = match header[3] {
            1 => 6,
            4 => 18,
            3 => {
                let mut length = [0];
                stream.read_exact(&mut length).ok()?;
                let mut name = vec![0; usize::from(length[0]) + 2];
                stream.read_exact(&mut name).ok()?;
                return Some([&header[..], &length, &name].concat());
            }
            _ => return None,
        };
        let mut bytes = vec![0; rest];
        stream.read_exact(&mut bytes).ok()?;
        Some([&header[..], &bytes].concat())
    }

    fn first_hop(residential: Server) -> Server {
        Server::start(move |mut stream| {
            assert_eq!(read_exact::<3>(&mut stream), [5, 1, 0]);
            stream.write_all(&[5, 0]).unwrap();
            read_exact::<10>(&mut stream);
            let target = TcpStream::connect(residential.address()).unwrap();
            stream.write_all(&[5, 0, 0, 1, 127, 0, 0, 1, 0, 0]).unwrap();
            relay(stream, target);
        })
    }

    /// A first hop that tunnels every connection to `residential`, and a
    /// residential proxy that records whether each CONNECT arrived together
    /// with the credentials ("fresh") or later on an idle tunnel ("pooled").
    fn proxies() -> (Server, Arc<Mutex<Vec<&'static str>>>) {
        let (first, log, _) = proxies_with_requests();
        (first, log)
    }

    /// `proxies`, also keeping each CONNECT request the residential side read.
    #[allow(clippy::type_complexity)]
    fn proxies_with_requests() -> (
        Server,
        Arc<Mutex<Vec<&'static str>>>,
        Arc<Mutex<Vec<Vec<u8>>>>,
    ) {
        let log = Arc::new(Mutex::new(Vec::new()));
        let record = Arc::clone(&log);
        let requests = Arc::new(Mutex::new(Vec::new()));
        let keep = Arc::clone(&requests);
        let residential = Server::start(move |mut stream| {
            assert_eq!(read_exact::<3>(&mut stream), [5, 1, 2]);
            stream.write_all(&[5, 2]).unwrap();
            read_exact::<31>(&mut stream);
            stream.set_nonblocking(true).unwrap();
            thread::sleep(Duration::from_millis(50));
            let mut peek = [0];
            let together = stream.peek(&mut peek).is_ok_and(|n| n > 0);
            stream.set_nonblocking(false).unwrap();
            stream.write_all(&[1, 0]).unwrap();
            let mut header = [0; 4];
            if stream.read_exact(&mut header).is_err() {
                return; // A pooled tunnel closed unused.
            }
            let Some(request) = read_target(&mut stream, header) else {
                return;
            };
            keep.lock().unwrap().push(request);
            record
                .lock()
                .unwrap()
                .push(if together { "fresh" } else { "pooled" });
            stream.write_all(&[5, 0, 0, 1, 127, 0, 0, 1, 0, 0]).unwrap();
            let mut rest = Vec::new();
            let _ = stream.read_to_end(&mut rest);
        });
        (first_hop(residential), log, requests)
    }

    fn settings(max: usize) -> PoolSettings {
        PoolSettings {
            max: Some(max),
            demand_window: Some(Duration::from_secs(60)),
        }
    }

    fn dialer(first_hop: SocketAddrV4) -> Arc<Dialer> {
        let residential = crate::credential::fixture(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 1));
        Arc::new(Dialer::new(first_hop, residential, settings(2)))
    }

    #[test]
    fn direct_path_skips_the_first_hop_for_a_fresh_tcp_chain() {
        let first = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let first_endpoint = local(&first);
        drop(first);
        let residential = Server::start(|mut stream| {
            assert_eq!(read_exact::<3>(&mut stream), [5, 1, 2]);
            stream.write_all(&[5, 2]).unwrap();
            assert_eq!(read_exact::<2>(&mut stream), [1, 12]);
            assert_eq!(&read_exact::<12>(&mut stream), b"fixture-user");
            assert_eq!(read_exact::<1>(&mut stream), [16]);
            assert_eq!(&read_exact::<16>(&mut stream), b"fixture-password");
            stream.write_all(&[1, 0]).unwrap();
            let header = read_exact::<4>(&mut stream);
            assert_eq!(header[..3], [5, 1, 0]);
            assert!(read_target(&mut stream, header).is_some());
            stream.write_all(&[5, 0, 0, 1, 127, 0, 0, 1, 0, 0]).unwrap();
        });
        let residential_endpoint = residential.address();
        let dialer = Arc::new(Dialer::new(
            first_endpoint,
            crate::credential::fixture(residential_endpoint),
            settings(0),
        ));
        dialer.use_direct();
        drop(
            dialer
                .chain(&ChainTarget::Address(SocketAddr::V4(
                    "192.0.2.1:443".parse().unwrap(),
                )))
                .unwrap(),
        );
        assert_eq!(dialer.path(), ResidentialPath::Direct);
        assert_eq!(dialer.report()["path"], "direct");
        dialer.close();
    }

    fn wait_for_pool(dialer: &Dialer, size: usize) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while dialer.pool.lock().unwrap().len() < size {
            assert!(Instant::now() < deadline, "pool never filled");
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn a_later_chain_only_sends_connect_on_a_pooled_tunnel() {
        let (first_hop, log) = proxies();
        // The fixture points the credential at port 1; route the first hop's
        // CONNECT to the fake residential proxy whatever it names.
        let dialer = dialer(first_hop.address());
        let destination = SocketAddr::V4("192.0.2.1:443".parse().unwrap());
        drop(dialer.chain(&ChainTarget::Address(destination)).unwrap());
        wait_for_pool(&dialer, 2);
        drop(dialer.chain(&ChainTarget::Address(destination)).unwrap());
        let deadline = Instant::now() + Duration::from_secs(3);
        while log.lock().unwrap().len() < 2 {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(*log.lock().unwrap(), ["fresh", "pooled"]);
        dialer.close();
        assert!(dialer.pool.lock().unwrap().is_empty());
    }

    #[test]
    fn a_taken_tunnel_does_not_keep_its_pool_thread_until_the_idle_limit() {
        let (first_hop, _log) = proxies();
        let dialer = dialer(first_hop.address());
        let destination = SocketAddr::V4("192.0.2.1:443".parse().unwrap());
        drop(dialer.chain(&ChainTarget::Address(destination)).unwrap());
        wait_for_pool(&dialer, 2);
        let deadline = Instant::now() + Duration::from_secs(5);
        while dialer.watching.load(Ordering::Acquire) < 2 {
            assert!(
                Instant::now() < deadline,
                "pool threads never started watching"
            );
            thread::sleep(Duration::from_millis(10));
        }
        // Taking the tunnels must free their threads well before the 20 s
        // idle limit, not keep one sleeping per chain ever asked for.
        assert!(dialer.take().is_some());
        assert!(dialer.take().is_some());
        let deadline = Instant::now() + Duration::from_secs(3);
        while dialer.watching.load(Ordering::Acquire) > 0 {
            assert!(
                Instant::now() < deadline,
                "pool threads outlived their tunnels"
            );
            thread::sleep(Duration::from_millis(10));
        }
        dialer.close();
    }

    #[test]
    fn a_name_target_is_sent_as_a_domain_connect_fresh_and_pooled() {
        let (first_hop, log, requests) = proxies_with_requests();
        let dialer = dialer(first_hop.address());
        let target = ChainTarget::Name("media.example.com".into(), 443);
        drop(dialer.chain(&target).unwrap());
        wait_for_pool(&dialer, 2);
        drop(dialer.chain(&target).unwrap());
        let deadline = Instant::now() + Duration::from_secs(3);
        while log.lock().unwrap().len() < 2 {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(*log.lock().unwrap(), ["fresh", "pooled"]);
        let expected = [&[5, 1, 0, 3, 17][..], b"media.example.com", &[1, 187]].concat();
        assert_eq!(*requests.lock().unwrap(), [expected.clone(), expected]);
        dialer.close();
    }

    #[test]
    fn name_requests_carry_the_name_and_reject_unusable_ones() {
        assert_eq!(
            target_request(&ChainTarget::Name("a.example".into(), 80)).unwrap(),
            [&[5, 1, 0, 3, 9][..], b"a.example", &[0, 80]].concat()
        );
        assert!(target_request(&ChainTarget::Name(String::new(), 80)).is_err());
        assert!(target_request(&ChainTarget::Name("a".repeat(256), 80)).is_err());
    }

    #[test]
    fn closed_or_expired_tunnels_are_never_handed_out() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let dialer = dialer(local(&listener));
        let pair = || {
            let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
            let (server, _) = listener.accept().unwrap();
            (client, server)
        };
        let (closed, server) = pair();
        drop(server);
        thread::sleep(Duration::from_millis(50));
        let (talking, mut server_talking) = pair();
        server_talking.write_all(b"x").unwrap();
        thread::sleep(Duration::from_millis(50));
        let (old, _server_old) = pair();
        let (good, _server_good) = pair();
        let good_port = good.local_addr().unwrap().port();
        {
            let mut pool = dialer.pool.lock().unwrap();
            let now = Instant::now();
            pool.push(Pooled {
                id: 1,
                stream: good,
                since: now,
            });
            pool.push(Pooled {
                id: 2,
                stream: old,
                since: now - POOL_IDLE,
            });
            pool.push(Pooled {
                id: 3,
                stream: talking,
                since: now,
            });
            pool.push(Pooled {
                id: 4,
                stream: closed,
                since: now,
            });
        }
        let (taken, _) = dialer.take().unwrap();
        assert_eq!(taken.local_addr().unwrap().port(), good_port);
        assert!(dialer.take().is_none());
    }

    #[test]
    fn closing_during_refill_discards_even_a_successful_late_tunnel() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let dialer = dialer(local(&listener));
        dialer.record_demand(Instant::now());
        let client = TcpStream::connect(local(&listener)).unwrap();
        let (mut peer, _) = listener.accept().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        dialer.close();
        assert!(!dialer.store_prepared(1, client));
        assert!(dialer.pool.lock().unwrap().is_empty());
        assert_eq!(peer.read(&mut [0]).unwrap(), 0);
    }

    #[test]
    fn a_broken_pooled_connect_recovers_on_a_fresh_tunnel() {
        let (proxy, log) = proxies();
        let dialer = dialer_with_target(proxy.address(), 0);
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let stream = TcpStream::connect(local(&listener)).unwrap();
        let (mut peer, _) = listener.accept().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        dialer.pool.lock().unwrap().push(Pooled {
            id: 1,
            stream,
            since: Instant::now(),
        });
        let target = ChainTarget::Address("192.0.2.1:443".parse().unwrap());
        let expected = target_request(&target).unwrap();
        let closed = thread::spawn(move || {
            assert_eq!(read_exact::<10>(&mut peer).as_slice(), expected);
            // Disconnect after accepting CONNECT, before replying.
        });
        drop(dialer.chain(&target).unwrap());
        closed.join().unwrap();
        assert_eq!(dialer.report()["unanswered_on_connect"], 1);
        assert_eq!(*log.lock().unwrap(), ["fresh"]);
        assert_eq!(dialer.in_flight.load(Ordering::Acquire), 0);
        dialer.close();
    }

    fn insert_pooled_peer(dialer: &Dialer) -> TcpStream {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let stream = TcpStream::connect(local(&listener)).unwrap();
        let peer = listener.accept().unwrap().0;
        peer.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        dialer.pool.lock().unwrap().push(Pooled {
            id: 1,
            stream,
            since: Instant::now() - Duration::from_secs(1),
        });
        peer
    }

    #[test]
    fn a_silent_pooled_connect_leaves_a_fresh_setup_budget_for_both_protocols() {
        let target = ChainTarget::Address("192.0.2.1:443".parse().unwrap());
        let (socks, socks_log) = proxies();
        let (http, http_log) = http_proxies("200 Connection established");
        let residential =
            crate::credential::http_fixture(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 1));
        for dialer in [
            dialer_with_target(socks.address(), 0),
            Arc::new(Dialer::new(http.address(), residential, settings(0))),
        ] {
            let mut peer = insert_pooled_peer(&dialer);
            let expected = if dialer.residential.protocol() == Protocol::Http {
                http_connect::request(&target, &dialer.residential)
                    .0
                    .to_vec()
            } else {
                target_request(&target).unwrap()
            };
            // Leave the peer open and silent until the actual pooled read times out.
            let stream = dialer
                .chain_with_pooled_timeout(&target, Duration::from_millis(120))
                .unwrap();
            let mut received = Vec::new();
            peer.read_to_end(&mut received).unwrap();
            assert_eq!(received, expected);
            assert_eq!(dialer.report()["unanswered_on_connect"], 1);
            assert_eq!(dialer.report()["stale_on_connect"], 0);
            assert_eq!(dialer.idle_limit(), POOL_IDLE);
            drop(stream);
            dialer.close();
        }
        assert_eq!(*socks_log.lock().unwrap(), ["fresh"]);
        assert_eq!(http_log.lock().unwrap().len(), 1);
    }

    #[test]
    fn a_started_pooled_reply_is_never_replayed_on_a_new_chain() {
        let (proxy, log) = proxies();
        let dialer = dialer_with_target(proxy.address(), 0);
        let target = ChainTarget::Address("192.0.2.1:443".parse().unwrap());
        for reply in [vec![5], vec![5, 5, 0, 1]] {
            let mut peer = insert_pooled_peer(&dialer);
            let responder = thread::spawn(move || {
                read_exact::<10>(&mut peer);
                peer.write_all(&reply).unwrap();
            });
            assert!(dialer.chain(&target).is_err());
            responder.join().unwrap();
        }
        assert_eq!(dialer.report()["unanswered_on_connect"], 0);
        assert!(log.lock().unwrap().is_empty());
        dialer.close();
    }

    #[test]
    fn a_closed_dialer_neither_refills_nor_keeps_tunnels() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let dialer = dialer(local(&listener));
        dialer.record_demand(Instant::now());
        dialer.close();
        dialer.refill();
        assert_eq!(dialer.in_flight.load(Ordering::Acquire), 0);
        // No demand at all: nothing is kept ready either.
        let idle = dialer_with_target(local(&listener), 2);
        idle.refill();
        assert_eq!(idle.in_flight.load(Ordering::Acquire), 0);
    }

    #[test]
    fn the_idle_limit_shrinks_below_the_shortest_observed_close() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let dialer = dialer_with_target(local(&listener), 8);
        assert_eq!(dialer.idle_limit(), POOL_IDLE);
        dialer.closed_after(Duration::from_millis(9_500));
        assert_eq!(dialer.idle_limit(), Duration::from_millis(7_600));
        // A later, longer close never raises it again.
        dialer.closed_after(Duration::from_secs(30));
        assert_eq!(dialer.idle_limit(), Duration::from_millis(7_600));
        // A very short close stops at the floor.
        dialer.closed_after(Duration::from_millis(500));
        assert_eq!(dialer.idle_limit(), MIN_POOL_IDLE);
        // A pooled tunnel past the learned limit is not handed out.
        let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let _server = listener.accept().unwrap();
        dialer.pool.lock().unwrap().push(Pooled {
            id: 9,
            stream: client,
            since: Instant::now() - MIN_POOL_IDLE,
        });
        assert!(dialer.take().is_none());
        assert_eq!(dialer.report()["discarded"], 1);
    }

    #[test]
    fn a_learned_idle_limit_recovers_after_ten_quiet_minutes() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let dialer = dialer_with_target(local(&listener), 8);
        let start = Instant::now();
        dialer.closed_after_at(Duration::from_millis(9_500), start);
        assert_eq!(
            dialer.idle_limit_at(start + Duration::from_secs(540)),
            Duration::from_millis(7_600)
        );
        // Another close while pooled restarts the ten minutes.
        dialer.closed_after_at(Duration::from_secs(9), start + Duration::from_secs(300));
        assert_eq!(
            dialer.idle_limit_at(start + IDLE_RECOVERY),
            Duration::from_millis(7_200)
        );
        assert_eq!(
            dialer.idle_limit_at(start + Duration::from_secs(300) + IDLE_RECOVERY),
            POOL_IDLE
        );
        // Learning starts over from the initial limit.
        dialer.closed_after_at(Duration::from_secs(15), start + Duration::from_secs(1_000));
        assert_eq!(
            dialer.idle_limit_at(start + Duration::from_secs(1_000)),
            Duration::from_secs(12)
        );
    }

    #[test]
    fn only_a_tunnel_closed_while_pooled_teaches_the_idle_limit() {
        // No pool refills, and no first hop: a fresh chain fails at once.
        let unused = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let first_hop = local(&unused);
        drop(unused);
        let residential = crate::credential::fixture(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 1));
        let dialer = Arc::new(Dialer::new(
            first_hop,
            residential,
            PoolSettings {
                max: Some(0),
                demand_window: Some(Duration::from_secs(60)),
            },
        ));
        let pair = || {
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
            let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
            (client, listener.accept().unwrap().0)
        };
        let target = ChainTarget::Address(SocketAddr::from(([192, 0, 2, 1], 443)));

        // The proxy reads the CONNECT and closes without a reply, as some do
        // when the target cannot be reached: a fresh chain is tried, and the
        // idle limit stays where it was.
        let (client, mut server) = pair();
        let reader = thread::spawn(move || {
            let mut request = [0; 10];
            server.read_exact(&mut request).unwrap();
        });
        dialer.pool.lock().unwrap().push(Pooled {
            id: 1,
            stream: client,
            since: Instant::now() - Duration::from_secs(1),
        });
        assert!(dialer.chain(&target).is_err());
        reader.join().unwrap();
        assert_eq!(dialer.idle_limit(), POOL_IDLE);
        assert_eq!(dialer.report()["unanswered_on_connect"], 1);
        assert_eq!(dialer.report()["stale_on_connect"], 0);

        // A tunnel found closed while it sat in the pool does teach it.
        let (client, server) = pair();
        drop(server);
        thread::sleep(Duration::from_millis(100));
        dialer.pool.lock().unwrap().push(Pooled {
            id: 2,
            stream: client,
            since: Instant::now() - Duration::from_secs(5),
        });
        assert!(dialer.take().is_none());
        assert!(dialer.idle_limit() <= Duration::from_secs(4) + Duration::from_millis(100));
        assert!(dialer.idle_limit() >= Duration::from_secs(4));
    }

    #[test]
    fn the_pool_follows_the_largest_recent_burst() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let dialer = dialer_with_target(local(&listener), 8);
        let start = Instant::now();
        assert_eq!(dialer.target(start), 0, "nothing kept ready without demand");
        dialer.record_demand(start);
        assert_eq!(
            dialer.target(start),
            2,
            "at least the minimum once in demand"
        );
        // Five requests within the burst window, then a lone one later.
        for millis in [100, 300, 600, 900] {
            dialer.record_demand(start + Duration::from_millis(millis));
        }
        dialer.record_demand(start + Duration::from_secs(10));
        assert_eq!(dialer.target(start + Duration::from_secs(10)), 5);
        // Spread over more than the burst window, requests do not add up.
        for second in 20..26 {
            dialer.record_demand(start + Duration::from_secs(second));
        }
        assert_eq!(dialer.target(start + Duration::from_secs(26)), 5);
        // A burst larger than the maximum is capped.
        for millis in 0..20 {
            dialer.record_demand(start + Duration::from_secs(30) + Duration::from_millis(millis));
        }
        assert_eq!(dialer.target(start + Duration::from_secs(31)), 8);
        // Once the demand window has passed, nothing is kept ready.
        assert_eq!(dialer.target(start + Duration::from_secs(100)), 0);
    }

    #[test]
    fn an_adaptive_pool_follows_large_bursts_and_learns_the_gap_between_them() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let residential = crate::credential::fixture(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 1));
        let dialer = Dialer::new(local(&listener), residential, PoolSettings::ADAPTIVE);
        let start = Instant::now();
        // A page load of 20 connections: the pool follows it past the old 8.
        for millis in 0..20 {
            dialer.record_demand(start + Duration::from_millis(millis * 50));
        }
        assert_eq!(dialer.target(start + Duration::from_secs(2)), 20);
        assert_eq!(dialer.demand_window(), AUTO_DEMAND_MIN);
        // A burst larger than the hard ceiling is capped.
        let later = start + Duration::from_secs(10);
        for millis in 0..100 {
            dialer.record_demand(later + Duration::from_millis(millis * 10));
        }
        assert_eq!(dialer.target(later + Duration::from_secs(1)), AUTO_MAX);
        // Episodes every 150 s: the window stretches to keep the pool ready
        // across the quiet spell instead of emptying after 60 s.
        let mut at = later + Duration::from_secs(1);
        for _ in 0..4 {
            at += Duration::from_secs(150);
            dialer.record_demand(at);
        }
        let window = dialer.demand_window();
        assert_eq!(window, Duration::from_secs(150).mul_f64(1.2));
        assert!(dialer.target(at + Duration::from_secs(170)) > 0);
        assert_eq!(dialer.target(at + window), 0);
        // Very long gaps stop at the ceiling of the window.
        for _ in 0..GAP_HISTORY {
            at += Duration::from_secs(3_600);
            dialer.record_demand(at);
        }
        assert_eq!(dialer.demand_window(), AUTO_DEMAND_MAX);
        let report = dialer.report();
        assert_eq!(report["max_adaptive"], true);
        assert_eq!(report["demand_window_adaptive"], true);
    }

    #[test]
    fn fixed_settings_override_the_adaptive_ones() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let residential = crate::credential::fixture(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 1));
        let dialer = Dialer::new(
            local(&listener),
            residential,
            PoolSettings {
                max: Some(4),
                demand_window: Some(Duration::from_secs(10)),
            },
        );
        let start = Instant::now();
        dialer.record_demand(start);
        assert_eq!(dialer.target(start + Duration::from_secs(9)), 2);
        assert_eq!(dialer.target(start + Duration::from_secs(10)), 0);
        assert_eq!(dialer.report()["max"], 4);
        assert_eq!(dialer.report()["demand_window_seconds"], 10);
    }

    fn dialer_with_target(first_hop: SocketAddrV4, target: usize) -> Arc<Dialer> {
        let residential = crate::credential::fixture(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 1));
        Arc::new(Dialer::new(first_hop, residential, settings(target)))
    }

    /// A first hop as in `proxies`, in front of an HTTP proxy that keeps each
    /// CONNECT header it reads, answers `status`, and then sends a banner
    /// before the client says anything. Each entry records whether the
    /// tunnel had sat idle before its CONNECT ("pooled") or not ("fresh").
    #[allow(clippy::type_complexity)]
    fn http_proxies(status: &'static str) -> (Server, Arc<Mutex<Vec<(&'static str, String)>>>) {
        let log = Arc::new(Mutex::new(Vec::new()));
        let record = Arc::clone(&log);
        let residential = Server::start(move |mut stream| {
            let opened = Instant::now();
            let mut header = Vec::new();
            let mut byte = [0];
            while !header.ends_with(b"\r\n\r\n") {
                if stream.read_exact(&mut byte).is_err() {
                    return; // A pooled tunnel closed unused.
                }
                header.push(byte[0]);
            }
            let waited = opened.elapsed() >= Duration::from_millis(100);
            record.lock().unwrap().push((
                if waited { "pooled" } else { "fresh" },
                String::from_utf8(header).unwrap(),
            ));
            let reply = format!("HTTP/1.1 {status}\r\n\r\nbanner");
            stream.write_all(reply.as_bytes()).unwrap();
            let mut rest = Vec::new();
            let _ = stream.read_to_end(&mut rest);
        });
        (first_hop(residential), log)
    }

    fn http_dialer(first_hop: SocketAddrV4) -> Arc<Dialer> {
        let residential =
            crate::credential::http_fixture(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 1));
        Arc::new(Dialer::new(first_hop, residential, settings(2)))
    }

    #[test]
    fn an_http_proxy_gets_an_authenticated_connect_fresh_and_on_a_pooled_tunnel() {
        let (first_hop, log) = http_proxies("200 Connection established");
        let dialer = http_dialer(first_hop.address());
        let target = ChainTarget::Name("media.example.com".into(), 443);
        let mut stream = dialer.chain(&target).unwrap();
        let mut banner = [0; 6];
        stream.read_exact(&mut banner).unwrap();
        assert_eq!(&banner, b"banner");
        drop(stream);
        wait_for_pool(&dialer, 2);
        // Long enough for the residential side to tell a pooled tunnel apart.
        thread::sleep(Duration::from_millis(150));
        let mut stream = dialer.chain(&target).unwrap();
        stream.read_exact(&mut banner).unwrap();
        assert_eq!(&banner, b"banner");
        let log = log.lock().unwrap();
        assert_eq!(
            log.iter().map(|(kind, _)| *kind).collect::<Vec<_>>(),
            ["fresh", "pooled"]
        );
        for (_, header) in log.iter() {
            assert_eq!(
                header,
                "CONNECT media.example.com:443 HTTP/1.1\r\nHost: media.example.com:443\r\n\
                 Proxy-Authorization: Basic Zml4dHVyZS11c2VyOmZpeHR1cmUtcGFzc3dvcmQ=\r\n\r\n"
            );
        }
        assert_eq!(dialer.report()["protocol"], "http");
        assert_eq!(dialer.report()["hits"], 1);
        dialer.close();
    }

    #[test]
    fn an_http_refusal_is_final_and_says_why() {
        let (first_hop, _) = http_proxies("407 Proxy Authentication Required");
        let dialer = http_dialer(first_hop.address());
        let target = ChainTarget::Address("192.0.2.1:443".parse().unwrap());
        let error = dialer.chain(&target).err().unwrap();
        assert_eq!(error, "residential HTTP proxy authentication rejected");
        dialer.close();
        let (first_hop, _) = http_proxies("502 Bad Gateway");
        let error = http_dialer(first_hop.address())
            .probe_connect(&target)
            .err()
            .unwrap();
        assert_eq!(error, "residential HTTP CONNECT refused with status 502");
    }
}
