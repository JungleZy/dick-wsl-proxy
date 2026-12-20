//! IPv6 ingress worker. It shares both authenticated metadata lanes with the
//! IPv4 worker and keeps the transport-specific state local to this module.

use super::udp_chain_setup::{ChainSetups, Ready};
use super::udp_pump::UdpBuffers;
use super::{
    Flow, Plan, Shared, SocketAddr, SocketAddrV6, TcpListener, TcpStream, UdpChain, UdpSocket, lock,
};
use crate::plan::Ipv6Plan;
use crate::query_bridge::Lookup;
use std::collections::BTreeMap;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
/// An IPv6 UDP mapping with no traffic this long is retired. A full table
/// refuses new mappings instead of evicting, so this stays short.
const UDP_IDLE_TIMEOUT: Duration = Duration::from_secs(120);

struct UdpFlow {
    generation: u64,
    peer: SocketAddrV6,
    origin: SocketAddrV6,
    socket: UdpTransport,
    chained: bool,
    stats: Flow,
    touched: Instant,
}

enum UdpTransport {
    #[cfg(test)]
    Direct(UdpSocket),
    Chain(UdpChain),
}

impl UdpTransport {
    #[cfg(test)]
    fn set_nonblocking(&self, nonblocking: bool) -> io::Result<()> {
        match self {
            Self::Direct(socket) => socket.set_nonblocking(nonblocking),
            Self::Chain(chain) => chain.set_nonblocking(nonblocking),
        }
    }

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

pub(super) fn run(
    plan: Arc<Plan>,
    listener: TcpListener,
    ingress: UdpSocket,
    shared: Arc<Shared>,
    runtime: Option<Arc<crate::managed::Runtime>>,
) -> Result<(), String> {
    let ipv6 = plan
        .ipv6
        .as_ref()
        .ok_or("IPv6 ingress plan missing")?
        .clone();
    // Dropped on every exit, including `?`: shuts the clients down and joins
    // every relay.
    let mut tcp_workers = TcpWorkers {
        shared: Arc::clone(&shared),
        active: Arc::new(Mutex::new(BTreeMap::new())),
        handles: Vec::new(),
    };
    listener
        .set_nonblocking(true)
        .map_err(|e| format!("configure IPv6 listener: {e}"))?;
    ingress
        .set_nonblocking(true)
        .map_err(|e| format!("configure IPv6 UDP ingress: {e}"))?;
    // A failure of either IPv6 half ends just IPv6. IPv4 has its own
    // listener and reports the IPv6 failure through shared health.
    let done = AtomicBool::new(false);
    let stopping = || shared.is_stopping() || done.load(Ordering::Acquire);
    super::run_halves(
        || done.store(true, Ordering::Release),
        || {
            while !stopping() {
                tcp_workers.reap()?;
                if !accept_tcp(
                    &plan,
                    &ipv6,
                    &listener,
                    &shared,
                    runtime.clone(),
                    &mut tcp_workers,
                )? {
                    super::wait_acceptable(&listener, super::ACCEPT_IDLE_WAIT)?;
                }
            }
            Ok(())
        },
        || {
            let mut flows = BTreeMap::new();
            let mut setups = ChainSetups::new();
            let mut batch = UdpBatch::new();
            while !stopping() {
                let mut progressed = receive_udp(
                    &plan,
                    &mut batch,
                    &ingress,
                    &shared,
                    runtime.as_ref(),
                    &mut flows,
                    &mut setups,
                )?;
                progressed |= collect_udp(
                    &plan,
                    &mut batch,
                    &ingress,
                    &shared,
                    runtime.as_deref(),
                    &mut flows,
                );
                while !progressed && !stopping() {
                    if wait(&ingress, &mut flows, &shared, setups.poll_timeout())? || !setups.idle()
                    {
                        break;
                    }
                    retire_expired(&mut flows, &shared, Instant::now());
                }
            }
            for flow in flows.into_values() {
                flow.stats.stopped();
            }
            Ok(())
        },
    )
}

/// The IPv6 TCP relay threads and the client handles that interrupt them.
/// `Shared::request_stop` only reaches the IPv4 clients, so this guard shuts
/// these down itself when `run` returns, `?` and panics included: no relay
/// outlives the ingress that `Ingress::stop` reports as joined.
struct TcpWorkers {
    shared: Arc<Shared>,
    active: Arc<Mutex<BTreeMap<SocketAddrV6, TcpStream>>>,
    handles: Vec<thread::JoinHandle<()>>,
}

impl TcpWorkers {
    fn reap(&mut self) -> Result<(), String> {
        let mut index = 0;
        while index < self.handles.len() {
            if self.handles[index].is_finished() {
                if self.handles.swap_remove(index).join().is_err() {
                    return Err("IPv6 TCP forwarding worker panicked".into());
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
        // The guard is a temporary of this statement: each relay locks `active`
        // to deregister, so it must be released before the joins below.
        for client in lock(&self.active).values() {
            let _ = client.shutdown(std::net::Shutdown::Both);
        }
        for handle in self.handles.drain(..) {
            if handle.join().is_err() {
                self.shared
                    .record_failure("IPv6 TCP forwarding worker panicked".into());
            }
        }
    }
}

fn accept_tcp(
    plan: &Arc<Plan>,
    ipv6: &Ipv6Plan,
    listener: &TcpListener,
    shared: &Arc<Shared>,
    runtime: Option<Arc<crate::managed::Runtime>>,
    workers: &mut TcpWorkers,
) -> Result<bool, String> {
    let active = &workers.active;
    let mut progressed = false;
    for _ in 0..super::ACCEPT_BATCH {
        let (client, peer) = match listener.accept() {
            Ok((client, SocketAddr::V6(peer))) if peer.ip() == &ipv6.guest => {
                progressed = true;
                (client, peer)
            }
            Ok((_, _)) => {
                progressed = true;
                continue;
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
            Err(error) if super::tcp::transient(&error) => continue,
            // The connection stays queued until resources return.
            Err(error) if super::tcp::exhausted(&error) => {
                shared.record_error("tcp", format!("IPv6 TCP ingress accept deferred: {error}"));
                thread::sleep(super::RESOURCE_BACKOFF);
                break;
            }
            Err(error) => return Err(format!("IPv6 TCP ingress accept failed: {error}")),
        };
        if workers.handles.len() >= shared.limits.max_tcp {
            shared.reject_tcp_at_capacity();
            continue;
        }
        // A handle or thread that cannot be created fails this connection only.
        let retained = match client.try_clone() {
            Ok(retained) => retained,
            Err(error) => {
                shared.reject_tcp(
                    "resource_limit",
                    format!("retain IPv6 TCP shutdown handle: {error}"),
                );
                continue;
            }
        };
        lock(active).insert(peer, retained);
        let plan = Arc::clone(plan);
        let worker_shared = Arc::clone(shared);
        let worker_active = Arc::clone(active);
        let runtime = runtime.clone();
        let spawned = thread::Builder::new()
            .name("m1-tcp-ipv6".into())
            .spawn(move || {
                let result = forward_tcp(plan, client, peer, worker_shared.clone(), runtime);
                lock(&worker_active).remove(&peer);
                if let Err(error) = result
                    && !worker_shared.is_stopping()
                {
                    worker_shared.record_error("tcp", error);
                }
            });
        match spawned {
            Ok(worker) => workers.handles.push(worker),
            Err(error) => {
                lock(active).remove(&peer);
                shared.reject_tcp(
                    "resource_limit",
                    format!("start IPv6 TCP forwarding worker: {error}"),
                );
            }
        }
    }
    Ok(progressed)
}

fn forward_tcp(
    plan: Arc<Plan>,
    client: TcpStream,
    peer: SocketAddrV6,
    shared: Arc<Shared>,
    runtime: Option<Arc<crate::managed::Runtime>>,
) -> Result<(), String> {
    let flow = shared.flows.begin("tcp");
    flow.stage("metadata");
    let origin = destination_v6(&plan, "tcp", peer, &shared)?;
    flow.destination(SocketAddr::V6(origin));
    let runtime = runtime.as_ref().ok_or("IPv6 managed runtime missing")?;
    let chained = route_v6(runtime, "tcp", origin)?;
    let upstream = if !chained {
        flow.selected("direct", "ip_or_cidr");
        TcpStream::connect_timeout(&SocketAddr::V6(origin), CONNECT_TIMEOUT)
            .map_err(|e| format!("connect IPv6 direct endpoint: {e}"))?
    } else {
        flow.selected("chain", "default_chain");
        shared
            .tcp_setup
            .measure(|| runtime.policy.chain_ipv6(origin))
            .map_err(|e| format!("IPv6 residential proxy chain failed: {e}"))?
    };
    flow.stage("relay");
    match super::tcp::relay(client, upstream, &shared, &flow) {
        Ok(super::tcp::Ended::ClientReset) => {
            shared.record_client_reset();
            Ok(())
        }
        Ok(super::tcp::Ended::Closed) => Ok(()),
        Err(error) => Err(format!("IPv6 relay: {error}")),
    }
}

/// One pool for both directions. Every slot gets its own result,
/// including repeated source ports. Never keep observations for the next turn.
struct UdpBatch {
    buffers: UdpBuffers,
    pending: Vec<(SocketAddrV6, usize)>,
    keys: Vec<Lookup>,
    queries: super::UdpQueries,
    cursor: SocketAddrV6,
}

impl UdpBatch {
    fn new() -> Self {
        Self {
            buffers: UdpBuffers::new(),
            pending: Vec::with_capacity(super::UDP_BATCH),
            keys: Vec::with_capacity(super::UDP_BATCH),
            queries: super::UdpQueries::default(),
            cursor: SocketAddrV6::new(std::net::Ipv6Addr::UNSPECIFIED, 0, 0, 0),
        }
    }

    fn lookup(&mut self, plan: &Plan, shared: &Shared) -> super::DestinationGroup {
        if let [(peer, _)] = self.pending.as_slice() {
            return self.queries.lookup(
                plan,
                &[Lookup {
                    protocol: "udp",
                    peer: (*peer).into(),
                }],
                shared,
            );
        }
        self.keys.clear();
        self.keys
            .extend(self.pending.iter().map(|(peer, _)| Lookup {
                protocol: "udp",
                peer: SocketAddr::V6(*peer),
            }));
        self.queries.lookup(plan, &self.keys, shared)
    }
}

fn receive_udp(
    plan: &Plan,
    batch: &mut UdpBatch,
    ingress: &UdpSocket,
    shared: &Arc<Shared>,
    policy: Option<&Arc<crate::managed::Runtime>>,
    flows: &mut BTreeMap<SocketAddrV6, UdpFlow>,
    setups: &mut ChainSetups<SocketAddrV6, UdpChain>,
) -> Result<bool, String> {
    let ipv6 = plan.ipv6.as_ref().ok_or("IPv6 ingress plan missing")?;
    let mut progressed = false;
    // Each queued packet needs a fresh observation for its installed flow.
    let mut generations = [None; super::UDP_BATCH];
    for ready in setups.finished(Instant::now()) {
        progressed = true;
        if let Some((peer, generation, datagrams)) = install_chain(ready, flows, shared) {
            for datagram in datagrams {
                let slot = batch.pending.len();
                generations[slot] = Some(generation);
                batch.buffers.writable(slot)[..datagram.len()].copy_from_slice(&datagram);
                batch.pending.push((peer, datagram.len()));
            }
        }
    }
    for _ in batch.pending.len()..super::UDP_BATCH {
        if shared.is_stopping() {
            break;
        }
        match ingress.recv_from(batch.buffers.writable(batch.pending.len())) {
            Ok((size, SocketAddr::V6(peer))) if peer.ip() == &ipv6.guest && peer.port() != 0 => {
                batch.pending.push((peer, size));
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
            // A delayed ICMP error affects the earlier reply, not the listener.
            Err(error) if super::tcp::transient(&error) => {}
            Err(error) => return Err(format!("IPv6 UDP ingress receive failed: {error}")),
        }
        progressed = true;
    }
    if !batch.pending.is_empty() {
        let mut observations = batch.lookup(plan, shared);
        for (slot, (peer, size)) in batch.pending.drain(..).enumerate() {
            match observations.next_v6(plan, shared).and_then(|origin| {
                super::verify_held_origin(
                    generations[slot],
                    origin,
                    flows.get(&peer).map(|flow| (flow.generation, flow.origin)),
                )
            }) {
                Ok(origin) => handle_udp(
                    origin,
                    shared,
                    policy,
                    flows,
                    setups,
                    peer,
                    batch.buffers.payload(slot, size),
                ),
                Err(error) => {
                    setups.invalidate(peer);
                    if let Some(flow) = flows.remove(&peer) {
                        flow.stats.stage("metadata");
                        flow.stats.failed();
                    }
                    if !shared.is_stopping() {
                        shared.record_error("udp", error);
                    }
                }
            }
        }
    }
    Ok(progressed)
}

fn handle_udp(
    origin: SocketAddrV6,
    shared: &Arc<Shared>,
    policy: Option<&Arc<crate::managed::Runtime>>,
    flows: &mut BTreeMap<SocketAddrV6, UdpFlow>,
    setups: &mut ChainSetups<SocketAddrV6, UdpChain>,
    peer: SocketAddrV6,
    datagram: &[u8],
) {
    let Some(runtime) = policy else {
        setups.invalidate(peer);
        shared.record_error("udp", "IPv6 UDP runtime missing".into());
        return;
    };
    let chained = match route_v6(runtime, "udp", origin) {
        Ok(chained) => chained,
        Err(error) => {
            setups.invalidate(peer);
            if let Some(flow) = flows.remove(&peer) {
                flow.stats.failed();
            }
            shared.record_error("udp", error);
            return;
        }
    };
    let flow = if let Some(flow) = flows.get_mut(&peer) {
        if flow.origin != origin || flow.chained != chained {
            flows.remove(&peer);
            None
        } else {
            Some(flow)
        }
    } else {
        None
    };
    if flow.is_none() {
        if super::held_by_setup(
            setups.hold(peer, SocketAddr::V6(origin), datagram, Instant::now()),
            shared,
        ) {
            return;
        }
        if flows.len() >= super::MAX_UDP {
            {
                let mut counters = lock(&shared.counters);
                counters.udp_capacity_rejections =
                    counters.udp_capacity_rejections.saturating_add(1);
            }
            shared.record_error("udp", "IPv6 UDP flow capacity reached".into());
            return;
        }
        if chained {
            let stats = shared.flows.begin("udp");
            stats.destination(SocketAddr::V6(origin));
            stats.selected("chain", chain_reason(runtime, origin));
            stats.stage("connect");
            if shared.is_stopping() {
                stats.stopped();
                return;
            }
            super::start_chain_setup(
                setups,
                peer,
                SocketAddr::V6(origin),
                SocketAddr::V6(origin),
                datagram,
                stats,
                runtime,
                shared,
            );
            return;
        }
        // A socket that cannot be created or configured fails this mapping
        // only, exactly like an IPv4 origin socket.
        #[cfg(not(test))]
        {
            let _ = origin;
            shared.record_error("udp", "IPv6 direct route disabled".into());
            return;
        }
        #[cfg(test)]
        {
            let socket = match direct_socket(origin) {
                Ok(socket) => UdpTransport::Direct(socket),
                Err(error) => {
                    shared.record_error("udp", format!("create IPv6 origin UDP socket: {error}"));
                    return;
                }
            };
            if let Err(error) = socket.set_nonblocking(true) {
                shared.record_error("udp", format!("configure IPv6 origin UDP socket: {error}"));
                return;
            }
            let stats = shared.flows.begin("udp");
            stats.destination(SocketAddr::V6(origin));
            stats.selected("direct", "ip_or_cidr");
            flows.insert(
                peer,
                UdpFlow {
                    generation: super::next_udp_generation(),
                    peer,
                    origin,
                    socket,
                    chained,
                    stats,
                    touched: Instant::now(),
                },
            );
        }
    }
    if let Some(flow) = flows.get_mut(&peer) {
        flow.stats.stage("relay");
        match flow.socket.send(datagram) {
            Ok(sent) if sent == datagram.len() => {
                flow.stats.tx(sent);
                flow.touched = Instant::now();
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
            result => {
                flow.stats.failed();
                shared.record_error("udp", format!("send IPv6 origin packet failed: {result:?}"));
                flows.remove(&peer);
            }
        }
    }
}

/// Installs a finished IPv6 setup. The caller reauthorizes each queued packet.
fn install_chain(
    ready: Ready<SocketAddrV6, UdpChain>,
    flows: &mut BTreeMap<SocketAddrV6, UdpFlow>,
    shared: &Shared,
) -> Option<(SocketAddrV6, u64, Vec<Vec<u8>>)> {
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
            shared.record_error("udp", format!("IPv6 UDP chain setup failed: {error}"));
            return None;
        }
    };
    let SocketAddr::V6(origin) = origin else {
        stats.failed();
        return None;
    };
    if chain.target_address() != Some(origin.into()) {
        stats.failed();
        shared.record_error("udp", "IPv6 UDP chain target changed during setup".into());
        return None;
    }
    // Another route took this guest socket while the chain was built.
    if flows.contains_key(&peer) {
        stats.failed();
        return None;
    }
    if flows.len() >= super::MAX_UDP {
        stats.failed();
        {
            let mut counters = lock(&shared.counters);
            counters.udp_capacity_rejections = counters.udp_capacity_rejections.saturating_add(1);
        }
        shared.record_error("udp", "IPv6 UDP flow capacity reached".into());
        return None;
    }
    if let Err(error) = chain.set_nonblocking(true) {
        stats.failed();
        shared.record_error("udp", format!("configure IPv6 origin UDP socket: {error}"));
        return None;
    }
    let generation = super::next_udp_generation();
    flows.insert(
        peer,
        UdpFlow {
            generation,
            peer,
            origin,
            socket: UdpTransport::Chain(chain),
            chained: true,
            stats,
            touched: Instant::now(),
        },
    );
    Some((peer, generation, datagrams))
}

#[cfg(test)]
fn direct_socket(origin: SocketAddrV6) -> io::Result<UdpSocket> {
    let socket = UdpSocket::bind(SocketAddrV6::new(std::net::Ipv6Addr::UNSPECIFIED, 0, 0, 0))?;
    socket.connect(SocketAddr::V6(origin))?;
    Ok(socket)
}

/// Read one bounded group, continuing after the last polled peer next
/// time so a busy prefix cannot starve other flows. No flow can be replaced
/// between collection and authorization on this single UDP worker.
fn collect_udp(
    plan: &Plan,
    batch: &mut UdpBatch,
    ingress: &UdpSocket,
    shared: &Arc<Shared>,
    policy: Option<&crate::managed::Runtime>,
    flows: &mut BTreeMap<SocketAddrV6, UdpFlow>,
) -> bool {
    use std::ops::Bound::{Excluded, Unbounded};
    let now = Instant::now();
    let mut retired = Vec::new();
    let start = batch.cursor;
    for (peer, flow) in flows
        .range((Excluded(start), Unbounded))
        .chain(flows.range(..=start))
    {
        if shared.is_stopping() {
            break;
        }
        batch.cursor = *peer;
        match flow
            .socket
            .recv(batch.buffers.writable(batch.pending.len()))
        {
            Ok(size) => {
                flow.stats.stage("metadata");
                batch.pending.push((*peer, size));
                if batch.pending.len() == super::UDP_BATCH {
                    break;
                }
            }
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) => {}
            Err(error) => {
                flow.stats.failed();
                shared.record_error("udp", format!("IPv6 origin receive failed: {error}"));
                retired.push(*peer);
            }
        }
    }
    let progressed = !retired.is_empty() || !batch.pending.is_empty();
    for peer in retired {
        flows.remove(&peer);
    }
    if !batch.pending.is_empty() {
        let mut observations = batch.lookup(plan, shared);
        for (slot, (peer, size)) in batch.pending.drain(..).enumerate() {
            let verified = observations.next_v6(plan, shared);
            let Some(flow) = flows.get_mut(&peer) else {
                continue;
            };
            if shared.is_stopping() {
                flow.stats.stopped();
                continue;
            }
            let authorized = verified.and_then(|origin| {
                if origin == flow.origin
                    && policy
                        .is_some_and(|runtime| route_v6(runtime, "udp", origin) == Ok(flow.chained))
                {
                    Ok(())
                } else {
                    Err("IPv6 UDP mapping or route changed before reply".into())
                }
            });
            if let Err(error) = authorized {
                flow.stats.failed();
                shared.record_error("udp", error);
                flows.remove(&peer);
                continue;
            }
            flow.stats.stage("relay");
            match ingress.send_to(batch.buffers.payload(slot, size), flow.peer) {
                Ok(sent) if sent == size => {
                    flow.stats.rx(sent);
                    flow.touched = Instant::now();
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                result => {
                    flow.stats.failed();
                    shared.record_error("udp", format!("send IPv6 UDP reply failed: {result:?}"));
                    flows.remove(&peer);
                }
            }
        }
    }
    retire_expired(flows, shared, now);
    progressed
}

fn retire_expired(flows: &mut BTreeMap<SocketAddrV6, UdpFlow>, shared: &Shared, now: Instant) {
    // An idle mapping ended normally: count it like an IPv4 one and let the
    // dropped flow record itself as completed.
    flows.retain(|_, flow| {
        let live = now.duration_since(flow.touched) <= UDP_IDLE_TIMEOUT;
        if !live {
            let mut counters = lock(&shared.counters);
            counters.udp_idle_expirations = counters.udp_idle_expirations.saturating_add(1);
        }
        live
    });
}

#[cfg(windows)]
fn wait(
    ingress: &UdpSocket,
    flows: &mut BTreeMap<SocketAddrV6, UdpFlow>,
    shared: &Shared,
    timeout: Duration,
) -> Result<bool, String> {
    let mut failed = [false; super::MAX_UDP];
    let ready = super::udp_pump::wait_ready(
        ingress,
        timeout,
        flows.values().map(|flow| flow.socket.as_raw_socket()),
        |index| failed[index] = true,
    )?;
    if !ready {
        return Ok(false);
    }
    // A connected origin socket can report an ICMP error here. Retire just that
    // mapping so a persistent error cannot turn the wait into a busy loop.
    let retired: Vec<SocketAddrV6> = flows
        .keys()
        .zip(failed)
        .filter_map(|(peer, failed)| failed.then_some(*peer))
        .collect();
    for peer in retired {
        if let Some(flow) = flows.remove(&peer) {
            flow.stats.failed();
            shared.record_error("udp", "IPv6 origin socket readiness failed".into());
        }
    }
    Ok(true)
}

#[cfg(not(windows))]
fn wait(
    _ingress: &UdpSocket,
    _flows: &mut BTreeMap<SocketAddrV6, UdpFlow>,
    _shared: &Shared,
    _timeout: Duration,
) -> Result<bool, String> {
    thread::sleep(super::POLL_INTERVAL);
    Ok(true)
}

fn destination_v6(
    plan: &Plan,
    protocol: &'static str,
    peer: SocketAddrV6,
    shared: &Shared,
) -> Result<SocketAddrV6, String> {
    let started = Instant::now();
    let observation = super::lookup_one(
        plan,
        Lookup {
            protocol,
            peer: peer.into(),
        },
        shared,
    );
    super::finish_observation_v6(plan, protocol, started, observation, shared)
}

/// Whether `origin` is chained. Only TCP is dialled directly: allowlisted UDP
/// is chained like any other, so an allowlisted STUN server cannot hand a web
/// page the real Windows address (WebRTC).
fn route_v6(
    runtime: &crate::managed::Runtime,
    protocol: &str,
    origin: SocketAddrV6,
) -> Result<bool, String> {
    let direct = protocol == "tcp" && runtime.policy.allows_ipv6(*origin.ip());
    route_v6_decision(origin, direct)
}

fn chain_reason(runtime: &crate::managed::Runtime, origin: SocketAddrV6) -> &'static str {
    if runtime.policy.allows_ipv6(*origin.ip()) {
        "allowlist_udp"
    } else {
        "default_chain"
    }
}

fn route_v6_decision(origin: SocketAddrV6, direct: bool) -> Result<bool, String> {
    if origin.port() == 53 {
        Err("alternate plaintext IPv6 DNS destination rejected".into())
    } else {
        Ok(!direct)
    }
}

#[cfg(test)]
mod benchmarks;

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, Ipv6Addr, SocketAddrV4};

    pub(super) fn plan() -> Arc<Plan> {
        Arc::new(Plan {
            target: crate::host::Distro {
                id: "test-id".into(),
                name: "test-distro".into(),
                base_path: "test-path".into(),
                version: 2,
            },
            cgroup_ns: "test-cgroup-ns".into(),
            cgroup_root: "/test-cgroup".into(),
            boot_id: "test-boot".into(),
            guest: Ipv4Addr::LOCALHOST,
            ingress: SocketAddrV4::new(Ipv4Addr::LOCALHOST, 18080),
            origins: Vec::new(),
            system_dns: None,
            cookie: 1,
            ipv6: Some(Ipv6Plan {
                guest: Ipv6Addr::LOCALHOST,
                ingress: SocketAddrV6::new(Ipv6Addr::LOCALHOST, 18080, 0, 0),
            }),
        })
    }

    pub(super) fn v6(socket: &UdpSocket) -> SocketAddrV6 {
        let SocketAddr::V6(address) = socket.local_addr().unwrap() else {
            unreachable!()
        };
        address
    }

    pub(super) fn direct_flow(shared: &Shared, peer: SocketAddrV6, origin: &UdpSocket) -> UdpFlow {
        let socket = UdpSocket::bind((Ipv6Addr::LOCALHOST, 0)).unwrap();
        socket.connect(origin.local_addr().unwrap()).unwrap();
        UdpFlow {
            generation: super::super::next_udp_generation(),
            peer,
            origin: v6(origin),
            socket: UdpTransport::Direct(socket),
            chained: false,
            stats: shared.flows.begin("udp"),
            touched: Instant::now(),
        }
    }

    #[test]
    fn ipv6_handshake_fifo_rechecks_each_datagram_and_cannot_retarget_after_reuse() {
        let shared = Arc::new(Shared::new());
        let plan = plan();
        let peer = SocketAddrV6::new(Ipv6Addr::LOCALHOST, 49152, 0, 0);
        let origin = "[2001:db8::7]:3478".parse().unwrap();
        let (mut setups, relay) = super::super::tests::queued_udp_fixture(&shared, peer, origin);
        let mut batch = UdpBatch::new();
        let ingress = UdpSocket::bind((Ipv6Addr::LOCALHOST, 0)).unwrap();
        ingress.set_nonblocking(true).unwrap();
        let mut flows = BTreeMap::new();
        let runtime = crate::managed::Runtime::for_test(false);
        let deadline = Instant::now() + Duration::from_secs(3);
        while !receive_udp(
            &plan,
            &mut batch,
            &ingress,
            &shared,
            Some(&runtime),
            &mut flows,
            &mut setups,
        )
        .unwrap()
        {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        }
        assert!(flows.is_empty());
        assert!(setups.idle());
        super::super::tests::check_udp_fixture(&shared, relay, 22);
    }

    #[test]
    fn a_reset_for_an_earlier_reply_does_not_stop_the_ipv6_listener() {
        let shared = Arc::new(Shared::new());
        let plan = plan();
        let mut batch = UdpBatch::new();
        let ingress = UdpSocket::bind((Ipv6Addr::LOCALHOST, 0)).unwrap();
        // A reply to a guest socket that has already closed provokes an ICMP
        // port-unreachable; Windows reports it on this socket's next receive.
        let closed = UdpSocket::bind((Ipv6Addr::LOCALHOST, 0)).unwrap();
        let closed_address = closed.local_addr().unwrap();
        drop(closed);
        ingress.send_to(b"late reply", closed_address).unwrap();
        thread::sleep(Duration::from_millis(100));
        ingress.set_nonblocking(true).unwrap();
        let mut flows = BTreeMap::new();
        let mut setups = ChainSetups::new();
        assert!(
            receive_udp(
                &plan,
                &mut batch,
                &ingress,
                &shared,
                None,
                &mut flows,
                &mut setups
            )
            .is_ok()
        );
        assert!(flows.is_empty());
        // The error was consumed: the next round finds an empty queue.
        assert_eq!(
            receive_udp(
                &plan,
                &mut batch,
                &ingress,
                &shared,
                None,
                &mut flows,
                &mut setups
            ),
            Ok(false)
        );
    }

    #[test]
    fn an_unauthorized_reply_retires_only_its_mapping_without_stopping_the_worker() {
        let shared = Arc::new(Shared::new());
        let plan = plan();
        let mut batch = UdpBatch::new();
        let ingress = UdpSocket::bind((Ipv6Addr::LOCALHOST, 0)).unwrap();
        let origin = UdpSocket::bind((Ipv6Addr::LOCALHOST, 0)).unwrap();
        let replying = SocketAddrV6::new(Ipv6Addr::LOCALHOST, 45_000, 0, 0);
        let quiet = SocketAddrV6::new(Ipv6Addr::LOCALHOST, 45_001, 0, 0);
        let mut flows = BTreeMap::new();
        flows.insert(replying, direct_flow(&shared, replying, &origin));
        flows.insert(quiet, direct_flow(&shared, quiet, &origin));
        let UdpTransport::Direct(socket) = &flows[&replying].socket else {
            unreachable!()
        };
        origin
            .send_to(b"reply", socket.local_addr().unwrap())
            .unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        socket.peek(&mut [0; 8]).unwrap();
        for flow in flows.values() {
            flow.socket.set_nonblocking(true).unwrap();
        }

        assert!(collect_udp(
            &plan, &mut batch, &ingress, &shared, None, &mut flows
        ));
        assert!(!flows.contains_key(&replying));
        assert!(flows.contains_key(&quiet));
        assert!(!shared.is_stopping());
        assert!(lock(&shared.failure).is_none());
        let counters = lock(&shared.counters);
        assert_eq!(counters.udp_failures, 1);
        assert!(
            counters
                .last_error
                .as_deref()
                .is_some_and(|error| error.starts_with("query_transport_closed"))
        );
    }

    #[test]
    fn an_idle_ipv6_worker_waits_instead_of_spinning() {
        let shared = Arc::new(Shared::new());
        let ingress = UdpSocket::bind((Ipv6Addr::LOCALHOST, 0)).unwrap();
        let origin = UdpSocket::bind((Ipv6Addr::LOCALHOST, 0)).unwrap();
        let peer = SocketAddrV6::new(Ipv6Addr::LOCALHOST, 45_002, 0, 0);
        let mut flows = BTreeMap::new();
        flows.insert(peer, direct_flow(&shared, peer, &origin));
        let started = Instant::now();
        wait(&ingress, &mut flows, &shared, super::super::POLL_INTERVAL).unwrap();
        // Nothing is readable, so the wait lasts (about) one poll interval.
        assert!(started.elapsed() >= Duration::from_millis(2));
        assert!(flows.contains_key(&peer));
        assert_eq!(lock(&shared.counters).udp_failures, 0);
    }

    #[test]
    fn dropped_tcp_workers_shut_their_relays_down_and_join_them() {
        use std::io::Read;
        let shared = Arc::new(Shared::new());
        let listener = TcpListener::bind((Ipv6Addr::LOCALHOST, 0)).unwrap();
        let _client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (relay, SocketAddr::V6(peer)) = listener.accept().unwrap() else {
            unreachable!("an IPv6 listener accepts IPv6 peers");
        };
        let mut workers = TcpWorkers {
            shared: Arc::clone(&shared),
            active: Arc::new(Mutex::new(BTreeMap::new())),
            handles: Vec::new(),
        };
        lock(&workers.active).insert(peer, relay.try_clone().unwrap());
        let active = Arc::clone(&workers.active);
        // Like `forward_tcp`: wait on the client in short steps until it is
        // shut down, then deregister. Left alone it would run for 30 seconds.
        workers.handles.push(thread::spawn(move || {
            let mut relay = relay;
            relay
                .set_read_timeout(Some(Duration::from_millis(20)))
                .unwrap();
            let deadline = Instant::now() + Duration::from_secs(30);
            let mut byte = [0];
            while Instant::now() < deadline {
                match relay.read(&mut byte) {
                    Err(error)
                        if matches!(
                            error.kind(),
                            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                        ) => {}
                    _ => break,
                }
            }
            lock(&active).remove(&peer);
        }));
        let active = Arc::clone(&workers.active);
        let started = Instant::now();
        drop(workers);
        assert!(started.elapsed() < Duration::from_secs(10));
        assert!(lock(&active).is_empty());
        assert!(lock(&shared.failure).is_none());
    }

    #[test]
    fn an_idle_ipv6_mapping_completes_and_is_counted() {
        let shared = Arc::new(Shared::new());
        let plan = plan();
        let mut batch = UdpBatch::new();
        let ingress = UdpSocket::bind((Ipv6Addr::LOCALHOST, 0)).unwrap();
        let origin = UdpSocket::bind((Ipv6Addr::LOCALHOST, 0)).unwrap();
        let peer = SocketAddrV6::new(Ipv6Addr::LOCALHOST, 45_003, 0, 0);
        let mut flow = direct_flow(&shared, peer, &origin);
        flow.socket.set_nonblocking(true).unwrap();
        flow.touched = Instant::now() - UDP_IDLE_TIMEOUT - Duration::from_secs(1);
        let mut flows = BTreeMap::from([(peer, flow)]);
        collect_udp(&plan, &mut batch, &ingress, &shared, None, &mut flows);
        assert!(flows.is_empty());
        assert_eq!(lock(&shared.counters).udp_idle_expirations, 1);
        let (connections, _) = shared.flows.snapshot();
        assert_eq!(connections["recent"][0]["status"], "completed");
        assert_eq!(lock(&shared.counters).udp_failures, 0);
    }

    #[test]
    fn rejects_ipv6_plaintext_dns_even_when_the_address_is_allowlisted() {
        let address = SocketAddrV6::new(Ipv6Addr::LOCALHOST, 53, 0, 0);
        assert!(route_v6_decision(address, true).is_err());
        assert_eq!(
            route_v6_decision(SocketAddrV6::new(Ipv6Addr::LOCALHOST, 443, 0, 0), true),
            Ok(false)
        );
    }

    #[test]
    fn allowlisted_ipv6_is_direct_for_tcp_only() {
        let runtime =
            crate::managed::Runtime::for_test_with_direct_ips(false, &["2001:db8:1234::/48"]);
        let stun: SocketAddrV6 = "[2001:db8:1234::9]:3478".parse().unwrap();
        assert_eq!(route_v6(&runtime, "tcp", stun), Ok(false));
        assert_eq!(route_v6(&runtime, "udp", stun), Ok(true));
        assert_eq!(chain_reason(&runtime, stun), "allowlist_udp");
        let other: SocketAddrV6 = "[2001:db8:5678::9]:3478".parse().unwrap();
        assert_eq!(route_v6(&runtime, "udp", other), Ok(true));
        assert_eq!(chain_reason(&runtime, other), "default_chain");
    }

    #[test]
    fn udp_batch_preserves_order_and_refuses_only_the_missing_mapping() {
        use super::super::metadata_lane::MetadataLanes;
        let plan = plan();
        let shared = Shared::new();
        let mut batch = UdpBatch::new();
        let first = SocketAddrV6::new(Ipv6Addr::LOCALHOST, 35001, 0, 0);
        let second = SocketAddrV6::new(Ipv6Addr::LOCALHOST, 35002, 0, 0);
        let origin: SocketAddrV6 = "[2001:db8::2]:443".parse().unwrap();
        batch
            .pending
            .extend([(first, 20), (second, 30), (first, 40)]);
        *lock(&shared.bridge) = Some(MetadataLanes::udp_fixture(move |keys| {
            assert_eq!(
                keys.iter().map(|k| k.peer.port()).collect::<Vec<_>>(),
                [35001, 35002, 35001]
            );
            assert!(keys.iter().all(|k| k.protocol == "udp"));
            Ok(crate::query_bridge::BatchOrigins {
                origins: vec![Some(origin.into()), None, Some(origin.into())],
                kernel_read_us: 1,
                decode_lookup_us: 0,
            })
        }));
        let mut group = batch.lookup(&plan, &shared);
        assert_eq!(group.next_v6(&plan, &shared).unwrap(), origin);
        assert!(group.next_v6(&plan, &shared).is_err());
        assert_eq!(group.next_v6(&plan, &shared).unwrap(), origin);
        batch.pending[0].0.set_port(0);
        assert!(
            batch
                .lookup(&plan, &shared)
                .next_v6(&plan, &shared)
                .unwrap_err()
                .contains("unauthorized")
        );
    }

    #[test]
    fn tcp_lookup_does_not_wait_for_an_ipv6_udp_observation() {
        use super::super::metadata_lane::MetadataLanes;
        use std::sync::mpsc;
        let plan = plan();
        let listener = TcpListener::bind((Ipv6Addr::LOCALHOST, 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let ingress = UdpSocket::bind((Ipv6Addr::LOCALHOST, 0)).unwrap();
        let guest = UdpSocket::bind((Ipv6Addr::LOCALHOST, 0)).unwrap();
        let shared = Arc::new(Shared::new());
        let (entered, started) = mpsc::channel();
        let (release, wait) = mpsc::channel::<()>();
        let (queried, tcp) = mpsc::channel();
        *lock(&shared.bridge) = Some(MetadataLanes::fixture(
            move |keys| {
                assert_eq!(keys[0].protocol, "tcp");
                queried.send(()).unwrap();
                Err("query_transport_test".into())
            },
            move |keys| {
                assert_eq!(keys[0].protocol, "udp");
                entered.send(()).unwrap();
                let _ = wait.recv_timeout(Duration::from_secs(5));
                Err("query_transport_test".into())
            },
        ));
        guest
            .send_to(b"packet", ingress.local_addr().unwrap())
            .unwrap();
        let worker_shared = Arc::clone(&shared);
        let worker = thread::spawn(move || run(plan, listener, ingress, worker_shared, None));
        let observed = started.recv_timeout(Duration::from_secs(5)).is_ok();
        let client = TcpStream::connect(address);
        let reached_lookup = tcp.recv_timeout(Duration::from_secs(2)).is_ok();
        shared.request_stop();
        drop(release);
        drop(client);
        worker.join().unwrap().unwrap();
        assert!(observed && reached_lookup);
    }

    #[test]
    fn busy_ipv6_replies_rotate_after_one_bounded_lookup_per_turn() {
        use super::super::{UDP_BATCH, metadata_lane::MetadataLanes};
        let plan = plan();
        let shared = Arc::new(Shared::new());
        let runtime = crate::managed::Runtime::for_test(false);
        let ingress = UdpSocket::bind((Ipv6Addr::LOCALHOST, 0)).unwrap();
        let upstream = UdpSocket::bind((Ipv6Addr::LOCALHOST, 0)).unwrap();
        let target: SocketAddrV6 = "[2001:db8::9]:443".parse().unwrap();
        let mut flows = BTreeMap::new();
        let mut guests = Vec::new();
        for _ in 0..2 * UDP_BATCH {
            let guest = UdpSocket::bind((Ipv6Addr::LOCALHOST, 0)).unwrap();
            guest
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let peer = v6(&guest);
            let mut flow = direct_flow(&shared, peer, &upstream);
            // A local socket stands in for the authenticated chain transport.
            flow.chained = true;
            flow.origin = target;
            let UdpTransport::Direct(socket) = &flow.socket else {
                unreachable!()
            };
            for sequence in 0..2u8 {
                upstream
                    .send_to(&[sequence], socket.local_addr().unwrap())
                    .unwrap();
            }
            socket
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            socket.peek(&mut [0; 1]).unwrap();
            socket.set_nonblocking(true).unwrap();
            flows.insert(peer, flow);
            guests.push(guest);
        }
        let (observed, groups) = std::sync::mpsc::channel();
        *lock(&shared.bridge) = Some(MetadataLanes::udp_fixture(move |keys| {
            observed
                .send(keys.iter().map(|k| k.peer).collect::<Vec<_>>())
                .unwrap();
            Ok(crate::query_bridge::BatchOrigins {
                origins: vec![Some(target.into()); keys.len()],
                kernel_read_us: 0,
                decode_lookup_us: 0,
            })
        }));
        let mut batch = UdpBatch::new();
        let expected = flows
            .keys()
            .copied()
            .map(SocketAddr::V6)
            .collect::<Vec<_>>();
        for chunk in expected.chunks(UDP_BATCH) {
            assert!(collect_udp(
                &plan,
                &mut batch,
                &ingress,
                &shared,
                Some(&runtime),
                &mut flows
            ));
            assert_eq!(groups.try_recv().unwrap(), chunk);
        }
        assert!(groups.try_recv().is_err());
        for guest in guests {
            let mut received = [255];
            assert_eq!(guest.recv(&mut received).unwrap(), 1);
            assert_eq!(received, [0]);
        }
    }
}
