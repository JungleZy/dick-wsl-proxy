use std::collections::{HashMap, HashSet, VecDeque, hash_map::Entry};
use std::io::BufReader;
use std::net::Ipv4Addr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use native_tls::{Protocol, TlsConnector};

const MAX_DNS: usize = 65_535;
const MAX_RECORDS: usize = 128;
const MAX_ALIASES: usize = 16_384;
const MAX_TTL: u32 = 300;
const IO_DEADLINE: Duration = Duration::from_secs(10);
/// A kept connection that a hop dropped without closing it would otherwise
/// hold the query for the whole I/O deadline before the fresh retry; guest
/// resolvers give up after about five seconds.
const REUSED_IO_DEADLINE: Duration = Duration::from_secs(4);
/// A direct upstream that does not accept quickly is treated as failed, and
/// the query goes through the chain instead.
const DIRECT_CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
/// An idle DoH connection is reused only this long; upstreams and proxy hops
/// close quiet keep-alives on their own schedule. Connections idle for 21-26 s
/// were measured to still work over the real chain; one that a hop has closed
/// fails on reuse and the query goes out once more on a fresh connection.
const UPSTREAM_IDLE: Duration = Duration::from_secs(120);
/// As many as one route runs exchanges at once, so a burst's connections
/// stay ready for the next one.
const MAX_IDLE_UPSTREAMS: usize = flights::MAX_ACTIVE;
/// Queries per connection before a fresh chain is built.
const MAX_UPSTREAM_USES: u32 = 100;
/// Background refreshes of stale answers running at once. Each is a thread
/// that may wait on the chain; past this many a stale answer is served
/// without starting another.
const MAX_REFRESHES: usize = 32;
const ALIAS_START: u32 = u32::from_be_bytes([198, 18, 0, 1]);
const ALIAS_SPACE: u32 = 131_070;
const ALIAS_BLOCK: u32 = 32;
mod http;
#[cfg(test)]
use http::read_http;
use http::{DeadlineStream, post_query};
mod wire;
use wire::direct_answer_usable;
use wire::{Message, finish_answer, reserved};
mod ledger;
use ledger::AliasLedger;
mod cache;
use cache::{Cache, Key};
mod direct;
mod flights;
use flights::{Flights, Slots};
mod fake;
mod warm;
use fake::FakePool;

pub fn reset_aliases() -> Result<(), String> {
    AliasLedger::reset()
}

/// Session-local DNS through the authenticated proxy chain. Ordinary IN queries,
/// including AAAA, pass through; IPv6 blocking belongs to the Target kernel rules.
/// With fake-ip on, non-whitelisted A queries are answered here with a fake
/// address that the ingress chains by name, and their AAAA, SVCB and HTTPS
/// queries with no data; excluded names, probes and DO queries still pass
/// through. Only proven whitelisted A answers with DO=0 get aliases; these
/// carry no AD or DNSSEC records. A durable digest ledger prevents alias reuse across different
/// name/IP pairs while allowing the same pair to reclaim its prior alias.
pub struct ManagedDns {
    resolver: Arc<Resolver>,
}

/// A query managed DNS could not answer: why, and the error answer to send
/// back for it, unless not even its ID and question could be read
/// (decision 36).
#[derive(Debug)]
pub struct Unanswered {
    pub reason: String,
    pub reply: Option<Vec<u8>>,
}

impl ManagedDns {
    pub(crate) fn for_vm(
        policy: Arc<crate::policy::Policy>,
        dir: &std::path::Path,
    ) -> Result<Self, String> {
        Ok(Self {
            resolver: Arc::new(Resolver::with_ledger(
                policy,
                Some(dir.join("dns-alias.highwater")),
            )?),
        })
    }

    pub fn new(policy: Arc<crate::policy::Policy>) -> Result<Self, String> {
        Ok(Self {
            resolver: Arc::new(Resolver::new(policy)?),
        })
    }

    pub fn arm_probe(&self, name: &str) -> Result<(), String> {
        self.resolver.arm_probe(name)
    }

    pub fn probe_seen(&self) -> bool {
        self.resolver.probe_seen()
    }

    pub fn answer(&self, wire: &[u8]) -> Result<Vec<u8>, Unanswered> {
        self.resolver.answer_or_error(wire, true)
    }

    pub fn answer_tcp(&self, wire: &[u8]) -> Result<Vec<u8>, Unanswered> {
        self.resolver.answer_or_error(wire, false)
    }

    /// The answer a UDP query gets at once, without asking upstream: a
    /// fake-ip answer, or a cached answer that has not expired. `None` leaves
    /// the query to `answer`. This runs on the ingress thread, ahead of the
    /// DNS workers, so it never waits on upstream work, never scans the fake
    /// range to reclaim an address and never touches the alias ledger.
    pub fn answer_now(&self, wire: &[u8]) -> Option<Vec<u8>> {
        self.resolver.answer_now(wire)
    }

    /// The SERVFAIL answer for a query that cannot be taken on at all, such
    /// as when every DNS worker is busy. `None` when the query cannot be read.
    pub fn servfail(&self, wire: &[u8]) -> Option<Vec<u8>> {
        wire::error_answer(wire, wire::SERVFAIL)
    }

    pub fn direct_alias(&self, ip: Ipv4Addr) -> Result<Option<Ipv4Addr>, String> {
        self.resolver.direct_alias(ip)
    }

    /// What managed DNS did since this takeover started.
    pub fn report(&self) -> serde_json::Value {
        self.resolver.report()
    }

    pub(crate) fn is_vm(&self) -> bool {
        self.resolver.vm.is_some()
    }

    pub(crate) fn vm_isolation(&self) -> Option<serde_json::Value> {
        self.resolver.vm.as_ref().map(VmDns::snapshot)
    }

    pub(crate) fn vm_failures(&self) -> u64 {
        self.resolver
            .vm
            .as_ref()
            .map_or(0, |s| s.failed.load(Ordering::Relaxed))
    }

    pub(crate) fn vm_rechecking(&self, enabled: bool) {
        if let Some(vm) = &self.resolver.vm {
            vm.rechecking.store(enabled, Ordering::Release);
            // An in-flight warmup must not straddle a pause and recovery.
            vm.warm.epoch.fetch_add(1, Ordering::AcqRel);
            if enabled {
                lock(&self.resolver.upstreams.idle).clear();
            }
        }
    }

    /// Search suffixes from the target's resolver configuration: names under
    /// them keep real resolution.
    pub(crate) fn set_search_suffixes(&self, suffixes: Vec<String>) {
        *lock(&self.resolver.search) = suffixes;
    }

    /// Starts or stops answering with fake addresses. Starting fails, with
    /// the reason, when the alias ledger leaves too little room.
    pub(crate) fn set_fake_ip(&self, enabled: bool) -> Result<(), String> {
        if enabled && lock(&self.resolver.fake).is_none() {
            return Err(lock(&self.resolver.fake_unavailable)
                .clone()
                .unwrap_or_else(|| "fake-ip unavailable".into()));
        }
        self.resolver.fake_enabled.store(enabled, Ordering::Release);
        Ok(())
    }

    /// Why fake-ip cannot start in this session, if it cannot.
    pub(crate) fn fake_pool_unavailable(&self) -> Option<String> {
        if lock(&self.resolver.fake).is_some() {
            return None;
        }
        Some(
            lock(&self.resolver.fake_unavailable)
                .clone()
                .unwrap_or_else(|| "fake-ip unavailable".into()),
        )
    }

    /// The fake address `name` gets, as an A query for it would.
    #[cfg(test)]
    pub(crate) fn assign_fake(&self, name: &str) -> Option<Ipv4Addr> {
        lock(&self.resolver.fake)
            .as_mut()?
            .assign(name, Instant::now())
    }

    /// Grants `name` an alias for `real`, as a whitelisted A answer would.
    #[cfg(test)]
    pub(crate) fn assign_alias(&self, name: &str, real: Ipv4Addr) -> Result<Ipv4Addr, String> {
        lock(&self.resolver.aliases)
            .assign(name, &[real], 60, Instant::now())?
            .first()
            .copied()
            .ok_or_else(|| "no alias assigned".to_string())
    }

    #[cfg(test)]
    pub(crate) fn fake_ip_active(&self) -> bool {
        self.resolver.fake_enabled.load(Ordering::Acquire)
    }

    /// Whether `address` is in this session's fake range.
    pub(crate) fn is_fake(&self, address: Ipv4Addr) -> bool {
        self.resolver.is_fake(address)
    }

    /// The name behind a fake address, marking it used.
    pub(crate) fn fake_name(&self, address: Ipv4Addr) -> Option<String> {
        lock(&self.resolver.fake)
            .as_mut()?
            .name(address, Instant::now())
    }

    /// The name behind a fake address, kept from reclamation while the
    /// returned lease lives.
    pub(crate) fn fake_lease(&self, address: Ipv4Addr) -> Option<(String, FakeLease)> {
        let name = lock(&self.resolver.fake)
            .as_mut()?
            .lease(address, Instant::now())?;
        Some((
            name,
            FakeLease {
                resolver: Arc::clone(&self.resolver),
                address,
            },
        ))
    }

    /// Diagnostic only: the A records the managed path returns for `name`,
    /// session aliases left out.
    pub(crate) fn resolve_ipv4(&self, name: &str) -> Result<Vec<Ipv4Addr>, String> {
        let mut query = vec![0x51, 0x70, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0];
        wire::put_name(&mut query, name);
        query.extend_from_slice(&[0, 1, 0, 1]);
        Message::query(&query)?;
        let response = self
            .answer_tcp(&query)
            .map_err(|unanswered| unanswered.reason)?;
        let parsed = Message::parse(&response)?;
        Ok(parsed
            .answers
            .iter()
            .filter(|record| record.kind == 1)
            .filter_map(|record| wire::a_address(&response, record).ok())
            .filter(|address| !reserved(*address))
            .collect())
    }
}

/// Keeps a fake address from being handed to another name while a relayed
/// connection uses it.
pub(crate) struct FakeLease {
    resolver: Arc<Resolver>,
    address: Ipv4Addr,
}

impl Drop for FakeLease {
    fn drop(&mut self) {
        if let Some(pool) = lock(&self.resolver.fake).as_mut() {
            pool.release(self.address, Instant::now());
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// The state behind `ManagedDns`, shared with background refreshes.
struct Resolver {
    policy: Arc<crate::policy::Policy>,
    vm: Option<VmDns>,
    tls: TlsConnector,
    aliases: Mutex<Aliases>,
    probe: Mutex<Probe>,
    upstreams: IdlePool<Upstream>,
    /// Connections to the direct DoH upstream for whitelisted names.
    direct_upstreams: IdlePool<Upstream>,
    direct_circuit: direct::Circuit,
    /// Validated upstream answers, reused until their TTL runs out.
    answers: Cache,
    /// Identical queries in flight share one exchange.
    flights: Flights,
    /// Exchanges at once on the chain and on the direct upstream.
    chain_slots: Slots,
    direct_slots: Slots,
    stats: Stats,
    /// Questions whose stale answer is being refreshed in the background.
    refreshing: Mutex<HashSet<Key>>,
    /// fake-ip: the address pool, whether answers use it now, and why it is
    /// unavailable when it is.
    fake: Mutex<Option<FakePool>>,
    fake_enabled: AtomicBool,
    fake_unavailable: Mutex<Option<String>>,
    search: Mutex<Vec<String>>,
}

/// One count per logical DoH exchange, including a possible reconnect.
/// Kept per VM session, never per hostname or per workstation.
#[derive(Default)]
struct VmDns {
    rechecking: AtomicBool,
    warm: warm::Stats,
    last_chain_setup: Mutex<Option<serde_json::Value>>,
    chain: AtomicU64,
    chain_ok: AtomicU64,
    direct: AtomicU64,
    direct_ok: AtomicU64,
    failed: AtomicU64,
    closed: AtomicU64,
    denied_direct: AtomicU64,
}

impl VmDns {
    fn snapshot(&self) -> serde_json::Value {
        let read = |v: &AtomicU64| v.load(Ordering::Relaxed);
        serde_json::json!({
            "rechecking": self.rechecking.load(Ordering::Acquire),
            "chain": read(&self.chain), "chain_ok": read(&self.chain_ok),
            "allowlist": read(&self.direct), "allowlist_ok": read(&self.direct_ok),
            "failed": read(&self.failed), "closed": read(&self.closed),
            "denied_direct": read(&self.denied_direct),
            "warmup": self.warm.snapshot(),
            "last_chain_setup": *lock(&self.last_chain_setup),
        })
    }
}

/// What managed DNS did, for the status report.
#[derive(Default)]
struct Stats {
    cache_hits: AtomicU64,
    cache_misses: AtomicU64,
    /// Expired answers served while a refresh ran.
    stale_served: AtomicU64,
    refreshes: AtomicU64,
    refresh_failures: AtomicU64,
    /// Refreshes not started because `MAX_REFRESHES` were already running.
    refresh_skips: AtomicU64,
    upstream_asks: AtomicU64,
    slot_timeouts: AtomicU64,
    reused: AtomicU64,
    /// Idle connections that failed when reused; a fresh one followed.
    stale_reuses: AtomicU64,
    fresh_connections: AtomicU64,
    connect_failures: AtomicU64,
    fake_answers: AtomicU64,
    fake_empty: AtomicU64,
    fake_excluded: AtomicU64,
    fake_exhausted: AtomicU64,
    /// The latest upstream exchanges, newest last.
    recent: Mutex<VecDeque<serde_json::Value>>,
}

impl Stats {
    fn record(&self, entry: serde_json::Value) {
        let mut recent = self.recent.lock().unwrap_or_else(|e| e.into_inner());
        if recent.len() == 32 {
            recent.pop_front();
        }
        recent.push_back(entry);
    }
}

fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

/// Where a query is sent. Whitelisted names try the configured direct DoH
/// upstream first, then use the authenticated chain if that path is down.
#[derive(Clone, Copy)]
enum Route<'a> {
    Chain,
    Direct(std::net::SocketAddrV4, &'a str),
}

/// One verified DoH connection over the proxy chain, kept for the next query.
struct Upstream {
    reader: BufReader<native_tls::TlsStream<DeadlineStream>>,
    uses: u32,
}

impl Upstream {
    fn post(
        &mut self,
        host: &str,
        wire: &[u8],
        budget: Duration,
    ) -> Result<http::HttpResponse, String> {
        self.reader.get_mut().get_mut().deadline = Instant::now() + budget;
        let response = post_query(&mut self.reader, host, wire)?;
        self.uses += 1;
        Ok(response)
    }

    // Only an exactly framed HTTP/1.1 exchange can return to the pool.
    fn reusable(&self, response: &http::HttpResponse) -> bool {
        response.keep_alive && self.reader.buffer().is_empty() && self.uses < MAX_UPSTREAM_USES
    }
}

/// Idle connections, most recent last. Expired ones are dropped on every use.
struct IdlePool<T> {
    idle: Mutex<Vec<(T, Instant)>>,
}

impl<T> IdlePool<T> {
    fn new() -> Self {
        Self {
            idle: Mutex::new(Vec::new()),
        }
    }

    /// The most recent idle item and how long it was idle.
    fn take(&self, now: Instant) -> Option<(T, Duration)> {
        let mut idle = self
            .idle
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        idle.retain(|(_, since)| now.saturating_duration_since(*since) < UPSTREAM_IDLE);
        idle.pop()
            .map(|(item, since)| (item, now.saturating_duration_since(since)))
    }

    fn put(&self, item: T, now: Instant) {
        self.put_if(item, now, || true);
    }

    fn put_if(&self, item: T, now: Instant, allowed: impl FnOnce() -> bool) -> bool {
        let mut idle = self
            .idle
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        idle.retain(|(_, since)| now.saturating_duration_since(*since) < UPSTREAM_IDLE);
        if idle.len() < MAX_IDLE_UPSTREAMS && allowed() {
            idle.push((item, now));
            return true;
        }
        false
    }
}

#[derive(Default)]
struct Probe {
    name: Option<String>,
    seen: bool,
}

#[derive(Default)]
struct Aliases {
    entries: HashMap<Ipv4Addr, Alias>,
    live: HashMap<String, HashMap<Ipv4Addr, Ipv4Addr>>,
    // A session-local history lets the same name/IP pair reclaim its own
    // expired alias without lending that alias to another name. The durable
    // ledger still prevents reuse across controller sessions.
    history: HashMap<(String, Ipv4Addr), Ipv4Addr>,
    ledger: AliasLedger,
}

struct Alias {
    real: Ipv4Addr,
    expires: Instant,
}

impl Resolver {
    fn new(policy: Arc<crate::policy::Policy>) -> Result<Self, String> {
        Self::with_ledger(policy, None)
    }

    fn with_ledger(
        policy: Arc<crate::policy::Policy>,
        path: Option<std::path::PathBuf>,
    ) -> Result<Self, String> {
        let mut builder = TlsConnector::builder();
        builder.min_protocol_version(Some(Protocol::Tlsv12));
        let tls = builder
            .build()
            .map_err(|e| format!("build DNS TLS connector: {e}"))?;
        // Fake addresses take the upper half of the reserved range, and the
        // durable alias ledger stays in the lower half for this session.
        // Only when fake-ip may be used: otherwise, or when the ledger has
        // already gone past the lower half, the ledger keeps the whole range.
        let mut aliases = Aliases::default();
        if let Some(path) = &path {
            aliases.ledger = AliasLedger::at(path.clone());
        }
        let (fake, fake_unavailable) = if !policy.fake_ip() {
            (None, Some("fake_ip_off_in_policy".to_owned()))
        } else {
            match path
                .as_deref()
                .map_or_else(ledger::current_high, ledger::read_alias_highwater)
            {
                Ok(high) if high <= fake::LEDGER_FLOOR => {
                    match FakePool::above(fake::LEDGER_FLOOR) {
                        Some(pool) => {
                            aliases.ledger.limit = Some(fake::LEDGER_FLOOR);
                            (Some(pool), None)
                        }
                        None => (None, Some("fake_ip_range_unavailable".to_owned())),
                    }
                }
                Ok(_) => (
                    None,
                    Some(
                        "fake_ip_range_in_use: the DNS alias ledger already uses the upper half"
                            .to_owned(),
                    ),
                ),
                Err(error) => (None, Some(format!("fake_ip_ledger_unreadable: {error}"))),
            }
        };
        Ok(Self {
            policy,
            vm: path.is_some().then(VmDns::default),
            tls,
            aliases: Mutex::new(aliases),
            probe: Mutex::new(Probe::default()),
            upstreams: IdlePool::new(),
            direct_upstreams: IdlePool::new(),
            direct_circuit: direct::Circuit::default(),
            answers: Cache::default(),
            flights: Flights::default(),
            chain_slots: Slots::default(),
            direct_slots: Slots::default(),
            stats: Stats::default(),
            refreshing: Mutex::new(HashSet::new()),
            fake: Mutex::new(fake),
            fake_enabled: AtomicBool::new(false),
            fake_unavailable: Mutex::new(fake_unavailable),
            search: Mutex::new(Vec::new()),
        })
    }

    fn is_fake(&self, address: Ipv4Addr) -> bool {
        lock(&self.fake)
            .as_ref()
            .is_some_and(|pool| pool.contains(address))
    }

    /// An answer made here instead of upstream: a fake address for a
    /// non-allowlisted A query, or no data for its AAAA, SVCB and HTTPS
    /// queries. `None` leaves the query to the upstream path.
    fn fake_answer(&self, query: &Message, wire: &[u8]) -> Option<Vec<u8>> {
        self.fake_reply(query, wire, false)
    }

    /// `fake_answer`. `quick` is the ingress thread asking: it does not
    /// reclaim an address when none is left unused, and does not count the
    /// queries it leaves to a worker, which counts them itself.
    fn fake_reply(&self, query: &Message, wire: &[u8], quick: bool) -> Option<Vec<u8>> {
        if !self.fake_enabled.load(Ordering::Acquire)
            || query.question.class != 1
            || query.dnssec
            || !matches!(query.question.kind, 1 | 28 | 64 | 65)
            || self.policy.allows_domain(&query.question.name)
        {
            return None;
        }
        // Names the chain could not carry keep real resolution too.
        if fake::excluded(&query.question.name, &lock(&self.search))
            || !crate::policy::valid_chain_name(&query.question.name)
        {
            if !quick {
                self.stats.fake_excluded.fetch_add(1, Ordering::Relaxed);
            }
            return None;
        }
        if query.question.kind != 1 {
            self.stats.fake_empty.fetch_add(1, Ordering::Relaxed);
            return fake::empty_answer(wire, query);
        }
        let address = {
            let mut fake = lock(&self.fake);
            let pool = fake.as_mut()?;
            if quick {
                pool.assign_unused(&query.question.name, Instant::now())
            } else {
                pool.assign(&query.question.name, Instant::now())
            }
        };
        match address {
            Some(address) => {
                self.stats.fake_answers.fetch_add(1, Ordering::Relaxed);
                fake::address_answer(wire, query, address)
            }
            None => {
                if !quick {
                    self.stats.fake_exhausted.fetch_add(1, Ordering::Relaxed);
                }
                None
            }
        }
    }

    /// See `ManagedDns::answer_now`. Anything it is unsure of, including a
    /// malformed query, goes to the worker, which also gives error answers.
    fn answer_now(&self, wire: &[u8]) -> Option<Vec<u8>> {
        let query = Message::query(wire).ok()?;
        if self.vm.as_ref().is_some_and(|vm| {
            vm.rechecking.load(Ordering::Acquire) || !self.policy.residential_open()
        }) {
            // The worker sends SERVFAIL for ordinary questions.
            return None;
        }
        // The readiness probe must reach the upstream, never the cache.
        if self.probe.lock().ok()?.name.as_deref() == Some(query.question.name.as_str()) {
            return None;
        }
        if let Some(answer) = self.fake_reply(&query, wire, true) {
            return Some(answer);
        }
        // An allowlisted A answer is rewritten with aliases, which needs the
        // alias ledger; an expired one needs a refresh. Both are left to the
        // worker.
        if query.question.kind == 1
            && !query.dnssec
            && self.policy.allows_domain(&query.question.name)
        {
            return None;
        }
        let key = Key::new(
            &query.question.name,
            query.question.kind,
            query.question.class,
            query.flags,
            query.dnssec,
        );
        let hit = self.answers.lookup(&key, wire, Instant::now())?;
        if hit.stale {
            return None;
        }
        let response = Message::response(&hit.wire, &query).ok()?;
        let answer = finish_answer(
            &query,
            &hit.wire,
            &response,
            false,
            &self.aliases,
            query.udp_size,
        )
        .ok()?;
        self.stats.cache_hits.fetch_add(1, Ordering::Relaxed);
        Some(answer)
    }

    fn arm_probe(&self, name: &str) -> Result<(), String> {
        let name = name.trim_end_matches('.').to_ascii_lowercase();
        if self.vm.is_some() && self.policy.allows_domain(&name) {
            return Err("vm_dns_probe_is_direct".into());
        }
        if name.is_empty()
            || name.len() > 253
            || name.split('.').any(|label| {
                label.is_empty()
                    || label.len() > 63
                    || !label
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            })
        {
            return Err("invalid DNS readiness probe name".into());
        }
        let mut probe = self.probe.lock().map_err(|_| "DNS probe lock poisoned")?;
        probe.name = Some(name);
        probe.seen = false;
        Ok(())
    }

    fn probe_seen(&self) -> bool {
        self.probe.lock().map(|probe| probe.seen).unwrap_or(false)
    }

    /// `answer_for`, with the error answer a query it could not answer gets:
    /// REFUSED or FORMERR when the query itself is turned down, SERVFAIL when
    /// the upstream path fails. Error answers never reach the cache.
    fn answer_or_error(self: &Arc<Self>, wire: &[u8], udp: bool) -> Result<Vec<u8>, Unanswered> {
        let query = Message::query(wire).map_err(|reason| Unanswered {
            reason,
            reply: wire::rejection(wire),
        })?;
        self.answer_for(&query, wire, udp)
            .map_err(|reason| Unanswered {
                reason,
                reply: wire::error_answer(wire, wire::SERVFAIL),
            })
    }

    fn answer_for(
        self: &Arc<Self>,
        query: &Message,
        wire: &[u8],
        udp: bool,
    ) -> Result<Vec<u8>, String> {
        let allowlisted = self.policy.allows_domain(&query.question.name);
        if !allowlisted && let Some(vm) = &self.vm {
            self.require_question(vm, &query.question.name)?;
        }
        let direct = query.question.kind == 1 && !query.dnssec && allowlisted;
        let limit = if udp { query.udp_size } else { MAX_DNS };
        // The readiness probe must reach the upstream through the chain, so
        // its name never comes from the cache.
        let probing = self
            .probe
            .lock()
            .map_err(|_| "DNS probe lock poisoned")?
            .name
            .as_deref()
            == Some(query.question.name.as_str());
        if !probing && let Some(answer) = self.fake_answer(query, wire) {
            return Ok(answer);
        }
        let key = Key::new(
            &query.question.name,
            query.question.kind,
            query.question.class,
            query.flags,
            query.dnssec,
        );
        let now = Instant::now();
        let cached = if probing {
            None
        } else {
            self.answers
                .lookup(&key, wire, now)
                .filter(|hit| !hit.stale || allowlisted || self.vm.is_none())
        };
        let fresh = cached.is_none();
        // Count once at the final cache decision. A miss in answer_now
        // falls through here. Probes intentionally bypass the cache.
        if fresh && !probing {
            self.stats.cache_misses.fetch_add(1, Ordering::Relaxed);
        }
        let cached = cached.map(|hit| {
            if hit.stale {
                // Answer now with the expired record and refresh it once in
                // the background, rather than make this query wait for it.
                self.stats.stale_served.fetch_add(1, Ordering::Relaxed);
                self.refresh(key.clone(), wire.to_vec());
            } else {
                self.stats.cache_hits.fetch_add(1, Ordering::Relaxed);
            }
            hit.wire
        });
        let response_wire = match cached {
            Some(response_wire) => response_wire,
            // The probe must make its own trip through the chain.
            None if probing => self.ask_upstream(query, wire)?,
            None => self
                .flights
                .run(&key, wire, || self.ask_upstream(query, wire))?,
        };
        if !allowlisted && let Some(vm) = &self.vm {
            self.require_question(vm, &query.question.name)?;
        }
        let response = Message::response(&response_wire, query)?;
        let answer = finish_answer(
            query,
            &response_wire,
            &response,
            direct,
            &self.aliases,
            limit,
        )?;
        if fresh {
            self.answers.put(key, &response_wire, now);
        }
        if !direct
            && (fresh || self.vm.is_none())
            && query.question.kind == 1
            && matches!(response.flags & 15, 0 | 3)
            && response.flags & 0x0200 == 0
        {
            let mut probe = self.probe.lock().map_err(|_| "DNS probe lock poisoned")?;
            if probe.name.as_deref() == Some(&query.question.name) {
                probe.seen = true;
            }
        }
        Ok(answer)
    }

    /// Asks the upstream again for a question whose cached answer has
    /// expired, at most once at a time, and caches what comes back.
    fn refresh(self: &Arc<Self>, key: Key, wire: Vec<u8>) {
        if !self.claim_refresh(&key) {
            return;
        }
        let resolver = Arc::clone(self);
        let refreshed = key.clone();
        let spawned = std::thread::Builder::new()
            .name("dns-refresh".into())
            .spawn(move || {
                let key = refreshed;
                let outcome = (|| {
                    let query = Message::query(&wire)?;
                    let answer = resolver
                        .flights
                        .run(&key, &wire, || resolver.ask_upstream(&query, &wire))?;
                    Message::response(&answer, &query)?;
                    resolver
                        .answers
                        .refresh(key.clone(), &answer, Instant::now());
                    Ok::<(), String>(())
                })();
                let counter = if outcome.is_ok() {
                    &resolver.stats.refreshes
                } else {
                    &resolver.stats.refresh_failures
                };
                counter.fetch_add(1, Ordering::Relaxed);
                resolver
                    .refreshing
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&key);
            });
        if spawned.is_err() {
            self.stats.refresh_failures.fetch_add(1, Ordering::Relaxed);
            self.refreshing
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&key);
        }
    }

    /// Marks `key` as being refreshed. False when it already is, or when
    /// `MAX_REFRESHES` refreshes already run: that one is skipped, the stale
    /// answer is still served, and the next query for it tries again.
    fn claim_refresh(&self, key: &Key) -> bool {
        let mut refreshing = self.refreshing.lock().unwrap_or_else(|e| e.into_inner());
        if refreshing.contains(key) {
            return false;
        }
        if refreshing.len() >= MAX_REFRESHES {
            self.stats.refresh_skips.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        refreshing.insert(key.clone())
    }

    fn direct_alias(&self, ip: Ipv4Addr) -> Result<Option<Ipv4Addr>, String> {
        // A fake address is not an alias: it is chained by name, never direct.
        if self.is_fake(ip) {
            return Ok(None);
        }
        self.aliases
            .lock()
            .map_err(|_| "DNS alias table lock poisoned".to_string())?
            .lookup(ip, Instant::now())
    }

    fn ask_upstream(&self, query: &Message, wire: &[u8]) -> Result<Vec<u8>, String> {
        self.ask_with(query, |route, waited| {
            self.guarded_exchange(route, wire, || self.exchange_via(route, wire, waited))
        })
    }

    // systemd-resolved stays available to the probe UID while ordinary
    // guest processes are fenced. Restrict its forwarded questions too.
    fn require_question(&self, vm: &VmDns, name: &str) -> Result<(), String> {
        self.require_residential(vm)?;
        if vm.rechecking.load(Ordering::Acquire)
            && !matches!(name, "my.ippure.com" | "api.ipify.org")
            && lock(&self.probe).name.as_deref() != Some(name)
        {
            vm.closed.fetch_add(1, Ordering::Relaxed);
            return Err("vm_dns_awaiting_exit".into());
        }
        Ok(())
    }

    fn require_residential(&self, vm: &VmDns) -> Result<(), String> {
        if self.policy.residential_open() {
            return Ok(());
        }
        vm.closed.fetch_add(1, Ordering::Relaxed);
        Err("residential_dialer_closed".into())
    }

    /// Enforce on the actual question at the last boundary shared by
    /// pooled and fresh DoH. No exchange, including a refresh, can grant
    /// itself permission to use the direct resolver.
    fn guarded_exchange(
        &self,
        route: Route<'_>,
        wire: &[u8],
        exchange: impl FnOnce() -> Result<Vec<u8>, String>,
    ) -> Result<Vec<u8>, String> {
        let Some(vm) = &self.vm else {
            return exchange();
        };
        let query = Message::query(wire)?;
        let (attempts, successes) = match route {
            Route::Direct(addr, tls) => {
                if self.policy.direct_dns() != Some((addr, tls))
                    || !self.policy.allows_domain(&query.question.name)
                {
                    vm.denied_direct.fetch_add(1, Ordering::Relaxed);
                    return Err("vm_dns_direct_denied".into());
                }
                (&vm.direct, &vm.direct_ok)
            }
            Route::Chain => {
                self.require_question(vm, &query.question.name)?;
                (&vm.chain, &vm.chain_ok)
            }
        };
        attempts.fetch_add(1, Ordering::Relaxed);
        let result = exchange();
        // A valid HTTPS exchange may still be a refused or incorrect DNS reply.
        if result.as_ref().is_ok_and(|wire| match route {
            Route::Direct(..) => direct_answer_usable(&query, wire),
            Route::Chain => Message::response(wire, &query)
                .is_ok_and(|r| matches!(r.flags & 15, 0 | 3) && r.flags & 0x0200 == 0),
        }) {
            successes.fetch_add(1, Ordering::Relaxed);
        } else if matches!(route, Route::Chain) {
            vm.failed.fetch_add(1, Ordering::Relaxed);
        }
        result
    }

    fn ask_with(
        &self,
        query: &Message,
        mut exchange: impl FnMut(Route, Duration) -> Result<Vec<u8>, String>,
    ) -> Result<Vec<u8>, String> {
        self.stats.upstream_asks.fetch_add(1, Ordering::Relaxed);
        if let Some((upstream, name)) = self
            .policy
            .direct_dns()
            .filter(|_| self.policy.allows_domain(&query.question.name))
            && let Some(attempt) = self.direct_circuit.begin(Instant::now())
        {
            let route = Route::Direct(upstream, name);
            // Count only completed transport exchanges, after the normal
            // fresh retry. A DNS answer may be unusable for just this name.
            if let Some((_slot, waited)) = self.acquire_slot(route)
                && attempt.current()
            {
                let answer = exchange(route, waited);
                attempt.finish(answer.is_ok(), Instant::now());
                if let Ok(answer) = answer
                    && direct_answer_usable(query, &answer)
                {
                    return Ok(answer);
                }
            }
        }
        // Never fall back to the system resolver, including during cooldown.
        let (_slot, waited) = self
            .acquire_slot(Route::Chain)
            .ok_or_else(|| "DNS upstream exchange capacity reached".to_owned())?;
        exchange(Route::Chain, waited)
    }

    fn pool(&self, route: Route) -> &IdlePool<Upstream> {
        match route {
            Route::Chain => &self.upstreams,
            Route::Direct(..) => &self.direct_upstreams,
        }
    }

    fn tls_name<'a>(&'a self, route: Route<'a>) -> &'a str {
        match route {
            Route::Chain => self.policy.dns_tls_name(),
            Route::Direct(_, name) => name,
        }
    }

    fn acquire_slot(&self, route: Route) -> Option<(flights::Slot<'_>, Duration)> {
        // A bounded number of exchanges per route: a later query takes the
        // connection an earlier one hands back instead of opening its own.
        let waiting = Instant::now();
        let (name, slots) = match route {
            Route::Chain => ("chain", &self.chain_slots),
            Route::Direct(..) => ("direct", &self.direct_slots),
        };
        let Some(slot) = slots.acquire() else {
            self.stats.slot_timeouts.fetch_add(1, Ordering::Relaxed);
            self.stats.record(serde_json::json!({
                "route": name, "kind": "slot_timeout", "ok": false,
                "slot_wait_ms": millis(waiting.elapsed()),
            }));
            return None;
        };
        Some((slot, waiting.elapsed()))
    }

    fn exchange_via(
        &self,
        route: Route,
        wire: &[u8],
        slot_wait: Duration,
    ) -> Result<Vec<u8>, String> {
        let started = Instant::now();
        let name = if matches!(route, Route::Chain) {
            "chain"
        } else {
            "direct"
        };
        let mut stale = None;
        if let Some((upstream, idle)) = self.pool(route).take(started) {
            match self.exchange_on(route, upstream, wire, REUSED_IO_DEADLINE) {
                Ok(answer) => {
                    self.stats.reused.fetch_add(1, Ordering::Relaxed);
                    self.stats.record(serde_json::json!({
                        "route": name, "kind": "reused", "ms": millis(started.elapsed()),
                        "idle_ms": millis(idle), "slot_wait_ms": millis(slot_wait),
                    }));
                    return Ok(answer);
                }
                Err(_) => {
                    self.stats.stale_reuses.fetch_add(1, Ordering::Relaxed);
                    stale = Some((idle, started.elapsed()));
                }
            }
        }
        // No idle connection, or the upstream or a proxy hop closed it while it
        // was idle. A DNS query is idempotent: send it once more on a fresh connection.
        self.stats.fresh_connections.fetch_add(1, Ordering::Relaxed);
        let result = self
            .connect_upstream(route)
            .inspect_err(|_| {
                self.stats.connect_failures.fetch_add(1, Ordering::Relaxed);
            })
            .and_then(|upstream| self.exchange_on(route, upstream, wire, IO_DEADLINE));
        self.stats.record(serde_json::json!({
            "route": name,
            "kind": if stale.is_some() { "stale_then_fresh" } else { "fresh" },
            "ms": millis(started.elapsed()),
            "stale_idle_ms": stale.map(|(idle, _)| millis(idle)),
            "stale_wasted_ms": stale.map(|(_, wasted)| millis(wasted)),
            "slot_wait_ms": millis(slot_wait),
            "ok": result.is_ok(),
        }));
        result
    }

    fn report(&self) -> serde_json::Value {
        let count = |value: &AtomicU64| value.load(Ordering::Relaxed);
        let idle =
            |pool: &IdlePool<Upstream>| pool.idle.lock().unwrap_or_else(|e| e.into_inner()).len();
        let usage = self.answers.usage();
        let hits = count(&self.stats.cache_hits);
        let stale = count(&self.stats.stale_served);
        let misses = count(&self.stats.cache_misses);
        let lookups = hits.saturating_add(stale).saturating_add(misses);
        let cache_hit_rate = if lookups == 0 {
            None
        } else {
            Some(hits as f64 / lookups as f64)
        };
        serde_json::json!({
            "cache_entries": usage.entries,
            "cache_limit_entries": cache::MAX_ENTRIES,
            "cache_bytes": usage.bytes,
            "cache_limit_bytes": cache::MAX_BYTES,
            "cache_evictions": usage.evictions,
            "cache_hits": hits,
            "cache_misses": misses,
            "cache_hit_rate": cache_hit_rate,
            "stale_served": stale,
            "active_direct": self.direct_slots.busy(),
            "direct_circuit": self.policy.direct_dns().map(|_| self.direct_circuit.report(Instant::now())),
            "active_chain": self.chain_slots.busy(),
            "limit_per_route": flights::MAX_ACTIVE,
            "refreshes": count(&self.stats.refreshes),
            "refresh_failures": count(&self.stats.refresh_failures),
            "refresh_skips": count(&self.stats.refresh_skips),
            "shared_waits": self.flights.joined(),
            "upstream_asks": count(&self.stats.upstream_asks),
            "slot_timeouts": count(&self.stats.slot_timeouts),
            "reused": count(&self.stats.reused),
            "stale_reuses": count(&self.stats.stale_reuses),
            "fresh_connections": count(&self.stats.fresh_connections),
            "connect_failures": count(&self.stats.connect_failures),
            "fake_ip": {
                "active": self.fake_enabled.load(Ordering::Acquire),
                "unavailable": lock(&self.fake_unavailable).clone(),
                "capacity": lock(&self.fake).as_ref().map(FakePool::capacity),
                "in_use": lock(&self.fake).as_ref().map(FakePool::in_use),
                "reclaimed": lock(&self.fake).as_ref().map(FakePool::reclaimed),
                "answers": count(&self.stats.fake_answers),
                "empty_answers": count(&self.stats.fake_empty),
                "excluded": count(&self.stats.fake_excluded),
                "exhausted": count(&self.stats.fake_exhausted),
            },
            "idle_chain": idle(&self.upstreams),
            "idle_direct": idle(&self.direct_upstreams),
            "recent": self.stats.recent.lock().unwrap_or_else(|e| e.into_inner()).iter().cloned().collect::<Vec<_>>(),
        })
    }

    fn connect_upstream(&self, route: Route) -> Result<Upstream, String> {
        let start = Instant::now();
        let deadline = start + IO_DEADLINE;
        let socket = match route {
            Route::Chain => self.policy.chain(self.policy.dns_upstream())?,
            Route::Direct(upstream, _) => {
                let socket = std::net::TcpStream::connect_timeout(
                    &std::net::SocketAddr::V4(upstream),
                    DIRECT_CONNECT_TIMEOUT,
                )
                .map_err(|_| "cannot connect to the direct DNS upstream".to_string())?;
                socket
                    .set_nodelay(true)
                    .map_err(|_| "cannot configure the direct DNS socket".to_string())?;
                socket
            }
        };
        let stream = DeadlineStream { socket, deadline };
        let connected = Instant::now();
        // This is a preconnected literal-address stream. The DNS hostname is
        // used only for SNI, certificate verification, and the HTTP Host field.
        let tls = self
            .tls
            .connect(self.tls_name(route), stream)
            .map_err(|_| "DNS TLS verification/handshake failed".to_string())?;
        if let (Some(vm), Route::Chain) = (&self.vm, route) {
            *lock(&vm.last_chain_setup) = Some(serde_json::json!({
                "proxy_ms": millis(connected.duration_since(start)),
                "tls_ms": millis(connected.elapsed()),
            }));
        }
        Ok(Upstream {
            reader: BufReader::new(tls),
            uses: 0,
        })
    }

    fn exchange_on(
        &self,
        route: Route,
        mut upstream: Upstream,
        wire: &[u8],
        budget: Duration,
    ) -> Result<Vec<u8>, String> {
        if let Some(vm) = &self.vm
            && matches!(route, Route::Chain)
        {
            self.require_residential(vm)?;
        }
        // Each query gets its own I/O budget, also on a connection kept from earlier.
        let response = upstream.post(self.tls_name(route), wire, budget)?;
        if let Some(vm) = &self.vm
            && matches!(route, Route::Chain)
        {
            self.require_residential(vm)?;
        }
        if upstream.reusable(&response) {
            self.pool(route).put(upstream, Instant::now());
        }
        Ok(response.body)
    }
}

impl Aliases {
    fn reap_expired(&mut self, now: Instant) {
        let expired: HashSet<_> = self
            .entries
            .iter()
            .filter_map(|(alias, entry)| (entry.expires <= now).then_some(*alias))
            .collect();
        for alias in &expired {
            self.entries.remove(alias);
        }
        self.live.retain(|_, addresses| {
            addresses.retain(|_, alias| !expired.contains(alias));
            !addresses.is_empty()
        });
    }

    fn lookup(&self, ip: Ipv4Addr, now: Instant) -> Result<Option<Ipv4Addr>, String> {
        if !reserved(ip) {
            return Ok(None);
        }
        let entry = self.entries.get(&ip).ok_or("unknown DNS session alias")?;
        if entry.expires <= now {
            return Err("expired DNS session alias".into());
        }
        Ok(Some(entry.real))
    }

    fn assign(
        &mut self,
        name: &str,
        ips: &[Ipv4Addr],
        ttl: u32,
        now: Instant,
    ) -> Result<Vec<Ipv4Addr>, String> {
        self.reap_expired(now);
        let name = name.to_owned();
        let missing: HashSet<_> = ips
            .iter()
            .filter(|ip| {
                self.live
                    .get(&name)
                    .and_then(|addresses| addresses.get(*ip))
                    .and_then(|alias| self.entries.get(alias))
                    .is_none_or(|entry| entry.expires <= now)
            })
            .copied()
            .collect();
        // Another takeover's resolver shares the durable ledger (decision 40).
        let _ledger = ledger::exclusive();
        let mut new_pairs = Vec::new();
        for ip in &missing {
            if self.history.contains_key(&(name.clone(), *ip)) {
                continue;
            }
            let key = AliasLedger::key(&name, *ip);
            if self.ledger.lookup(key)?.is_none() {
                new_pairs.push((*ip, key));
            }
        }
        if new_pairs.len() > MAX_ALIASES.saturating_sub(self.entries.len()) {
            return Err("DNS session alias capacity exhausted; restart session explicitly".into());
        }
        // Reserve every new number durably before changing the session table.
        // Expired aliases are reclaimed only for the same name/IP pair.
        let allocated = self.ledger.allocate(new_pairs.len())?;
        self.ledger.record(
            new_pairs
                .iter()
                .zip(allocated)
                .map(|((_, key), alias)| (*key, alias)),
        )?;
        let expires = now + Duration::from_secs(u64::from(ttl));
        let mut result = Vec::with_capacity(ips.len());
        for ip in ips {
            let previous = self
                .live
                .get(&name)
                .and_then(|addresses| addresses.get(ip))
                .copied();
            let alias = match previous {
                Some(alias)
                    if self
                        .entries
                        .get(&alias)
                        .is_some_and(|entry| entry.expires > now) =>
                {
                    alias
                }
                _ => match self.history.get(&(name.clone(), *ip)).copied() {
                    Some(alias) => alias,
                    None => {
                        let alias = self
                            .ledger
                            .lookup(AliasLedger::key(&name, *ip))?
                            .ok_or("DNS alias mapping missing after durable reservation")?;
                        self.history.insert((name.clone(), *ip), alias);
                        self.live
                            .entry(name.clone())
                            .or_default()
                            .insert(*ip, alias);
                        alias
                    }
                },
            };
            if let Entry::Vacant(entry) = self.entries.entry(alias) {
                entry.insert(Alias { real: *ip, expires });
                self.live
                    .entry(name.clone())
                    .or_default()
                    .insert(*ip, alias);
            }
            self.entries
                .get_mut(&alias)
                .expect("assigned DNS alias exists")
                .expires = expires;
            result.push(alias);
        }
        Ok(result)
    }
}
#[cfg(test)]
mod tests;
