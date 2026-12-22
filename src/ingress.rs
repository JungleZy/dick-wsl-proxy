use std::collections::{BTreeMap, HashMap};
use std::io::{self, Read, Write};
use std::net::{
    Ipv4Addr, Shutdown, SocketAddr, SocketAddrV4, SocketAddrV6, TcpListener, TcpStream, UdpSocket,
};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{
    Arc, Mutex, MutexGuard,
    mpsc::{self, Receiver, SyncSender},
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use socket2::{Protocol, Type};

use crate::plan::Plan as WslPlan;
use crate::policy::UdpChain;
use crate::query_bridge::Lookup;
mod metadata_lane;
use metadata_lane::{MetadataLanes, Observation};

/// The data plane needs addresses and a flow label. WSL identity and recovery
/// fields stay with the WSL controller, never synthesized for a different VM.
#[derive(Clone)]
pub(crate) struct Plan {
    pub target: String,
    pub guest: Ipv4Addr,
    pub ingress: SocketAddrV4,
    pub origins: Vec<SocketAddrV4>,
    pub cookie: u32,
    pub system_dns: Option<Ipv4Addr>,
    pub ipv6: Option<crate::plan::Ipv6Plan>,
    pub isolated_vm: bool,
}

impl From<&WslPlan> for Plan {
    fn from(p: &WslPlan) -> Self {
        Self {
            target: p.target.name.clone(),
            guest: p.guest,
            ingress: p.ingress,
            origins: p.origins.clone(),
            cookie: p.cookie,
            system_dns: p.system_dns,
            ipv6: p.ipv6.clone(),
            isolated_vm: false,
        }
    }
}

pub(crate) type VmLookup = Arc<
    dyn Fn(crate::query_bridge::LookupBatch) -> Result<crate::query_bridge::BatchOrigins, String>
        + Send
        + Sync,
>;

enum Backend<'a> {
    Wsl(&'a WslPlan),
    Vm(VmLookup),
}

mod flow_stats;
pub(crate) use flow_stats::{FinishedFlow, FlowEvent, FlowSink};
use flow_stats::{Flow, FlowStats};

/// Installed once by the desktop daemon; CLI sessions and tests leave it unset.
static FLOW_SINK: std::sync::OnceLock<FlowSink> = std::sync::OnceLock::new();

/// Every ingress bound after this call offers its finished flows to `sink`.
pub(crate) fn install_flow_sink(sink: FlowSink) -> bool {
    FLOW_SINK.set(sink).is_ok()
}

/// Finished flows not queued for persistence because the queue was full.
pub(crate) fn flow_sink_dropped() -> Option<u64> {
    FLOW_SINK.get().map(FlowSink::dropped)
}
mod metadata_timing;
use metadata_timing::{ChainTiming, Timings};
mod udp_admission;
use udp_admission::{Retirement as UdpRetirement, UdpActivity};
mod udp_pump;
use udp_pump::UdpPump;
mod udp_chain_setup;
use udp_chain_setup::{ChainSetups, Hold, Ready, Refused};
mod tcp;
use tcp::{exhausted, forward_tcp, transient};
mod ipv6;

/// Pending guest connections the kernel queues before `accept`.
const LISTEN_BACKLOG: i32 = 128;
const MAX_UDP: usize = 128;
const ACCEPT_BATCH: usize = 16;
/// Guest connections held at once while their source port is still released.
const MAX_WAITING_TCP: usize = 64;
/// How long a reused guest source port may wait for the previous relay to finish.
const PEER_REUSE_WAIT: Duration = Duration::from_millis(200);
const UDP_BATCH: usize = crate::query_bridge::MAX_LOOKUPS;
const MAX_DNS_UDP: usize = 256;
const BUFFER_SIZE: usize = 16 * 1024;
const POLL_INTERVAL: Duration = Duration::from_millis(5);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
// A conntrack snapshot is a per-packet authorization check. A stalled WSL
// helper must fail the affected flow quickly instead of freezing the UDP loop
// for the helper's full transport deadline.
const METADATA_WAIT_TIMEOUT: Duration = Duration::from_secs(4);
/// A DNS-over-TCP client may wait this long between queries.
const DNS_TCP_IDLE_TIMEOUT: Duration = Duration::from_secs(120);
/// Pause after the system ran out of sockets or buffers, so a still-readable
/// listener does not turn the loop into a busy retry.
const RESOURCE_BACKOFF: Duration = Duration::from_millis(50);
/// How long the accept loop waits for a connection when it holds none back.
/// It bounds how soon that loop notices a stop.
const ACCEPT_IDLE_WAIT: Duration = Duration::from_millis(50);
const MAX_ERROR_BYTES: usize = 512;

/// Owns both exclusive ingress binds and every forwarding worker.
///
/// Payloads are opaque: there is deliberately no destination-hint protocol.
/// Only an authenticated kernel lookup of the actual socket peer selects an origin.
/// The separate lease holder retains duplicate binds until the controller restores
/// kernel state, even after this owner stops or the controller crashes.
pub struct Ingress {
    shared: Arc<Shared>,
    worker: Option<JoinHandle<Result<(), String>>>,
    ipv6_worker: Option<JoinHandle<Result<(), String>>>,
}

impl Ingress {
    pub fn bind(
        plan: &WslPlan,
        runtime: Option<Arc<crate::managed::Runtime>>,
    ) -> Result<Self, String> {
        Self::bind_backend(&Plan::from(plan), runtime, Backend::Wsl(plan))
    }

    pub(crate) fn bind_vm(
        plan: &Plan,
        runtime: Arc<crate::managed::Runtime>,
        lookup: VmLookup,
    ) -> Result<Self, String> {
        if !plan.isolated_vm
            || plan.ipv6.is_some()
            || plan.guest == *plan.ingress.ip()
            || !runtime.dns.is_vm()
        {
            return Err("invalid_vm_ingress".into());
        }
        Self::bind_backend(plan, Some(runtime), Backend::Vm(lookup))
    }

    fn bind_backend(
        plan: &Plan,
        runtime: Option<Arc<crate::managed::Runtime>>,
        backend: Backend<'_>,
    ) -> Result<Self, String> {
        validate(plan)?;
        if plan.system_dns.is_some() != runtime.is_some() {
            return Err("M2 ingress requires exactly one matching policy runtime".into());
        }
        let tcp = crate::ports::bind_exclusive(plan.ingress, Type::STREAM, Protocol::TCP)
            .map_err(|e| format!("bind TCP ingress {}: {e}", plan.ingress))?;
        let udp = crate::ports::bind_exclusive(plan.ingress, Type::DGRAM, Protocol::UDP)
            .map_err(|e| format!("bind UDP ingress {}: {e}", plan.ingress))?;
        tcp.listen(LISTEN_BACKLOG)
            .map_err(|e| format!("listen on TCP ingress: {e}"))?;
        tcp.set_nonblocking(true)
            .map_err(|e| format!("configure TCP ingress: {e}"))?;
        udp.set_nonblocking(true)
            .map_err(|e| format!("configure UDP ingress: {e}"))?;
        let ipv6_sockets = if let Some(ipv6) = &plan.ipv6 {
            let tcp6 = crate::ports::bind_exclusive_v6(ipv6.ingress, Type::STREAM, Protocol::TCP)
                .map_err(|e| format!("bind IPv6 TCP ingress {}: {e}", ipv6.ingress))?;
            let udp6 = crate::ports::bind_exclusive_v6(ipv6.ingress, Type::DGRAM, Protocol::UDP)
                .map_err(|e| format!("bind IPv6 UDP ingress {}: {e}", ipv6.ingress))?;
            tcp6.listen(LISTEN_BACKLOG)
                .map_err(|e| format!("listen on IPv6 TCP ingress: {e}"))?;
            tcp6.set_nonblocking(true)
                .map_err(|e| format!("configure IPv6 TCP ingress: {e}"))?;
            udp6.set_nonblocking(true)
                .map_err(|e| format!("configure IPv6 UDP ingress: {e}"))?;
            Some((tcp6, udp6))
        } else {
            None
        };
        // Authenticate both metadata lanes before handing duplicate binds
        // to the lease owner. A failed handshake must not leave a custody lease.
        // Limits are fixed for this takeover: a later policy change applies
        // to the next start or switch.
        let limits = runtime
            .as_ref()
            .map_or_else(crate::policy::Limits::default, |runtime| {
                runtime.policy.limits()
            });
        let shared = Arc::new(Shared::for_plan(plan, limits));
        let (bridge, lease) = match backend {
            Backend::Wsl(wsl) => {
                let bridge = MetadataLanes::start(wsl, &shared.stopping, limits.max_tcp)?;
                crate::lease::reserve(
                    wsl,
                    &tcp,
                    &udp,
                    ipv6_sockets.as_ref().map(|(tcp, udp)| (tcp, udp)),
                )?;
                (bridge, Some(wsl))
            }
            // VM ownership is enforced by the isolated switch, guest watchdog
            // and the VM supervisor. Never start a WSL journal custodian here.
            Backend::Vm(query) => (
                MetadataLanes::vm(query, &shared.stopping, limits.max_tcp)?,
                None,
            ),
        };

        *lock(&shared.bridge) = Some(bridge);
        let worker_shared = Arc::clone(&shared);
        let plan = Arc::new(plan.clone());
        let worker_plan = Arc::clone(&plan);
        let worker_runtime = runtime.clone();
        let worker = match thread::Builder::new()
            .name("m1-ingress".into())
            .spawn(move || {
                let result = run(
                    worker_plan,
                    tcp.into(),
                    udp.into(),
                    Arc::clone(&worker_shared),
                    worker_runtime,
                );
                if let Err(error) = &result {
                    worker_shared.fail(error.clone());
                }
                result
            }) {
            Ok(worker) => worker,
            Err(error) => {
                shared.request_stop();
                // Take it out first: closing joins the metadata threads, and the
                // lock must not be held meanwhile.
                let bridge = lock(&shared.bridge).take();
                if let Some(bridge) = bridge {
                    let _ = bridge.close();
                }
                if let Some(owner) = lease {
                    let _ = crate::lease::release(owner);
                }
                return Err(format!("start ingress worker: {error}"));
            }
        };
        let ipv6_worker = if let Some((tcp6, udp6)) = ipv6_sockets {
            let worker_shared = Arc::clone(&shared);
            let worker_plan = Arc::clone(&plan);
            let runtime = runtime.clone();
            match thread::Builder::new()
                .name("m1-ingress-ipv6".into())
                .spawn(move || {
                    let result = ipv6::run(
                        worker_plan,
                        tcp6.into(),
                        udp6.into(),
                        Arc::clone(&worker_shared),
                        runtime,
                    );
                    // IPv4 keeps forwarding; `health` reports this cause
                    // instead of a bare "stopped unexpectedly".
                    if let Err(error) = &result {
                        worker_shared.record_failure(error.clone());
                    }
                    result
                }) {
                Ok(worker) => Some(worker),
                Err(error) => {
                    shared.request_stop();
                    let _ = worker.join();
                    let bridge = lock(&shared.bridge).take();
                    if let Some(bridge) = bridge {
                        let _ = bridge.close();
                    }
                    if let Some(owner) = lease {
                        let _ = crate::lease::release(owner);
                    }
                    return Err(format!("start IPv6 ingress worker: {error}"));
                }
            }
        } else {
            None
        };
        Ok(Self {
            shared,
            worker: Some(worker),
            ipv6_worker,
        })
    }

    /// Stops forwarding, joins all workers, and releases this owner's binds.
    /// Metadata queries and connects have bounded deadlines. The metadata helpers
    /// are closed only after every forwarding worker has drained.
    pub fn stop(&mut self) -> Result<(), String> {
        self.shared.request_stop();
        if let Some(worker) = self.worker.take() {
            match worker.join() {
                Ok(Ok(())) => {}
                Ok(Err(error)) => self.shared.fail(error),
                Err(_) => self.shared.fail("ingress worker panicked".into()),
            }
        }
        if let Some(worker) = self.ipv6_worker.take() {
            match worker.join() {
                Ok(Ok(())) => {}
                Ok(Err(error)) => self.shared.fail(error),
                Err(_) => self.shared.fail("IPv6 ingress worker panicked".into()),
            }
        }
        // In a 2024 `if let` the scrutinee's guard would live through the whole
        // block, holding the lock while `close` joins the metadata threads and
        // ends both helpers. Take the bridge out first.
        let bridge = lock(&self.shared.bridge).take();
        if let Some(bridge) = bridge
            && let Err(error) = bridge.close()
        {
            self.shared.fail(error);
        }
        // Report the old forwarding failure once. All handles are joined; a retry
        // must be able to finish releasing the custody socket and recovery journal.
        match lock(&self.shared.failure).take() {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    pub(crate) fn helper_exited(&self) -> bool {
        lock(&self.shared.bridge)
            .as_ref()
            .is_none_or(MetadataLanes::helper_exited)
    }

    pub fn health(&self) -> Result<(), String> {
        if let Some(error) = lock(&self.shared.failure).as_ref() {
            return Err(error.clone());
        }
        match self.worker.as_ref() {
            Some(worker) if !worker.is_finished() && !self.shared.is_stopping() => {
                if self
                    .ipv6_worker
                    .as_ref()
                    .is_some_and(|worker| worker.is_finished())
                {
                    Err("IPv6 ingress worker stopped unexpectedly".into())
                } else {
                    Ok(())
                }
            }
            Some(_) => Err("ingress worker stopped unexpectedly".into()),
            None => Err("ingress is stopped".into()),
        }
    }

    pub fn diagnostics(&self) -> serde_json::Value {
        let active_tcp = lock(&self.shared.active).len();
        let (connections, traffic) = self.shared.flows.snapshot();
        let mut report = serde_json::json!({
            "active_tcp": active_tcp,
            "healthy": self.health().is_ok(),
            "active_dns_udp": self.shared.dns_udp_active.load(Ordering::Acquire),
            "stopping": self.shared.is_stopping(),
            "counters": &*lock(&self.shared.counters),
            "metadata_latency": lock(&self.shared.timing).snapshot(),
            "metadata_lanes": lock(&self.shared.bridge).as_ref().map(MetadataLanes::snapshot),
            "chain_setup": {"tcp": self.shared.tcp_setup.snapshot(), "udp": self.shared.udp_setup.snapshot()},
        });
        report["connections"] = connections;
        report["traffic"] = traffic;
        report
    }

    /// VM-only monitoring separates permitted exceptions from refused routes.
    pub(crate) fn vm_isolation(&self, runtime: &crate::managed::Runtime) -> serde_json::Value {
        let dns = runtime.dns.vm_isolation().unwrap_or_default();
        let count = |n: &AtomicU64| n.load(Ordering::Relaxed);
        let stats = &self.shared.vm;
        let denied = count(&stats.denied_direct);
        let direct_udp = lock(&self.shared.counters).direct_udp;
        let strict = runtime.policy.residential_only();
        let allowlist_tcp = count(&stats.allowlist_tcp);
        serde_json::json!({
            "enforced": runtime.policy.residential_open() && dns["denied_direct"] == 0
                && denied == 0 && direct_udp == 0
                && (!strict || (allowlist_tcp == 0 && dns["allowlist"] == 0)),
            "residential_only":strict,
            "dns":dns, "allowlist_tcp": allowlist_tcp,
            "allowlist_tcp_ok": count(&stats.allowlist_tcp_ok),
            "denied_direct":denied, "direct_udp":direct_udp,
            "chain_tcp_failed":count(&stats.chain_tcp_failed),
        })
    }

    pub(crate) fn vm_failed_connects(&self) -> u64 {
        self.shared.vm.chain_tcp_failed.load(Ordering::Relaxed)
    }

    pub(crate) fn reset_vm_flows(&self) {
        self.shared.vm.epoch.fetch_add(1, Ordering::Release);
        self.shared.disconnect_tcp();
    }

    pub(crate) fn chain_tcp_attempts(&self) -> u64 {
        lock(&self.shared.counters).chain_tcp
    }
}

impl Drop for Ingress {
    fn drop(&mut self) {
        if self.worker.is_some()
            && let Err(error) = self.stop()
        {
            eprintln!("M1 ingress shutdown: {error}");
        }
    }
}

fn validate(plan: &Plan) -> Result<(), String> {
    let valid_ip = |ip: Ipv4Addr| !ip.is_unspecified() && !ip.is_multicast() && !ip.is_broadcast();
    if plan.cookie == 0
        || !valid_ip(plan.guest)
        || !valid_ip(*plan.ingress.ip())
        || plan.ingress.port() == 0
        || plan.origins.is_empty() != plan.system_dns.is_some()
        || plan.system_dns.is_some_and(|ip| !valid_ip(ip))
        || plan
            .origins
            .iter()
            .any(|origin| !valid_ip(*origin.ip()) || origin.port() == 0 || *origin == plan.ingress)
    {
        return Err("invalid ingress plan or origin enumeration".into());
    }
    Ok(())
}

// A panicking worker must not poison the shutdown path and strand owned sockets.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poison| poison.into_inner())
}

struct ActiveTcp {
    client: TcpStream,
    origin: Option<TcpStream>,
}

#[derive(Default, serde::Serialize)]
struct HealthCounters {
    metadata_queries: u64,
    metadata_successes: u64,
    metadata_tcp_failures: u64,
    metadata_udp_failures: u64,
    metadata_transport_failures: u64,
    tcp_failures: u64,
    /// Relayed TCP connections the guest application itself reset or aborted.
    tcp_client_resets: u64,
    udp_failures: u64,
    direct_tcp: u64,
    direct_udp: u64,
    chain_tcp: u64,
    chain_udp: u64,
    dns_tcp: u64,
    dns_udp: u64,
    rejected_tcp: u64,
    rejected_udp: u64,
    dns_udp_capacity_rejections: u64,
    tcp_capacity_rejections: u64,
    udp_capacity_rejections: u64,
    udp_chain_setup_rejections: u64,
    udp_chain_backoff_drops: u64,
    udp_chain_buffer_drops: u64,
    udp_quiet_reclaims: u64,
    udp_idle_expirations: u64,
    udp_idle_with_response_debt: u64,
    last_error: Option<String>,
}

#[derive(Default)]
struct VmCounters {
    allowlist_tcp: AtomicU64,
    allowlist_tcp_ok: AtomicU64,
    denied_direct: AtomicU64,
    chain_tcp_failed: AtomicU64,
    epoch: AtomicU64,
}

struct Shared {
    vm: VmCounters,
    limits: crate::policy::Limits,
    stopping: Arc<AtomicBool>,
    failure: Mutex<Option<String>>,
    active: Mutex<HashMap<SocketAddrV4, ActiveTcp>>,
    bridge: Mutex<Option<MetadataLanes>>,
    dns_udp_active: std::sync::atomic::AtomicUsize,
    counters: Mutex<HealthCounters>,
    timing: Mutex<Timings>,
    tcp_setup: ChainTiming,
    udp_setup: Arc<ChainTiming>,
    flows: Arc<FlowStats>,
}

impl Shared {
    #[cfg(test)]
    fn new() -> Self {
        Self::with_flows(FlowStats::new(), crate::policy::Limits::default())
    }

    /// Flows of a bound ingress are tagged with the target and, in the desktop
    /// daemon, also offered to the installed persistence sink.
    fn for_plan(plan: &Plan, limits: crate::policy::Limits) -> Self {
        Self::with_flows(
            FlowStats::recording(Some(plan.target.as_str().into()), FLOW_SINK.get().cloned()),
            limits,
        )
    }

    fn with_flows(flows: FlowStats, limits: crate::policy::Limits) -> Self {
        Self {
            vm: VmCounters::default(),
            limits,
            stopping: Arc::new(AtomicBool::new(false)),
            failure: Mutex::new(None),
            active: Mutex::new(HashMap::new()),
            bridge: Mutex::new(None),
            dns_udp_active: std::sync::atomic::AtomicUsize::new(0),
            counters: Mutex::new(HealthCounters::default()),
            timing: Mutex::default(),
            tcp_setup: ChainTiming::default(),
            udp_setup: Arc::default(),
            flows: Arc::new(flows),
        }
    }

    fn is_stopping(&self) -> bool {
        self.stopping.load(Ordering::Acquire)
    }

    fn request_stop(&self) {
        self.stopping.store(true, Ordering::Release);
        self.disconnect_tcp();
    }

    fn disconnect_tcp(&self) {
        for active in lock(&self.active).values() {
            let _ = active.client.shutdown(Shutdown::Both);
            if let Some(origin) = &active.origin {
                let _ = origin.shutdown(Shutdown::Both);
            }
        }
    }

    /// Keeps the first failure for `health` and `stop` without stopping the
    /// other workers.
    fn record_failure(&self, error: String) {
        lock(&self.failure).get_or_insert(error);
    }

    fn fail(&self, error: String) {
        self.record_failure(error);
        self.request_stop();
    }

    fn record_metadata_result<T>(&self, protocol: &str, result: &Result<T, String>) {
        let mut counters = lock(&self.counters);
        counters.metadata_queries = counters.metadata_queries.saturating_add(1);
        match result {
            Ok(_) => {
                counters.metadata_successes = counters.metadata_successes.saturating_add(1);
            }
            Err(error) => {
                let failures = if protocol == "tcp" {
                    &mut counters.metadata_tcp_failures
                } else {
                    &mut counters.metadata_udp_failures
                };
                *failures = failures.saturating_add(1);
                if error.starts_with("query_transport_") {
                    counters.metadata_transport_failures =
                        counters.metadata_transport_failures.saturating_add(1);
                }
            }
        }
    }

    fn record_metadata(&self, protocol: &str, result: &Result<SocketAddrV4, String>) {
        self.record_metadata_result(protocol, result);
    }

    fn record_metadata_v6(&self, protocol: &str, result: &Result<SocketAddrV6, String>) {
        self.record_metadata_result(protocol, result);
    }

    fn record_error(&self, protocol: &str, mut error: String) {
        let mut counters = lock(&self.counters);
        let failures = if protocol == "tcp" {
            &mut counters.tcp_failures
        } else {
            &mut counters.udp_failures
        };
        *failures = failures.saturating_add(1);
        // Diagnostics contain no wire payloads, domain names, or policy/chain
        // errors; remove terminal controls from local transport errors as well.
        error.retain(|character| !character.is_control());
        let mut end = error.len().min(MAX_ERROR_BYTES);
        while !error.is_char_boundary(end) {
            end -= 1;
        }
        error.truncate(end);
        counters.last_error = Some(error);
    }

    /// A full table closes the accepted guest connection instead of queueing it.
    /// The application only sees a reset, so count the refusal, keep a failed
    /// connection record and leave a readable last error for diagnostics.
    fn reject_tcp_at_capacity(&self) {
        {
            let mut counters = lock(&self.counters);
            counters.tcp_capacity_rejections = counters.tcp_capacity_rejections.saturating_add(1);
        }
        self.reject_tcp(
            "capacity_limit",
            format!(
                "tcp_capacity_reached: {} concurrent TCP connections in use; new connection closed",
                self.limits.max_tcp
            ),
        );
    }

    fn record_client_reset(&self) {
        let mut counters = lock(&self.counters);
        counters.tcp_client_resets = counters.tcp_client_resets.saturating_add(1);
    }

    fn reject_tcp(&self, reason: &'static str, error: String) {
        let flow = self.flows.begin("tcp");
        flow.selected("reject", reason);
        flow.stage("connect");
        flow.failed();
        self.record_error("tcp", error);
    }

    fn peer_registered(&self, peer: SocketAddrV4) -> bool {
        lock(&self.active).contains_key(&peer)
    }

    fn reject_peer_busy(&self) {
        self.reject_tcp(
            "peer_busy",
            "tcp_peer_still_registered: the previous connection from this guest port is still closing; new connection closed".into(),
        );
    }

    fn register(
        self: &Arc<Self>,
        peer: SocketAddrV4,
        client: &TcpStream,
    ) -> Result<Option<TcpRegistration>, String> {
        let mut active = lock(&self.active);
        if self.is_stopping() {
            return Ok(None);
        }
        if active.contains_key(&peer) {
            // The guest reused a source port while the previous connection's
            // relay is still draining. Refuse visibly instead of silently.
            drop(active);
            self.reject_peer_busy();
            return Ok(None);
        }
        if active.len() >= self.limits.max_tcp {
            drop(active);
            self.reject_tcp_at_capacity();
            return Ok(None);
        }
        let client = client
            .try_clone()
            .map_err(|e| format!("retain TCP shutdown handle: {e}"))?;
        active.insert(
            peer,
            ActiveTcp {
                client,
                origin: None,
            },
        );
        Ok(Some(TcpRegistration {
            shared: Arc::clone(self),
            peer,
            flow: self.flows.begin("tcp"),
        }))
    }
}

struct TcpRegistration {
    shared: Arc<Shared>,
    peer: SocketAddrV4,
    flow: Flow,
}

impl TcpRegistration {
    fn attach_origin(&self, origin: &TcpStream) -> Result<(), String> {
        let mut active = lock(&self.shared.active);
        if self.shared.is_stopping() {
            let _ = origin.shutdown(Shutdown::Both);
            return Err("ingress is stopping".into());
        }
        let entry = active
            .get_mut(&self.peer)
            .ok_or_else(|| "TCP shutdown registration disappeared".to_string())?;
        entry.origin = Some(
            origin
                .try_clone()
                .map_err(|e| format!("retain origin shutdown handle: {e}"))?,
        );
        Ok(())
    }
}

impl Drop for TcpRegistration {
    fn drop(&mut self) {
        lock(&self.shared.active).remove(&self.peer);
    }
}

struct TcpWorkers {
    shared: Arc<Shared>,
    handles: Vec<JoinHandle<()>>,
}

impl TcpWorkers {
    fn reap(&mut self) -> Result<(), String> {
        let mut index = 0;
        while index < self.handles.len() {
            if self.handles[index].is_finished() {
                if self.handles.swap_remove(index).join().is_err() {
                    return Err("TCP forwarding worker panicked".into());
                }
            } else {
                index += 1;
            }
        }
        Ok(())
    }
}

impl Drop for TcpWorkers {
    fn drop(&mut self) {
        // This guard also runs if the listener panics: dropping join handles alone
        // would detach live forwarding threads and violate stop's ownership rule.
        self.shared.request_stop();
        for handle in self.handles.drain(..) {
            if handle.join().is_err() {
                self.shared.fail("TCP forwarding worker panicked".into());
            }
        }
    }
}

fn valid_peer(plan: &Plan, peer: SocketAddr) -> bool {
    peer.port() != 0
        && match peer {
            SocketAddr::V4(peer) => peer.ip() == &plan.guest,
            SocketAddr::V6(peer) => plan.ipv6.as_ref().is_some_and(|v6| peer.ip() == &v6.guest),
        }
}

/// Submit under the lifecycle lock, then release it before waiting. A stalled
/// helper must never hold up the other protocol or the protection watcher.
fn submit_metadata<T>(
    shared: &Shared,
    submit: impl FnOnce(&MetadataLanes) -> Result<T, String>,
) -> Result<T, String> {
    let lanes = lock(&shared.bridge);
    submit(
        lanes
            .as_ref()
            .ok_or("query_transport_closed: metadata bridge is closed")?,
    )
}

fn wait_metadata<T>(
    rx: &Receiver<T>,
    timeout: Duration,
    shared: &Shared,
    protocol: &str,
) -> Result<T, String> {
    rx.recv_timeout(timeout).map_err(|error| match error {
        mpsc::RecvTimeoutError::Timeout => {
            lock(&shared.timing).timeout(protocol);
            "query_transport_timeout".to_owned()
        }
        std::sync::mpsc::RecvTimeoutError::Disconnected => {
            "query_transport_dispatch_closed".to_owned()
        }
    })
}

fn lookup_one(plan: &Plan, key: Lookup, shared: &Shared) -> Result<Observation, String> {
    if shared.is_stopping() || !valid_peer(plan, key.peer) {
        return Err("unauthorized ingress peer or stopped ingress".into());
    }
    let reply = submit_metadata(shared, |lanes| lanes.submit(key))?;
    wait_metadata(&reply, METADATA_WAIT_TIMEOUT, shared, key.protocol)
}

fn destination(
    plan: &Plan,
    protocol: &'static str,
    peer: SocketAddrV4,
    shared: &Shared,
) -> Result<SocketAddrV4, String> {
    let started = Instant::now();
    let observation = lookup_one(
        plan,
        Lookup {
            protocol,
            peer: peer.into(),
        },
        shared,
    );
    finish_observation(plan, protocol, started, observation, shared)
}

struct DestinationGroup {
    started: Instant,
    observations: Result<Observations, String>,
}

enum Observations {
    One(Option<Observation>),
    Batch(std::vec::IntoIter<Observation>),
}

impl DestinationGroup {
    fn take_observation(&mut self) -> Result<Observation, String> {
        match &mut self.observations {
            Ok(Observations::One(one)) => one.take(),
            Ok(Observations::Batch(batch)) => batch.next(),
            Err(error) => return Err(error.clone()),
        }
        .ok_or_else(|| "query_transport_incomplete_group".to_owned())
    }

    fn next(&mut self, plan: &Plan, shared: &Shared) -> Result<SocketAddrV4, String> {
        finish_observation(plan, "udp", self.started, self.take_observation(), shared)
    }

    fn next_v6(&mut self, plan: &Plan, shared: &Shared) -> Result<SocketAddrV6, String> {
        finish_observation_v6(plan, "udp", self.started, self.take_observation(), shared)
    }
}

/// One synchronous caller per UDP loop. Reuse its empty response channel
/// only after consuming the exact reply. Timeout or enqueue failure drops
/// both ends, so a late response can never authorize a subsequent packet.
#[derive(Default)]
struct UdpQueries {
    reply: Option<(SyncSender<Observation>, Receiver<Observation>)>,
}

impl UdpQueries {
    fn single(
        &mut self,
        key: Lookup,
        shared: &Shared,
        timeout: Duration,
    ) -> Result<Observation, String> {
        let (tx, rx) = self.reply.take().unwrap_or_else(|| mpsc::sync_channel(1));
        submit_metadata(shared, |lanes| lanes.submit_datagram(key, tx.clone()))?;
        let observation = wait_metadata(&rx, timeout, shared, "udp")?;
        self.reply = Some((tx, rx));
        Ok(observation)
    }

    fn lookup(&mut self, plan: &Plan, keys: &[Lookup], shared: &Shared) -> DestinationGroup {
        let started = Instant::now();
        let observations = if shared.is_stopping()
            || keys
                .iter()
                .any(|key| key.protocol != "udp" || !valid_peer(plan, key.peer))
        {
            Err("unauthorized ingress peer or stopped ingress".into())
        } else if let [key] = keys {
            self.single(*key, shared, METADATA_WAIT_TIMEOUT)
                .map(|obs| Observations::One(Some(obs)))
        } else {
            submit_metadata(shared, |lanes| lanes.submit_group(keys))
                .and_then(|rx| wait_metadata(&rx, METADATA_WAIT_TIMEOUT, shared, "udp"))
                .and_then(|obs| {
                    if obs.len() == keys.len() {
                        Ok(Observations::Batch(obs.into_iter()))
                    } else {
                        Err("query_transport_incomplete_group".to_owned())
                    }
                })
        };
        DestinationGroup {
            started,
            observations,
        }
    }
}

fn finish_observation(
    plan: &Plan,
    protocol: &str,
    started: Instant,
    observation: Result<Observation, String>,
    shared: &Shared,
) -> Result<SocketAddrV4, String> {
    let result = observation
        .and_then(|obs| {
            lock(&shared.timing).observe(
                protocol,
                obs.started.saturating_duration_since(started),
                obs.elapsed,
                obs.batch,
                obs.guest_us,
            );
            obs.origin
        })
        .and_then(|origin| {
            let SocketAddr::V4(origin) = origin else {
                return Err("IPv6 origin requires the IPv6 ingress path".into());
            };
            let ip = *origin.ip();
            if shared.is_stopping()
                || origin == plan.ingress
                || origin.port() == 0
                || ip.is_unspecified()
                || ip.is_multicast()
                || ip.is_broadcast()
                || (plan.system_dns.is_none() && !plan.origins.contains(&origin))
            {
                Err("origin lookup is no longer authorized".into())
            } else {
                Ok(origin)
            }
        });
    shared.record_metadata(protocol, &result);
    result
}

fn finish_observation_v6(
    plan: &Plan,
    protocol: &str,
    started: Instant,
    observation: Result<Observation, String>,
    shared: &Shared,
) -> Result<SocketAddrV6, String> {
    let result = observation
        .and_then(|obs| {
            lock(&shared.timing).observe(
                protocol,
                obs.started.saturating_duration_since(started),
                obs.elapsed,
                obs.batch,
                obs.guest_us,
            );
            obs.origin
        })
        .and_then(|origin| {
            let SocketAddr::V6(origin) = origin else {
                return Err("IPv4 origin requires the IPv4 ingress path".into());
            };
            let Some(ipv6) = &plan.ipv6 else {
                return Err("IPv6 ingress identity is unavailable".into());
            };
            if shared.is_stopping()
                || origin == ipv6.ingress
                || origin.port() == 0
                || origin.ip().is_unspecified()
                || origin.ip().is_multicast()
                || origin.ip().is_loopback()
                || origin.ip().to_ipv4_mapped().is_some()
                || origin.ip().is_unicast_link_local()
            {
                Err("IPv6 origin lookup is no longer authorized".into())
            } else {
                Ok(origin)
            }
        });
    shared.record_metadata_v6(protocol, &result);
    result
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Route {
    Dns,
    Direct(SocketAddrV4),
    /// Chained to this address: the original one, or the real address behind
    /// a domain alias for UDP.
    Chain(SocketAddrV4),
    /// A fake-ip address: chained by the name it stands for.
    ChainName,
}

// This runs only after the kernel metadata bridge has authorized the peer and
// original endpoint. DNS aliases are never inferred from application payloads.
fn route_details(
    plan: &Plan,
    runtime: Option<&crate::managed::Runtime>,
    protocol: &str,
    original: SocketAddrV4,
) -> Result<(Route, &'static str), String> {
    let Some(runtime) = runtime else {
        // A scoped/M1 ingress has no residential policy and is rejected by
        // the product build. The fixture path remains available to unit tests
        // that exercise socket ownership and shutdown without a proxy.
        #[cfg(test)]
        return Ok((Route::Direct(original), "enumerated_origin"));
        #[cfg(not(test))]
        return Err("residential_policy_required".into());
    };
    if plan.system_dns == Some(*original.ip()) && original.port() == 53 {
        return Ok((Route::Dns, "system_dns"));
    }
    if original.port() == 53 {
        return Err("alternate plaintext DNS destination rejected".into());
    }
    if plan.isolated_vm && protocol == "udp" && !runtime.policy.residential_open() {
        return Err("vm_udp_residential_closed".into());
    }
    if plan.isolated_vm
        && protocol == "udp"
        && runtime.policy.residential_only()
        && let Some(reason) = runtime.udp_chain_refusal()
    {
        return Err(reason.into());
    }
    if original == plan.ingress || runtime.policy.is_reserved_endpoint(original) {
        return Err("reserved business endpoint rejected".into());
    }
    // Before aliases: a fake address must never be chained or dialled as an
    // address. One no name stands behind any more is refused.
    if runtime.dns.is_fake(*original.ip()) {
        return runtime
            .dns
            .fake_name(*original.ip())
            .map(|_| (Route::ChainName, "fake_ip"))
            .ok_or_else(|| "unknown or reclaimed fake address rejected".into());
    }
    let alias = runtime
        .dns
        .direct_alias(*original.ip())
        .map_err(|_| "unknown or expired managed DNS alias rejected".to_string())?;
    let actual = SocketAddrV4::new(alias.unwrap_or(*original.ip()), original.port());
    if actual == plan.ingress
        || runtime.policy.is_reserved_endpoint(actual)
        || (plan.isolated_vm
            && (actual.ip().is_private()
                || actual.ip().is_loopback()
                || actual.ip().is_link_local()
                || actual.ip().is_unspecified()
                || actual.ip().is_multicast()
                || actual.ip().is_broadcast()))
    {
        return Err("reserved resolved business endpoint rejected".into());
    }
    let allowlisted = if runtime.policy.residential_only() {
        None
    } else if alias.is_some() {
        Some("domain_alias")
    } else if runtime.policy.allows_ip(*actual.ip()) {
        Some("ip_or_cidr")
    } else {
        None
    };
    match allowlisted {
        // The explicit whitelist is the deliberate local-network exception.
        // It is limited to TCP. UDP stays on the residential path even when
        // its address is allowlisted, because a direct STUN flow would expose
        // the Windows source address through WebRTC.
        Some(reason) if protocol == "tcp" => Ok((Route::Direct(actual), reason)),
        Some(_) => Ok((Route::Chain(actual), "allowlist_udp")),
        None => Ok((Route::Chain(actual), "default_chain")),
    }
}

fn route(
    plan: &Plan,
    runtime: Option<&crate::managed::Runtime>,
    protocol: &str,
    original: SocketAddrV4,
) -> Result<Route, String> {
    route_details(plan, runtime, protocol, original).map(|(route, _)| route)
}

/// Check the resolved endpoint immediately before dialing. A DNS alias
/// authorizes only this session's mapped address at the original port.
fn vm_direct_allowed(
    runtime: Option<&crate::managed::Runtime>,
    original: SocketAddrV4,
    target: SocketAddrV4,
) -> bool {
    let Some(runtime) = runtime else { return false };
    if runtime.policy.residential_only()
        || target.port() != original.port()
        || target.port() == 53
        || runtime.policy.is_reserved_endpoint(target)
        || runtime.dns.is_fake(*original.ip())
    {
        return false;
    }
    match runtime.dns.direct_alias(*original.ip()) {
        Ok(Some(ip)) => ip == *target.ip(),
        Ok(None) => original == target && runtime.policy.allows_ip(*target.ip()),
        Err(_) => false,
    }
}

fn select_route(
    plan: &Plan,
    runtime: Option<&crate::managed::Runtime>,
    protocol: &str,
    original: SocketAddrV4,
    flow: &Flow,
    shared: &Shared,
) -> Result<Route, String> {
    let result = route_details(plan, runtime, protocol, original).map(|(route, reason)| {
        let route_name = match route {
            Route::Dns => "dns",
            Route::Direct(_) => "direct",
            Route::Chain(_) | Route::ChainName
                if runtime.is_some_and(|runtime| runtime.policy.residential_path() == "direct") =>
            {
                "residential_direct"
            }
            Route::Chain(_) | Route::ChainName => "chain",
        };
        flow.selected(route_name, reason);
        route
    });
    if result.is_err() {
        flow.failed();
    }
    let mut counters = lock(&shared.counters);
    let counter = match (&result, protocol) {
        (Ok(Route::Dns), "tcp") => &mut counters.dns_tcp,
        (Ok(Route::Dns), _) => &mut counters.dns_udp,
        (Ok(Route::Direct(_)), "tcp") => &mut counters.direct_tcp,
        (Ok(Route::Direct(_)), _) => &mut counters.direct_udp,
        (Ok(Route::Chain(_) | Route::ChainName), "tcp") => &mut counters.chain_tcp,
        (Ok(Route::Chain(_) | Route::ChainName), _) => &mut counters.chain_udp,
        (Err(_), "tcp") => &mut counters.rejected_tcp,
        (Err(_), _) => &mut counters.rejected_udp,
    };
    *counter = counter.saturating_add(1);
    result
}

/// A guest connection whose source port is still registered to a closing relay.
struct WaitingTcp {
    client: TcpStream,
    peer: SocketAddrV4,
    since: Instant,
}

/// Registers an accepted guest connection and starts its forwarding worker.
fn admit_tcp(
    client: TcpStream,
    peer: SocketAddrV4,
    plan: &Arc<Plan>,
    shared: &Arc<Shared>,
    runtime: Option<&Arc<crate::managed::Runtime>>,
    workers: &mut TcpWorkers,
) {
    if workers.handles.len() >= shared.limits.max_tcp {
        shared.reject_tcp_at_capacity();
        return;
    }
    let registration = match shared.register(peer, &client) {
        Ok(Some(registration)) => registration,
        Ok(None) => return,
        // A handle that cannot be duplicated fails this connection only.
        Err(error) => {
            shared.reject_tcp("resource_limit", error);
            return;
        }
    };
    let plan = Arc::clone(plan);
    let worker_shared = Arc::clone(shared);
    let runtime = runtime.cloned();
    let spawn_failure = registration.flow.failure_marker();
    let spawned = thread::Builder::new().name("m1-tcp".into()).spawn(move || {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            forward_tcp(&plan, client, &registration, runtime.as_deref())
        }));
        if worker_shared.is_stopping() {
            registration.flow.stopped();
        }
        match result {
            Ok(Err(error)) => {
                if !worker_shared.is_stopping() {
                    registration.flow.failed();
                    worker_shared.record_error("tcp", error);
                }
            }
            Err(_) => {
                registration.flow.failed();
                worker_shared.fail("TCP forwarding worker panicked".into());
            }
            _ => {}
        }
    });
    match spawned {
        Ok(worker) => workers.handles.push(worker),
        // The closure, with the registration and the guest connection,
        // is dropped: this connection closes, the others keep running.
        Err(error) => {
            spawn_failure.refused("resource_limit");
            shared.record_error("tcp", format!("start TCP forwarding worker: {error}"));
        }
    }
}

/// Ends the whole ingress worker when one half of it leaves, whichever way:
/// a return, `?` or a panic. The other half then sees the stop and returns.
struct StopOnExit<'a>(&'a dyn Fn());

impl Drop for StopOnExit<'_> {
    fn drop(&mut self) {
        (self.0)();
    }
}

/// The IPv4 ingress worker: TCP accepting on a thread of its own, the UDP
/// relay on this one. The UDP relay waits for its metadata lookups, up to
/// `METADATA_WAIT_TIMEOUT` a batch; new TCP connections no longer wait
/// behind them.
fn run(
    plan: Arc<Plan>,
    listener: TcpListener,
    udp: UdpSocket,
    shared: Arc<Shared>,
    runtime: Option<Arc<crate::managed::Runtime>>,
) -> Result<(), String> {
    let relay = (Arc::clone(&plan), Arc::clone(&shared), runtime.clone());
    run_halves(
        || shared.request_stop(),
        || accept_tcp(&plan, &listener, &shared, runtime.as_ref()),
        move || relay_udp(relay.0, udp, relay.1, relay.2, ChainSetups::new()),
    )
}

/// Runs `accept` on a thread of its own beside `relay` on this one, and
/// returns the first failure: either half leaving stops the other, which
/// then returns without one.
fn run_halves(
    stop: impl Fn() + Sync,
    accept: impl FnOnce() -> Result<(), String> + Send,
    relay: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    thread::scope(|scope| {
        let accepting = thread::Builder::new()
            .name("m1-accept".into())
            .spawn_scoped(scope, || {
                let _stop = StopOnExit(&stop);
                accept()
            })
            .map_err(|error| format!("start TCP accept worker: {error}"))?;
        let relayed = {
            let _stop = StopOnExit(&stop);
            relay()
        };
        let accepted = accepting
            .join()
            .unwrap_or_else(|_| Err("TCP accept worker panicked".into()));
        relayed.and(accepted)
    })
}

/// Accepts guest TCP connections and starts a forwarding worker for each.
fn accept_tcp(
    plan: &Arc<Plan>,
    listener: &TcpListener,
    shared: &Arc<Shared>,
    runtime: Option<&Arc<crate::managed::Runtime>>,
) -> Result<(), String> {
    let mut workers = TcpWorkers {
        shared: Arc::clone(shared),
        handles: Vec::with_capacity(shared.limits.max_tcp),
    };
    // Dropped on exit: the held guest connections close.
    let mut waiting: Vec<WaitingTcp> = Vec::with_capacity(MAX_WAITING_TCP);
    while !shared.is_stopping() {
        let mut made_progress = false;
        workers.reap()?;
        let now = Instant::now();
        let mut index = 0;
        while index < waiting.len() {
            let peer = waiting[index].peer;
            if !shared.peer_registered(peer) {
                let entry = waiting.swap_remove(index);
                made_progress = true;
                admit_tcp(entry.client, peer, plan, shared, runtime, &mut workers);
            } else if now.duration_since(waiting[index].since) >= PEER_REUSE_WAIT {
                waiting.swap_remove(index);
                made_progress = true;
                shared.reject_peer_busy();
            } else {
                index += 1;
            }
        }
        for _ in 0..ACCEPT_BATCH {
            if shared.is_stopping() {
                break;
            }
            let client = match listener.accept() {
                Ok((client, _)) => {
                    made_progress = true;
                    client
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) if transient(&error) => continue,
                // The connection stays queued until resources return.
                Err(error) if exhausted(&error) => {
                    shared.record_error("tcp", format!("TCP ingress accept deferred: {error}"));
                    thread::sleep(RESOURCE_BACKOFF);
                    break;
                }
                Err(error) => return Err(format!("TCP ingress accept failed: {error}")),
            };
            let peer = match client.peer_addr() {
                Ok(SocketAddr::V4(peer)) if peer.ip() == &plan.guest => peer,
                _ => continue,
            };
            // A guest that reuses a source port as soon as its previous
            // connection closed can reach us before that relay has noticed the
            // close. Hold the new connection briefly instead of refusing it.
            if shared.peer_registered(peer) {
                if waiting.len() < MAX_WAITING_TCP {
                    waiting.push(WaitingTcp {
                        client,
                        peer,
                        since: Instant::now(),
                    });
                } else {
                    shared.reject_peer_busy();
                }
                continue;
            }
            admit_tcp(client, peer, plan, shared, runtime, &mut workers);
        }
        if !made_progress && !shared.is_stopping() {
            // A connection held back is looked at again soon; otherwise only
            // a new connection, or the stop, needs this loop.
            let wait = if waiting.is_empty() {
                ACCEPT_IDLE_WAIT
            } else {
                POLL_INTERVAL
            };
            wait_acceptable(listener, wait)?;
        }
    }
    Ok(())
}

/// Waits at most `timeout` for a connection to accept. A failed listener is
/// an error for the whole worker.
#[cfg(windows)]
fn wait_acceptable(listener: &TcpListener, timeout: Duration) -> Result<(), String> {
    use std::os::windows::io::AsRawSocket;
    use windows_sys::Win32::Networking::WinSock::{
        POLLERR, POLLHUP, POLLNVAL, POLLRDNORM, SOCKET_ERROR, WSAGetLastError, WSAPOLLFD, WSAPoll,
    };

    let mut descriptor = WSAPOLLFD {
        fd: listener.as_raw_socket() as _,
        events: POLLRDNORM,
        revents: 0,
    };
    // The listener is owned by this thread's caller throughout the call.
    let result = unsafe { WSAPoll(&mut descriptor, 1, timeout.as_millis() as i32) };
    if result == SOCKET_ERROR {
        let error = io::Error::from_raw_os_error(unsafe { WSAGetLastError() });
        if error.kind() == io::ErrorKind::Interrupted {
            return Ok(());
        }
        return Err(format!("ingress accept wait failed: {error}"));
    }
    if descriptor.revents & (POLLERR | POLLHUP | POLLNVAL) != 0 {
        return Err("ingress readiness wait found a failed listener".into());
    }
    Ok(())
}

#[cfg(not(windows))]
fn wait_acceptable(_listener: &TcpListener, timeout: Duration) -> Result<(), String> {
    thread::sleep(timeout);
    Ok(())
}

/// A queued packet can only use the association built for it. In particular
/// it cannot initiate another setup or become a DNS request after port reuse.
fn verify_held_origin<A: Eq + Copy>(
    generation: Option<u64>,
    observed: A,
    installed: Option<(u64, A)>,
) -> Result<A, String> {
    if let Some(expected) = generation
        && installed != Some((expected, observed))
    {
        return Err("UDP mapping changed during chain setup".into());
    }
    Ok(observed)
}

fn held_by_setup(hold: Hold, shared: &Shared) -> bool {
    match hold {
        Hold::No => return false,
        Hold::Queued => {}
        Hold::Full => {
            let mut counters = lock(&shared.counters);
            counters.udp_chain_buffer_drops = counters.udp_chain_buffer_drops.saturating_add(1);
            counters.last_error = Some("UDP chain setup datagram queue full".into());
        }
        Hold::BackedOff => {
            let mut counters = lock(&shared.counters);
            counters.udp_chain_backoff_drops = counters.udp_chain_backoff_drops.saturating_add(1);
        }
    }
    true
}

/// Relays guest UDP: datagrams in, replies back, and system DNS queries.
fn relay_udp(
    plan: Arc<Plan>,
    udp: UdpSocket,
    shared: Arc<Shared>,
    runtime: Option<Arc<crate::managed::Runtime>>,
    // Dropped on every exit, including `?`: joins running setups.
    mut chain_setups: ChainSetups<SocketAddrV4, UdpChain>,
) -> Result<(), String> {
    let mut dns_workers = TcpWorkers {
        shared: Arc::clone(&shared),
        handles: Vec::with_capacity(MAX_DNS_UDP),
    };
    let mut flows: BTreeMap<SocketAddrV4, UdpFlow> = BTreeMap::new();
    let mut pump = UdpPump::new();
    let mut queries = UdpQueries::default();
    let mut pending = Vec::with_capacity(UDP_BATCH);
    let mut keys = Vec::with_capacity(UDP_BATCH);
    let mut epoch = 0;
    while !shared.is_stopping() {
        if plan.isolated_vm && epoch != shared.vm.epoch.load(Ordering::Acquire) {
            epoch = shared.vm.epoch.load(Ordering::Acquire);
            for flow in flows.values() {
                flow.stats.stopped();
            }
            flows.clear();
            chain_setups.reset_vm();
        }
        let mut made_progress = false;
        dns_workers.reap()?;
        keys.clear();
        // A whole FIFO precedes new arrivals. Each packet gets its own fresh
        // kernel authorization and remains bound to the installed generation.
        for ready in chain_setups.finished(Instant::now()) {
            made_progress = true;
            if let Some((peer, generation, datagrams)) =
                install_chain_v4(ready, &mut flows, &shared)
            {
                for datagram in datagrams {
                    let slot = pending.len();
                    pump.buffers.writable(slot)[..datagram.len()].copy_from_slice(&datagram);
                    pending.push((slot, datagram.len(), peer, Some(generation)));
                    keys.push(Lookup {
                        protocol: "udp",
                        peer: SocketAddr::V4(peer),
                    });
                }
            }
        }
        for slot in pending.len()..UDP_BATCH {
            if shared.is_stopping() {
                break;
            }
            let (size, peer) = match udp.recv_from(pump.buffers.writable(slot)) {
                Ok((size, SocketAddr::V4(peer)))
                    if peer.ip() == &plan.guest && peer.port() != 0 =>
                {
                    (size, peer)
                }
                Ok(_) => {
                    made_progress = true;
                    continue;
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                // Windows can report ICMP from a guest that sent then closed its
                // UDP socket on this unconnected listener's next receive.
                Err(error)
                    if transient(&error) || error.kind() == io::ErrorKind::ConnectionReset =>
                {
                    continue;
                }
                Err(error) => return Err(format!("UDP ingress receive failed: {error}")),
            };
            made_progress = true;
            pending.push((slot, size, peer, None));
            keys.push(Lookup {
                protocol: "udp",
                peer: SocketAddr::V4(peer),
            });
        }
        let mut observations = (!pending.is_empty()).then(|| queries.lookup(&plan, &keys, &shared));
        for (slot, size, peer, generation) in pending.drain(..) {
            let datagram = pump.buffers.payload(slot, size);
            let origin = match observations
                .as_mut()
                .expect("received UDP group")
                .next(&plan, &shared)
                .and_then(|origin| {
                    verify_held_origin(
                        generation,
                        origin,
                        flows.get(&peer).map(|flow| (flow.generation, flow.origin)),
                    )
                }) {
                Ok(origin) => origin,
                Err(error) => {
                    chain_setups.invalidate(peer);
                    if let Some(flow) = flows.remove(&peer) {
                        flow.stats.stage("metadata");
                        flow.stats.failed();
                    } else {
                        shared.flows.begin("udp").failed();
                    }
                    shared.record_error("udp", error);
                    continue;
                }
            };
            if !flows.contains_key(&peer)
                && held_by_setup(
                    chain_setups.hold(peer, SocketAddr::V4(origin), datagram, Instant::now()),
                    &shared,
                )
            {
                continue;
            }
            let new_stats = if flows.get(&peer).is_some_and(|flow| flow.origin == origin) {
                None
            } else {
                flows.remove(&peer);
                let stats = shared.flows.begin("udp");
                stats.destination(origin);
                Some(stats)
            };
            let stats = new_stats.as_ref().unwrap_or_else(|| &flows[&peer].stats);
            stats.stage("policy");
            let selected = select_route(&plan, runtime.as_deref(), "udp", origin, stats, &shared);
            if let Ok(route) = selected
                && let Some(flow) = flows.get(&peer)
                && !flow.matches_route(route)
            {
                flow.stats.failed();
                flows.remove(&peer);
                shared.record_error("udp", "UDP route changed before send".into());
                continue;
            }
            let (target, chained): (Option<SocketAddrV4>, Option<SocketAddr>) = match selected {
                #[cfg(not(test))]
                Ok(Route::Direct(target)) => {
                    let _ = target;
                    shared.record_error("udp", "direct UDP route disabled".into());
                    continue;
                }
                #[cfg(test)]
                Ok(Route::Direct(target)) => (Some(target), None),
                Ok(Route::Dns) => {
                    stats.stage("dns");
                    let runtime = runtime.as_ref().expect("DNS route requires M2 runtime");
                    // Fake-ip and unexpired cached answers need no
                    // upstream: give them here, ahead of the workers, so
                    // a stalled upstream holding every worker cannot hold
                    // them up too (decision 36).
                    if let Some(answer) = runtime.dns.answer_now(datagram) {
                        stats.tx(size);
                        match udp.send_to(&answer, peer) {
                            Ok(sent) if sent == answer.len() => stats.rx(sent),
                            _ => {
                                stats.failed();
                                shared.record_error("udp", "managed UDP DNS reply failed".into());
                            }
                        }
                        continue;
                    }
                    // A query no worker can take gets SERVFAIL at once
                    // rather than nothing (decision 36).
                    let servfail = || {
                        if let Some(reply) = runtime.dns.servfail(datagram) {
                            let _ = udp.send_to(&reply, peer);
                        }
                    };
                    if dns_workers.handles.len() >= MAX_DNS_UDP {
                        servfail();
                        stats.failed();
                        let mut counters = lock(&shared.counters);
                        counters.dns_udp_capacity_rejections =
                            counters.dns_udp_capacity_rejections.saturating_add(1);
                        counters.last_error = Some("UDP DNS worker capacity reached".into());
                        continue;
                    }
                    // A worker that cannot start fails this query only.
                    if let Err(error) = schedule_dns_udp(
                        &plan,
                        runtime,
                        &udp,
                        (origin, peer),
                        datagram,
                        new_stats.expect("DNS is never a retained direct UDP flow"),
                        &mut dns_workers,
                    ) {
                        servfail();
                        shared.record_error("udp", error);
                    }
                    continue;
                }
                Ok(Route::Chain(destination)) => (None, Some(SocketAddr::V4(destination))),
                Ok(Route::ChainName) => (None, Some(SocketAddr::V4(origin))),
                Err(error) => {
                    flows.remove(&peer);
                    shared.record_error("udp", error);
                    continue;
                }
            };
            if !flows.contains_key(&peer)
                && let Some(destination) = chained
            {
                let stats = new_stats.expect("new UDP mapping has an accounting record");
                if shared.is_stopping() {
                    stats.stopped();
                    continue;
                }
                stats.stage("connect");
                let Some(runtime) = runtime.as_ref() else {
                    stats.failed();
                    shared.record_error("udp", "UDP chain requires managed runtime".into());
                    continue;
                };
                // Admission happens when the setup finishes, not now: the table
                // may change while the chain is built off this thread.
                start_chain_setup(
                    &mut chain_setups,
                    peer,
                    SocketAddr::V4(origin),
                    destination,
                    datagram,
                    stats,
                    runtime,
                    &shared,
                );
                continue;
            }
            if !flows.contains_key(&peer) {
                if shared.is_stopping() || !admit_udp(&mut flows, &shared, Instant::now()) {
                    if let Some(stats) = &new_stats {
                        if shared.is_stopping() {
                            stats.stopped();
                        } else {
                            stats.stage("connect");
                            stats.failed();
                        }
                    }
                    continue;
                }
                let stats = new_stats.expect("new UDP mapping has an accounting record");
                stats.stage("connect");
                let target = target.expect("direct UDP route has a target");
                #[cfg(not(test))]
                {
                    let _ = target;
                    stats.failed();
                    shared.record_error("udp", "direct UDP route disabled".into());
                    continue;
                }
                #[cfg(test)]
                let flow = match UdpFlow::connect(origin, target, stats) {
                    Ok(flow) => flow,
                    Err(error) => {
                        shared.record_error("udp", format!("create origin socket: {error}"));
                        continue;
                    }
                };
                #[cfg(test)]
                // Socket creation and UDP connect do not yield this lane. Reuse
                // this datagram's authorization; replies are checked separately.
                flows.insert(peer, flow);
            }
            if shared.is_stopping() {
                break;
            }
            let flow = flows.get_mut(&peer).expect("UDP flow was just selected");
            flow.stats.stage("relay");
            if plan.isolated_vm && epoch != shared.vm.epoch.load(Ordering::Acquire) {
                continue;
            }
            match flow.socket.send(datagram) {
                Ok(sent) if sent == size => {
                    flow.stats.tx(sent);
                    flow.activity.sent(Instant::now());
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                result => {
                    flow.stats.failed();
                    shared.record_error("udp", format!("origin send failed: {result:?}"));
                    flows.remove(&peer);
                }
            }
        }
        if plan.isolated_vm && epoch != shared.vm.epoch.load(Ordering::Acquire) {
            continue;
        }
        made_progress |= pump.collect(&mut flows, &shared);
        if !pump.is_empty() {
            keys.clear();
            keys.extend(pump.keys());
            let observations = queries.lookup(&plan, &keys, &shared);
            pump.forward(
                &plan,
                runtime.as_deref(),
                &udp,
                &mut flows,
                observations,
                &shared,
            );
        }
        // A timeout with no setup to finish needs housekeeping only. Poll
        // again without issuing a would-block recv on every quiet mapping.
        while !made_progress && !shared.is_stopping() {
            if udp_pump::wait(&udp, &mut flows, &shared, chain_setups.poll_timeout())?
                || !chain_setups.idle()
                || (plan.isolated_vm && epoch != shared.vm.epoch.load(Ordering::Acquire))
            {
                break;
            }
            dns_workers.reap()?;
            udp_pump::retire_expired(&mut flows, &shared);
        }
    }
    for flow in flows.values() {
        flow.stats.stopped();
    }
    Ok(())
}

struct DnsUdpSlot(Arc<Shared>);

impl Drop for DnsUdpSlot {
    fn drop(&mut self) {
        self.0.dns_udp_active.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Diagnostics never carry upstream or chain error text. The DNS alias ledger
/// states, however, need an operator action, so they keep a fixed code.
fn dns_failure(transport: &str, error: &str) -> String {
    if error.contains("durable DNS alias range exhausted") {
        "dns_alias_space_exhausted: the durable DNS alias range is used up".into()
    } else if error.contains("DNS session alias capacity exhausted") {
        "dns_alias_session_full: this takeover has used all of its DNS aliases".into()
    } else if error.contains("DNS alias ledger has an uncertain pending commit") {
        "dns_alias_ledger_pending: the DNS alias ledger has an unfinished write".into()
    } else {
        format!("managed {transport} DNS answer failed")
    }
}

// At most MAX_DNS_UDP independent DNS jobs retain one datagram each. There is no
// waiting queue: overload is rejected. Upstream DNS deadlines therefore cannot
// stall the ingress UDP loop, and every job is joined before socket release.
fn schedule_dns_udp(
    plan: &Arc<Plan>,
    runtime: &Arc<crate::managed::Runtime>,
    udp: &UdpSocket,
    (original, peer): (SocketAddrV4, SocketAddrV4),
    request: &[u8],
    stats: Flow,
    workers: &mut TcpWorkers,
) -> Result<(), String> {
    let socket = udp.try_clone().map_err(|_| {
        stats.failed();
        "retain DNS UDP reply socket".to_string()
    })?;
    let plan = Arc::clone(plan);
    let runtime = Arc::clone(runtime);
    let request = request.to_vec();
    let shared = Arc::clone(&workers.shared);
    shared.dns_udp_active.fetch_add(1, Ordering::AcqRel);
    let slot = DnsUdpSlot(Arc::clone(&shared));
    let epoch = shared.vm.epoch.load(Ordering::Acquire);
    stats.tx(request.len());
    let spawn_failure = stats.failure_marker();
    let worker = thread::Builder::new()
        .name("m2-dns-udp".into())
        .spawn(move || {
            let _slot = slot;
            let result = (|| {
                if shared.is_stopping() {
                    return Ok(());
                }
                // A query that cannot be answered still gets its error
                // answer when it has one, then counts as failed.
                let (answer, failure) = match runtime.dns.answer(&request) {
                    Ok(answer) => (answer, None),
                    Err(unanswered) => {
                        let failure = dns_failure("UDP", &unanswered.reason);
                        match unanswered.reply {
                            Some(reply) => (reply, Some(failure)),
                            None => return Err(failure),
                        }
                    }
                };
                stats.stage("metadata");
                if destination(&plan, "udp", peer, &shared)? != original
                    || epoch != shared.vm.epoch.load(Ordering::Acquire)
                    || route(&plan, Some(&runtime), "udp", original)? != Route::Dns
                {
                    return Err("UDP DNS mapping changed before reply".into());
                }
                if shared.is_stopping() {
                    return Ok(());
                }
                stats.stage("dns");
                match socket.send_to(&answer, peer) {
                    Ok(size) if size == answer.len() => {
                        stats.rx(size);
                        failure.map_or(Ok(()), Err)
                    }
                    _ => Err("managed UDP DNS reply failed".into()),
                }
            })();
            if shared.is_stopping() {
                stats.stopped();
            } else if let Err(error) = result {
                stats.failed();
                shared.record_error("udp", error);
            }
        })
        .map_err(|_| {
            spawn_failure.failed();
            "start managed UDP DNS worker".to_string()
        })?;
    workers.handles.push(worker);
    Ok(())
}

fn read_dns_query(client: &mut impl Read, request: &mut Vec<u8>) -> Result<bool, String> {
    // Clean EOF is valid only between frames, never inside the two-byte prefix.
    // So is our own idle deadline: a client that sends nothing more for
    // `DNS_TCP_IDLE_TIMEOUT` has finished, not failed. A timeout inside a frame
    // still is a failure.
    let mut length = [0u8; 2];
    loop {
        match client.read(&mut length[..1]) {
            Ok(0) => return Ok(false),
            Ok(_) => break,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                ) =>
            {
                return Ok(false);
            }
            Err(error) => return Err(format!("TCP DNS frame read failed: {:?}", error.kind())),
        }
    }
    client
        .read_exact(&mut length[1..])
        .map_err(|_| "incomplete TCP DNS length frame".to_string())?;
    let size = usize::from(u16::from_be_bytes(length));
    if size < 12 {
        return Err("invalid TCP DNS frame length".into());
    }
    request.resize(size, 0);
    client
        .read_exact(request)
        .map_err(|_| "incomplete TCP DNS query frame".to_string())?;
    Ok(true)
}

fn serve_dns_tcp(
    plan: &Plan,
    runtime: &crate::managed::Runtime,
    mut client: TcpStream,
    registration: &TcpRegistration,
    original: SocketAddrV4,
) -> Result<(), String> {
    let shared = &registration.shared;
    client
        .set_nonblocking(false)
        .map_err(|_| "configure TCP DNS blocking mode".to_string())?;
    client
        .set_read_timeout(Some(DNS_TCP_IDLE_TIMEOUT))
        .map_err(|_| "configure TCP DNS read deadline".to_string())?;
    client
        .set_write_timeout(Some(CONNECT_TIMEOUT))
        .map_err(|_| "configure TCP DNS write deadline".to_string())?;
    let mut client = Metered {
        inner: &mut client,
        flow: &registration.flow,
    };
    let mut request = Vec::new();
    while !shared.is_stopping() {
        if !read_dns_query(&mut client, &mut request)? {
            return Ok(());
        }
        if destination(plan, "tcp", registration.peer, shared)? != original
            || route(plan, Some(runtime), "tcp", original)? != Route::Dns
        {
            return Err("TCP DNS mapping changed before query".into());
        }
        let (answer, failure) = match runtime.dns.answer_tcp(&request) {
            Ok(answer) => (answer, None),
            Err(unanswered) => {
                let failure = dns_failure("TCP", &unanswered.reason);
                match unanswered.reply {
                    Some(reply) => (reply, Some(failure)),
                    None => return Err(failure),
                }
            }
        };
        let size = u16::try_from(answer.len())
            .map_err(|_| "managed TCP DNS response exceeds frame limit".to_string())?;
        if shared.is_stopping() {
            return Ok(());
        }
        if destination(plan, "tcp", registration.peer, shared)? != original {
            return Err("TCP DNS mapping changed before reply".into());
        }
        client
            .write_all(&size.to_be_bytes())
            .and_then(|()| client.write_all(&answer))
            .map_err(|_| "TCP DNS response write failed".to_string())?;
        // After an error answer the connection ends as before, now with the
        // client told why rather than left to time out.
        if let Some(failure) = failure {
            return Err(failure);
        }
    }
    Ok(())
}

fn record_udp_retirement(flow: &UdpFlow, reason: UdpRetirement, shared: &Shared) {
    let mut counters = lock(&shared.counters);
    match reason {
        UdpRetirement::Idle => {
            counters.udp_idle_expirations = counters.udp_idle_expirations.saturating_add(1);
            if flow.activity.has_response_debt() {
                counters.udp_idle_with_response_debt =
                    counters.udp_idle_with_response_debt.saturating_add(1);
            }
        }
        UdpRetirement::Quiet => {
            counters.udp_quiet_reclaims = counters.udp_quiet_reclaims.saturating_add(1);
        }
    }
}

fn admit_udp(flows: &mut BTreeMap<SocketAddrV4, UdpFlow>, shared: &Shared, now: Instant) -> bool {
    if flows.len() < MAX_UDP {
        return true;
    }
    // At most MAX_UDP entries are inspected, without probing receive queues or
    // allocating a candidate list. Endpoint order breaks timestamp ties so the
    // victim is deterministic even when multiple flows have the same activity.
    let victim = flows
        .iter()
        .filter_map(|(peer, flow)| {
            flow.activity
                .reclaimable(now)
                .map(|reason| (reason.priority(), flow.activity.touched(), *peer, reason))
        })
        .min_by_key(|(priority, touched, peer, _)| (*priority, *touched, *peer));
    if let Some((_, _, peer, reason)) = victim {
        let flow = flows.remove(&peer).expect("UDP admission victim exists");
        record_udp_retirement(&flow, reason, shared);
        // Dropping both socket and its accounting owner precedes replacement;
        // never retarget a socket that could still receive an old-origin reply.
        drop(flow);
        return true;
    }
    {
        let mut counters = lock(&shared.counters);
        counters.udp_capacity_rejections = counters.udp_capacity_rejections.saturating_add(1);
    }
    shared.record_error("udp", "UDP flow capacity reached: all mappings busy".into());
    false
}

struct UdpFlow {
    generation: u64,
    origin: SocketAddrV4,
    target: Option<SocketAddrV4>,
    socket: UdpTransport,
    activity: UdpActivity,
    stats: Flow,
}

enum UdpTransport {
    #[cfg(test)]
    Direct(UdpSocket),
    Chain(UdpChain),
}

impl UdpTransport {
    fn send(&self, payload: &[u8]) -> io::Result<usize> {
        match self {
            #[cfg(test)]
            Self::Direct(socket) => socket.send(payload),
            Self::Chain(chain) => chain.send(payload),
        }
    }

    fn recv(&self, buffer: &mut [u8]) -> io::Result<usize> {
        match self {
            #[cfg(test)]
            Self::Direct(socket) => socket.recv(buffer),
            Self::Chain(chain) => chain.recv(buffer),
        }
    }

    #[cfg(test)]
    fn set_nonblocking(&self, nonblocking: bool) -> io::Result<()> {
        match self {
            #[cfg(test)]
            Self::Direct(socket) => socket.set_nonblocking(nonblocking),
            Self::Chain(chain) => chain.set_nonblocking(nonblocking),
        }
    }

    #[cfg(test)]
    fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        match self {
            #[cfg(test)]
            Self::Direct(socket) => socket.set_read_timeout(timeout),
            Self::Chain(chain) => chain.set_read_timeout(timeout),
        }
    }

    #[cfg(test)]
    fn peek(&self, buffer: &mut [u8]) -> io::Result<usize> {
        match self {
            #[cfg(test)]
            Self::Direct(socket) => socket.peek(buffer),
            Self::Chain(chain) => chain.peek(buffer),
        }
    }

    #[cfg(windows)]
    fn as_raw_socket(&self) -> std::os::windows::io::RawSocket {
        match self {
            #[cfg(test)]
            Self::Direct(socket) => {
                use std::os::windows::io::AsRawSocket;
                socket.as_raw_socket()
            }
            Self::Chain(chain) => chain.as_raw_socket(),
        }
    }
}

impl UdpFlow {
    fn matches_route(&self, route: Route) -> bool {
        match (&self.socket, route) {
            #[cfg(test)]
            (UdpTransport::Direct(_), Route::Direct(target)) => self.target == Some(target),
            (UdpTransport::Chain(chain), Route::Chain(target)) => {
                self.target.is_none() && chain.target_address() == Some(target.into())
            }
            (UdpTransport::Chain(chain), Route::ChainName) => {
                self.target.is_none() && chain.target_address().is_none()
            }
            _ => false,
        }
    }

    #[cfg(test)]
    fn connect(origin: SocketAddrV4, target: SocketAddrV4, stats: Flow) -> io::Result<Self> {
        let result: io::Result<UdpSocket> = (|| {
            let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
            socket.set_nonblocking(true)?;
            socket.connect(target)?;
            Ok(socket)
        })();
        if result.is_err() {
            stats.failed();
        }
        let socket = result?;
        stats.stage("relay");
        Ok(Self {
            generation: next_udp_generation(),
            origin,
            target: Some(target),
            socket: UdpTransport::Direct(socket),
            activity: UdpActivity::new(Instant::now()),
            stats,
        })
    }

    fn from_chain(origin: SocketAddrV4, socket: UdpChain, stats: Flow) -> Result<Self, String> {
        if let Err(error) = socket.set_nonblocking(true) {
            stats.failed();
            return Err(format!("configure chained UDP socket: {error}"));
        }
        stats.stage("relay");
        Ok(Self {
            generation: next_udp_generation(),
            origin,
            target: None,
            socket: UdpTransport::Chain(socket),
            activity: UdpActivity::new(Instant::now()),
            stats,
        })
    }
}

/// Starts building a chained UDP association off the ingress thread. Once the
/// readiness probe has refused chained UDP, refuse here without a worker.
/// `origin` is what the guest addressed and keys the mapping; `destination` is
/// what the chain is asked to reach (a domain alias's real address).
#[allow(clippy::too_many_arguments)]
fn start_chain_setup<K: Ord + Copy + Send + 'static>(
    setups: &mut ChainSetups<K, UdpChain>,
    peer: K,
    origin: SocketAddr,
    destination: SocketAddr,
    datagram: &[u8],
    stats: Flow,
    runtime: &Arc<crate::managed::Runtime>,
    shared: &Shared,
) {
    if let Some(refusal) = runtime.udp_chain_refusal() {
        stats.failed();
        shared.record_error("udp", refusal.into());
        return;
    }
    let chain_runtime = Arc::clone(runtime);
    let timing = shared.udp_setup.clone();
    if let Err((stats, refused)) = setups.start(peer, origin, datagram, stats, move || {
        timing.measure(|| chain_runtime.chain_udp(destination))
    }) {
        stats.failed();
        if refused == Refused::Full {
            let mut counters = lock(&shared.counters);
            counters.udp_chain_setup_rejections =
                counters.udp_chain_setup_rejections.saturating_add(1);
        }
        shared.record_error("udp", refused.message());
    }
}

/// Installs a finished IPv4 setup. The caller reauthorizes each queued packet.
fn install_chain_v4(
    ready: Ready<SocketAddrV4, UdpChain>,
    flows: &mut BTreeMap<SocketAddrV4, UdpFlow>,
    shared: &Shared,
) -> Option<(SocketAddrV4, u64, Vec<Vec<u8>>)> {
    let Ready {
        peer,
        origin,
        stats,
        datagrams,
        result,
    } = ready;
    if shared.is_stopping() {
        stats.stopped();
        return None;
    }
    let chain = match result {
        Ok(chain) => chain,
        Err(error) => {
            stats.failed();
            shared.record_error("udp", error);
            return None;
        }
    };
    let SocketAddr::V4(origin) = origin else {
        stats.failed();
        return None;
    };
    // Another route took this guest socket while the chain was built, or the
    // table is full of mappings that are still in use.
    if flows.contains_key(&peer) || !admit_udp(flows, shared, Instant::now()) {
        stats.failed();
        return None;
    }
    let flow = match UdpFlow::from_chain(origin, chain, stats) {
        Ok(flow) => flow,
        Err(error) => {
            shared.record_error("udp", error);
            return None;
        }
    };
    let generation = flow.generation;
    flows.insert(peer, flow);
    Some((peer, generation, datagrams))
}

fn next_udp_generation() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    NEXT.try_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
        value.checked_add(1)
    })
    .expect("UDP flow generation exhausted")
}

/// DNS terminates locally; count actual reads/writes, including partial framing,
/// without retaining the DNS question or changing frame handling.
struct Metered<'a, T> {
    inner: &'a mut T,
    flow: &'a Flow,
}

impl<T: Read> Read for Metered<'_, T> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let size = self.inner.read(buffer)?;
        self.flow.tx(size);
        Ok(size)
    }
}

impl<T: Write> Write for Metered<'_, T> {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        let size = self.inner.write(buffer)?;
        self.flow.rx(size);
        Ok(size)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

#[cfg(test)]
mod tests;
