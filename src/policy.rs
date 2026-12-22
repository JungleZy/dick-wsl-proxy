use std::fs::File;
use std::io::{self, Read, Write};
use std::net::{
    IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6, TcpStream, UdpSocket,
};
use std::path::Path;
#[cfg(test)]
use std::sync::atomic::Ordering;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::credential::{self, Endpoint, Residential};

mod dialer;
pub(crate) mod domestic;
mod http_connect;
pub(crate) mod profile;
mod residential_probe;
pub(crate) mod udp_probe;
pub(crate) use dialer::ChainTarget;
use dialer::{Dialer, ResidentialPath};
use udp_probe::Stage;
const SETUP_TIMEOUT: Duration = Duration::from_secs(15);
/// Why a UDP chain is refused when the residential proxy is an HTTP proxy.
pub(crate) const RESIDENTIAL_HTTP_NO_UDP: &str = "residential HTTP proxy cannot relay UDP";
const MAX_CONFIG: u64 = 1024 * 1024;

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Config {
    first_hop: String,
    credential: String,
    dns_upstream: String,
    dns_tls_name: String,
    direct_ips: Vec<String>,
    direct_domains: Vec<String>,
    direct_suffixes: Vec<String>,
    #[serde(default = "default_health_domain")]
    health_domain: String,
    #[serde(default)]
    allow_loopback_residential: bool,
    // Forwarding limits. Defaults are not written, so a profile that keeps
    // them stays readable by builds that predate these fields.
    #[serde(
        default = "default_max_tcp",
        skip_serializing_if = "is_default_max_tcp"
    )]
    max_tcp_connections: u32,
    #[serde(
        default = "default_tcp_idle",
        skip_serializing_if = "is_default_tcp_idle"
    )]
    tcp_idle_timeout_seconds: u64,
    #[serde(
        default = "default_half_close",
        skip_serializing_if = "is_default_half_close"
    )]
    tcp_half_close_timeout_seconds: u64,
    // DoH upstream for whitelisted names, dialled directly from Windows so
    // they resolve to the addresses the direct path should use. `null` turns
    // it off (whitelisted names then resolve through the chain like others).
    // Defaults are not written, like the limits above.
    #[serde(
        default = "default_direct_dns_upstream",
        skip_serializing_if = "is_default_direct_dns_upstream"
    )]
    direct_dns_upstream: Option<String>,
    #[serde(
        default = "default_direct_dns_tls_name",
        skip_serializing_if = "is_default_direct_dns_tls_name"
    )]
    direct_dns_tls_name: String,
    // fake-ip: names outside the whitelist get a stand-in address and are
    // resolved by the residential proxy. Off unless set to true; the default
    // is not written.
    #[serde(
        default = "default_fake_ip",
        skip_serializing_if = "is_default_fake_ip"
    )]
    fake_ip: bool,
    // Pool settings from one earlier build. The pool is adaptive now: they
    // are still accepted so such a profile loads, but never used or written.
    #[serde(default, skip_serializing, rename = "tunnel_pool_max")]
    _legacy_tunnel_pool_max: Option<serde_json::Value>,
    #[serde(default, skip_serializing, rename = "tunnel_pool_demand_seconds")]
    _legacy_tunnel_pool_demand: Option<serde_json::Value>,
}

impl Config {
    pub(crate) fn first_hop_port(&self) -> Option<u16> {
        self.first_hop
            .parse::<std::net::SocketAddrV4>()
            .ok()
            .map(|address| address.port())
    }
}

const DEFAULT_DIRECT_DNS_UPSTREAM: &str = "223.5.5.5:443";
const DEFAULT_DIRECT_DNS_TLS_NAME: &str = "dns.alidns.com";

fn default_direct_dns_upstream() -> Option<String> {
    Some(DEFAULT_DIRECT_DNS_UPSTREAM.into())
}

fn is_default_direct_dns_upstream(value: &Option<String>) -> bool {
    value.as_deref() == Some(DEFAULT_DIRECT_DNS_UPSTREAM)
}

fn default_direct_dns_tls_name() -> String {
    DEFAULT_DIRECT_DNS_TLS_NAME.into()
}

fn is_default_direct_dns_tls_name(value: &String) -> bool {
    value == DEFAULT_DIRECT_DNS_TLS_NAME
}

fn default_fake_ip() -> bool {
    false
}

fn is_default_fake_ip(value: &bool) -> bool {
    !*value
}

fn default_health_domain() -> String {
    "ippure.com".into()
}

const DEFAULT_MAX_TCP: u32 = 256;
const DEFAULT_TCP_IDLE_SECONDS: u64 = 30 * 60;
const DEFAULT_HALF_CLOSE_SECONDS: u64 = 60;
const MAX_TCP_RANGE: std::ops::RangeInclusive<u32> = 16..=1024;
const TCP_IDLE_RANGE: std::ops::RangeInclusive<u64> = 30..=86_400;
const HALF_CLOSE_RANGE: std::ops::RangeInclusive<u64> = 5..=3_600;

fn default_max_tcp() -> u32 {
    DEFAULT_MAX_TCP
}
fn is_default_max_tcp(value: &u32) -> bool {
    *value == DEFAULT_MAX_TCP
}
fn default_tcp_idle() -> u64 {
    DEFAULT_TCP_IDLE_SECONDS
}
fn is_default_tcp_idle(value: &u64) -> bool {
    *value == DEFAULT_TCP_IDLE_SECONDS
}
fn default_half_close() -> u64 {
    DEFAULT_HALF_CLOSE_SECONDS
}
fn is_default_half_close(value: &u64) -> bool {
    *value == DEFAULT_HALF_CLOSE_SECONDS
}

/// TCP forwarding limits, fixed for the life of one takeover.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Limits {
    /// Concurrent guest TCP connections, DNS over TCP included.
    pub(crate) max_tcp: usize,
    /// A connection without traffic in either direction for this long is closed.
    pub(crate) tcp_idle: Duration,
    /// After one side ends, the other may stay quiet this long.
    pub(crate) half_close: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_tcp: DEFAULT_MAX_TCP as usize,
            tcp_idle: Duration::from_secs(DEFAULT_TCP_IDLE_SECONDS),
            half_close: Duration::from_secs(DEFAULT_HALF_CLOSE_SECONDS),
        }
    }
}

impl Config {
    pub(crate) fn validate_draft(&self) -> Result<(), String> {
        credential::valid_name(&self.credential)?;
        Validated::new(self.clone()).map(|_| ())
    }

    /// The credential label is metadata now that the settings live in SQLite.
    pub(crate) fn set_credential(&mut self, name: String) {
        self.credential = name;
    }
}

struct Network {
    address: IpAddr,
    mask: u128,
}

// Immutable, secret-bearing runtime state. Never serialize or derive Debug for this type.
pub struct Policy {
    credential_ref: String,
    first_hop: SocketAddrV4,
    residential: Residential,
    dns_upstream: SocketAddrV4,
    dns_tls_name: String,
    direct_ips: Vec<Network>,
    direct_domains: Vec<String>,
    direct_suffixes: Vec<String>,
    health_domain: String,
    limits: Limits,
    direct_dns: Option<(SocketAddrV4, String)>,
    fake_ip: bool,
    /// Builds the TCP chains and keeps a few authenticated tunnels ready.
    dialer: Arc<Dialer>,
    vm_udp: Option<udp_probe::Recovery>,
    // A paired Docker guest can only narrow an already loaded policy.
    vm_residential_exit: OnceLock<Ipv4Addr>,
}

impl Drop for Policy {
    fn drop(&mut self) {
        self.dialer.close();
    }
}

/// The largest datagram a UDP socket can return.
const MAX_UDP_DATAGRAM: usize = 65_535;

/// A SOCKS5 UDP relay. In first-hop mode the first-hop relay carries an inner
/// SOCKS5 datagram addressed to the residential relay. In direct mode the
/// socket sends the residential envelope itself.
pub(crate) struct UdpChain {
    socket: UdpSocket,
    /// The residential server's UDP relay, as the first hop is told it. It is
    /// absent when the socket is talking directly to the residential relay.
    residential_relay: Option<UdpTarget>,
    target: UdpTarget,
    /// Kept alive as long as the association, e.g. a fake-ip lease.
    _held: Option<Box<dyn std::any::Any + Send + Sync>>,
    // Keep both TCP UDP-ASSOCIATE control channels alive for the lifetime of
    // the UDP mapping. They are intentionally opaque after the handshake.
    _first_control: Option<TcpStream>,
    _residential_control: TcpStream,
}

/// Where one layer of a chained UDP mapping sends. A name is resolved by the
/// proxy that forwards that layer: the residential proxy for a target, the
/// first hop for a residential server given by name. Its replies then come
/// from the address it chose, which the first reply on the target port pins
/// for the rest of the mapping.
enum UdpTarget {
    Address(SocketAddr),
    Name {
        name: String,
        port: u16,
        pinned: std::sync::Mutex<Option<SocketAddr>>,
    },
}

/// Where one layer of a UDP reply says it came from. Some proxies echo the
/// name a datagram was sent to instead of the address they resolved.
enum ReplySource<'a> {
    Address(SocketAddr),
    Name(&'a [u8], u16),
}

impl UdpTarget {
    fn named(name: &str, port: u16) -> Self {
        Self::Name {
            name: name.to_owned(),
            port,
            pinned: std::sync::Mutex::new(None),
        }
    }

    /// `payload` in a SOCKS5 UDP layer addressed here.
    fn wrap(&self, payload: &[u8]) -> Vec<u8> {
        match self {
            Self::Address(address) => UdpChain::packet(*address, payload),
            Self::Name { name, port, .. } => UdpChain::named_packet(name, *port, payload),
        }
    }

    fn accepts(&self, source: ReplySource<'_>) -> bool {
        let origin = match (self, source) {
            (Self::Name { name, port, .. }, ReplySource::Name(echoed, echoed_port)) => {
                return echoed_port == *port && echoed.eq_ignore_ascii_case(name.as_bytes());
            }
            (_, ReplySource::Name(..)) => return false,
            (_, ReplySource::Address(origin)) => origin,
        };
        match self {
            Self::Address(address) => same_endpoint(origin, *address),
            Self::Name { port, pinned, .. } => {
                if origin.port() != *port {
                    return false;
                }
                let mut pinned = pinned.lock().unwrap_or_else(|e| e.into_inner());
                match *pinned {
                    Some(previous) => same_endpoint(origin, previous),
                    None => {
                        *pinned = Some(origin);
                        true
                    }
                }
            }
        }
    }
}

impl UdpChain {
    #[cfg(test)]
    pub(crate) fn for_test(socket: UdpSocket, target: SocketAddr, control: TcpStream) -> Self {
        Self {
            socket,
            residential_relay: None,
            target: UdpTarget::Address(target),
            _held: None,
            _first_control: None,
            _residential_control: control,
        }
    }

    /// The address encoded in the proxy envelope. Name targets keep their
    /// fake-IP lease pinned for the lifetime of the association.
    pub(crate) fn target_address(&self) -> Option<SocketAddr> {
        match &self.target {
            UdpTarget::Address(address) => Some(*address),
            UdpTarget::Name { .. } => None,
        }
    }

    pub(crate) fn holding(mut self, held: Box<dyn std::any::Any + Send + Sync>) -> Self {
        self._held = Some(held);
        self
    }

    fn named_packet(name: &str, port: u16, payload: &[u8]) -> Vec<u8> {
        let mut packet = Vec::with_capacity(7 + name.len() + payload.len());
        packet.extend_from_slice(&[0, 0, 0, 3, name.len() as u8]);
        packet.extend_from_slice(name.as_bytes());
        packet.extend_from_slice(&port.to_be_bytes());
        packet.extend_from_slice(payload);
        packet
    }

    fn packet(destination: impl Into<SocketAddr>, payload: &[u8]) -> Vec<u8> {
        let destination = destination.into();
        let capacity = match destination {
            SocketAddr::V4(_) => 10,
            SocketAddr::V6(_) => 22,
        };
        let mut packet = Vec::with_capacity(capacity + payload.len());
        packet.extend_from_slice(&[0, 0, 0]);
        match destination {
            SocketAddr::V4(destination) => {
                packet.push(1);
                packet.extend_from_slice(&destination.ip().octets());
                packet.extend_from_slice(&destination.port().to_be_bytes());
            }
            SocketAddr::V6(destination) => {
                packet.push(4);
                packet.extend_from_slice(&destination.ip().octets());
                packet.extend_from_slice(&destination.port().to_be_bytes());
            }
        }
        packet.extend_from_slice(payload);
        packet
    }

    /// One SOCKS5 UDP layer of a reply: where it came from, and what it
    /// carries.
    fn split_layer(bytes: &[u8]) -> io::Result<(ReplySource<'_>, &[u8])> {
        if bytes.len() < 4 || bytes[..3] != [0, 0, 0] {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid nested SOCKS5 UDP response",
            ));
        }
        if bytes[3] == 3 {
            let length = usize::from(*bytes.get(4).unwrap_or(&0));
            let end = 5 + length + 2;
            if length == 0 || bytes.len() < end {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "truncated nested SOCKS5 UDP name",
                ));
            }
            let port = u16::from_be_bytes([bytes[end - 2], bytes[end - 1]]);
            return Ok((
                ReplySource::Name(&bytes[5..5 + length], port),
                &bytes[end..],
            ));
        }
        let (origin, end) = decode_udp_address(bytes, 3)?;
        Ok((ReplySource::Address(origin), &bytes[end..]))
    }

    fn parse_packet<'a>(
        bytes: &'a [u8],
        relay: &UdpTarget,
        target: &UdpTarget,
    ) -> io::Result<&'a [u8]> {
        let (source, inner) = Self::split_layer(bytes)?;
        if !relay.accepts(source) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unexpected nested SOCKS5 UDP source",
            ));
        }
        // The outer relay's payload is itself an inner SOCKS5 UDP response.
        let (source, payload) = Self::split_layer(inner)?;
        if !target.accepts(source) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unexpected residential SOCKS5 UDP destination",
            ));
        }
        Ok(payload)
    }

    fn parse_direct_packet<'a>(bytes: &'a [u8], target: &UdpTarget) -> io::Result<&'a [u8]> {
        let (source, payload) = Self::split_layer(bytes)?;
        if !target.accepts(source) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unexpected residential SOCKS5 UDP source",
            ));
        }
        Ok(payload)
    }

    pub(crate) fn send(&self, payload: &[u8]) -> io::Result<usize> {
        if payload.len() > 65_487 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "nested SOCKS5 UDP payload is too large",
            ));
        }
        let inner = self.target.wrap(payload);
        let packet = if let Some(relay) = self.residential_relay.as_ref() {
            relay.wrap(&inner)
        } else {
            inner
        };
        let sent = self.socket.send(&packet)?;
        if sent == packet.len() {
            Ok(payload.len())
        } else {
            Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "nested SOCKS5 UDP datagram was truncated",
            ))
        }
    }

    /// Receives one reply's payload into the front of `buffer`. The ingress
    /// polls every mapping each round, mostly finding nothing, so a full-size
    /// buffer is received into directly and nothing is allocated per call.
    pub(crate) fn recv(&self, buffer: &mut [u8]) -> io::Result<usize> {
        if buffer.len() < MAX_UDP_DATAGRAM {
            let mut packet = vec![0; MAX_UDP_DATAGRAM];
            let size = self.recv(&mut packet)?;
            if size > buffer.len() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "nested SOCKS5 UDP payload exceeds ingress buffer",
                ));
            }
            buffer[..size].copy_from_slice(&packet[..size]);
            return Ok(size);
        }
        let size = self.socket.recv(buffer)?;
        let payload = match &self.residential_relay {
            Some(relay) => Self::parse_packet(&buffer[..size], relay, &self.target)?.len(),
            None => Self::parse_direct_packet(&buffer[..size], &self.target)?.len(),
        };
        // The payload is always the tail of the datagram, after one or two
        // SOCKS5 UDP headers.
        buffer.copy_within(size - payload..size, 0);
        Ok(payload)
    }

    pub(crate) fn set_nonblocking(&self, nonblocking: bool) -> io::Result<()> {
        self.socket.set_nonblocking(nonblocking)
    }

    #[cfg(any(windows, test))]
    pub(crate) fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        self.socket.set_read_timeout(timeout)
    }

    #[cfg(test)]
    pub(crate) fn peek(&self, buffer: &mut [u8]) -> io::Result<usize> {
        self.socket.peek(buffer)
    }

    #[cfg(windows)]
    pub(crate) fn as_raw_socket(&self) -> std::os::windows::io::RawSocket {
        use std::os::windows::io::AsRawSocket;
        self.socket.as_raw_socket()
    }

    #[cfg(not(windows))]
    pub(crate) fn as_raw_socket(&self) -> std::os::unix::io::RawFd {
        use std::os::fd::AsRawFd;
        self.socket.as_raw_fd()
    }
}

fn decode_udp_address(bytes: &[u8], offset: usize) -> io::Result<(SocketAddr, usize)> {
    let atyp = *bytes.get(offset).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "missing nested SOCKS5 address type",
        )
    })?;
    match atyp {
        1 => {
            let end = offset.checked_add(1 + 4 + 2).ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "nested SOCKS5 address overflow")
            })?;
            if bytes.len() < end {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "truncated nested SOCKS5 IPv4 address",
                ));
            }
            let ip = Ipv4Addr::new(
                bytes[offset + 1],
                bytes[offset + 2],
                bytes[offset + 3],
                bytes[offset + 4],
            );
            let port = u16::from_be_bytes([bytes[offset + 5], bytes[offset + 6]]);
            if port == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "nested SOCKS5 address has zero port",
                ));
            }
            Ok((SocketAddr::V4(SocketAddrV4::new(ip, port)), end))
        }
        4 => {
            let end = offset.checked_add(1 + 16 + 2).ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "nested SOCKS5 address overflow")
            })?;
            if bytes.len() < end {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "truncated nested SOCKS5 IPv6 address",
                ));
            }
            let mut octets = [0; 16];
            octets.copy_from_slice(&bytes[offset + 1..offset + 17]);
            let ip = Ipv6Addr::from(octets);
            let port = u16::from_be_bytes([bytes[offset + 17], bytes[offset + 18]]);
            if port == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "nested SOCKS5 address has zero port",
                ));
            }
            Ok((SocketAddr::V6(SocketAddrV6::new(ip, port, 0, 0)), end))
        }
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unsupported nested SOCKS5 address type",
        )),
    }
}

fn same_endpoint(left: SocketAddr, right: SocketAddr) -> bool {
    match (left, right) {
        (SocketAddr::V4(left), SocketAddr::V4(right)) => left == right,
        (SocketAddr::V6(left), SocketAddr::V6(right)) => {
            left.ip() == right.ip() && left.port() == right.port()
        }
        _ => false,
    }
}

impl Policy {
    pub fn from_file(path: &Path, distro_id: &str) -> Result<Self, String> {
        let file = File::open(path).map_err(|_| "cannot open policy file")?;
        let mut bytes = Vec::new();
        file.take(MAX_CONFIG + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| "cannot read policy file")?;
        if bytes.len() as u64 > MAX_CONFIG {
            return Err("policy file exceeds size limit".into());
        }
        let config = profile::decode_policy(&bytes)?;
        let validated = Validated::new(config)?;
        // Residential settings live in the local SQLite store, not the policy file.
        let residential = crate::desktop_store::load_credential(distro_id)?;
        Self::assemble(validated, residential)
    }

    fn assemble(config: Validated, residential: Residential) -> Result<Self, String> {
        Self::assemble_for_store(config, residential)
    }

    pub(crate) fn assemble_for_store(
        config: Validated,
        residential: Residential,
    ) -> Result<Self, String> {
        // `None` for a host name: only the first hop learns its address, so
        // there is nothing to compare here.
        let server = residential.endpoint().address();
        if server.is_some_and(|server| server.ip().is_loopback())
            && !config.allow_loopback_residential
        {
            return Err("loopback residential endpoint requires explicit laboratory opt-in".into());
        }
        if server == Some(config.first_hop)
            || config.dns_upstream == config.first_hop
            || server == Some(config.dns_upstream)
            || config.direct_dns.as_ref().is_some_and(|(upstream, _)| {
                *upstream == config.first_hop || server == Some(*upstream)
            })
        {
            return Err("policy contains an endpoint loop".into());
        }
        let dialer = Arc::new(Dialer::new(
            config.first_hop,
            residential.clone(),
            dialer::effective(dialer::PoolSettings::ADAPTIVE),
        ));
        Ok(Self {
            credential_ref: config.credential,
            first_hop: config.first_hop,
            residential,
            dns_upstream: config.dns_upstream,
            dns_tls_name: config.dns_tls_name,
            direct_ips: config.direct_ips,
            direct_domains: config.direct_domains,
            direct_suffixes: config.direct_suffixes,
            health_domain: config.health_domain,
            limits: config.limits,
            direct_dns: config.direct_dns,
            fake_ip: config.fake_ip,
            dialer,
            vm_udp: None,
            vm_residential_exit: OnceLock::new(),
        })
    }

    /// Prefer a direct transport to the residential proxy when it answers a
    /// real login and CONNECT from Windows. The final destination still sees
    /// the residential proxy's exit, because this path never dials the target
    /// directly. The selection is fixed for the takeover.
    pub(crate) fn prefer_direct_residential(&self) -> bool {
        if self.probe_direct().is_ok() {
            self.dialer.use_direct();
            true
        } else {
            false
        }
    }

    pub(crate) fn residential_path(&self) -> &'static str {
        self.dialer.path().as_str()
    }

    /// Retire only this session's dialer. An ingress can remain bound while
    /// rejecting new connections. Do not change the saved profile or other VMs.
    pub(crate) fn stop_dialing(&self) {
        self.dialer.close();
    }

    /// A cached DNS response or a pooled DoH connection does not open a
    /// fresh tunnel. Check the same session latch on those paths as well.
    pub(crate) fn residential_open(&self) -> bool {
        self.dialer.ensure_open().is_ok()
    }

    pub(crate) fn limits(&self) -> Limits {
        self.limits
    }

    /// What this takeover runs with, for the status reply. The residential
    /// endpoint is here because settings saved during a takeover only apply
    /// to the next one: the desktop shows the address the exit check is
    /// against, not the one saved since. Never the username or password.
    pub(crate) fn public_summary(&self) -> serde_json::Value {
        serde_json::json!({"first_hop":self.first_hop,"residential":self.residential.endpoint().to_string(),"residential_protocol":self.residential.protocol().as_str(),"residential_path":self.residential_path(),"credential":self.credential_ref,"dns_upstream":self.dns_upstream,"dns_tls_name":self.dns_tls_name,"health_domain":self.health_domain,"tunnels":self.dialer.report()})
    }

    /// Whether `ip` is the residential server's own address; `None` when the
    /// server is given by name, which leaves nothing to compare with.
    pub(crate) fn matches_residence(&self, ip: Ipv4Addr) -> Option<bool> {
        self.residential
            .endpoint()
            .address()
            .map(|server| *server.ip() == ip)
    }

    /// Whether `dest` is the residential server itself. Never true for a
    /// server given by name: its address is not known here.
    fn is_residential_server(&self, dest: SocketAddrV4) -> bool {
        self.residential.endpoint().address() == Some(dest)
    }

    /// Establishes the selected path to an authenticated residential proxy
    /// (SOCKS5 or HTTP CONNECT) -> literal IPv4.
    /// The single deadline covers both handshakes, including partial reads and writes.
    pub fn chain(&self, dest: SocketAddrV4) -> Result<TcpStream, String> {
        if dest == self.first_hop
            || self.is_residential_server(dest)
            || (dest != self.dns_upstream && !valid_endpoint(dest, cfg!(test)))
        {
            return Err("chain destination is reserved or unsupported".into());
        }
        self.dialer
            .chain(&ChainTarget::Address(SocketAddr::V4(dest)))
    }

    /// The same chain to a name the residential proxy resolves itself
    /// (fake-ip). The local destination checks of `chain` cannot apply: the
    /// residential side decides what the name means.
    pub fn chain_name(&self, name: &str, port: u16) -> Result<TcpStream, String> {
        if !valid_chain_name(name) || port == 0 {
            return Err("chain name is not a valid host name".into());
        }
        self.dialer.chain(&ChainTarget::Name(name.to_owned(), port))
    }

    /// Diagnostic only: one CONNECT on an already authenticated residential
    /// tunnel, timed from request to reply (see `chain-probe`).
    pub(crate) fn probe_connect(&self, target: &ChainTarget) -> Result<Duration, String> {
        if let ChainTarget::Address(SocketAddr::V4(dest)) = target
            && (*dest == self.first_hop
                || self.is_residential_server(*dest)
                || !valid_endpoint(*dest, false))
        {
            return Err("probe destination is reserved or unsupported".into());
        }
        self.dialer.probe_connect(target)
    }

    /// Establishes the same authenticated chain for an IPv6 literal. The IPv6
    /// ingress worker uses it for TCP destinations that `direct_ips` does not
    /// cover (port 53 is refused before routing).
    pub fn chain_ipv6(&self, dest: SocketAddrV6) -> Result<TcpStream, String> {
        if !valid_ipv6_endpoint(dest) {
            return Err("IPv6 chain destination is reserved or unsupported".into());
        }
        self.dialer
            .chain(&ChainTarget::Address(SocketAddr::V6(dest)))
    }

    /// Have the residential proxy resolve the name carried by a fake IP.
    pub(crate) fn chain_udp_name(&self, name: &str, port: u16) -> Result<UdpChain, String> {
        if !valid_chain_name(name) || port == 0 {
            return Err("UDP chain name is not a valid host name".into());
        }
        self.open_udp_flow(|limit, stage| {
            self.associate(UdpTarget::named(name, port), limit, stage)
        })
    }

    pub(crate) fn chain_udp(&self, dest: impl Into<SocketAddr>) -> Result<UdpChain, String> {
        let dest = dest.into();
        self.open_udp_flow(|limit, stage| self.chain_udp_before(dest, limit, stage))
    }

    fn chain_udp_before(
        &self,
        dest: SocketAddr,
        limit: Option<Instant>,
        stage: &mut Stage,
    ) -> Result<UdpChain, String> {
        let valid = match dest {
            SocketAddr::V4(dest) => {
                dest != self.first_hop
                    && !self.is_residential_server(dest)
                    && dest != self.dns_upstream
                    && valid_endpoint(dest, cfg!(test))
            }
            SocketAddr::V6(dest) => valid_ipv6_endpoint(dest),
        };
        if !valid {
            return Err("UDP chain destination is reserved or unsupported".into());
        }
        self.associate(UdpTarget::Address(dest), limit, stage)
    }

    /// Every application UDP flow uses a residential envelope. In first-hop
    /// mode it is carried inside a second envelope addressed to that relay.
    fn associate(
        &self,
        target: UdpTarget,
        limit: Option<Instant>,
        stage: &mut Stage,
    ) -> Result<UdpChain, String> {
        self.dialer.ensure_open()?;
        // Nothing is dialed: an HTTP proxy has no UDP to offer, and SOCKS5
        // bytes, credentials least of all, must not reach it.
        if self.residential.protocol() == credential::Protocol::Http {
            return Err(RESIDENTIAL_HTTP_NO_UDP.into());
        }
        let normal = Instant::now() + SETUP_TIMEOUT;
        let deadline = limit.map_or(normal, |t| normal.min(t));
        // Only the first hop speaks unauthenticated SOCKS5. Its UDP control
        // channel stays open for as long as the outer envelope is in use.
        let outer = if self.dialer.path() == ResidentialPath::FirstHop {
            *stage = Stage::FirstHopConnect;
            let mut control = TcpStream::connect_timeout(
                &SocketAddr::V4(self.first_hop),
                remaining(deadline)?,
            )
            .map_err(|_| "cannot connect to first-hop SOCKS5 endpoint for UDP".to_string())?;
            control
                .set_nodelay(true)
                .map_err(|_| "cannot configure first-hop UDP control socket".to_string())?;
            *stage = Stage::FirstHopMethod;
            negotiate_no_auth(&mut control, deadline)?;
            *stage = Stage::FirstHopAssociate;
            let relay = local_udp_relay(&mut control, deadline, "first-hop")?;
            Some((control, relay))
        } else {
            None
        };

        // open_residential has already completed the first-hop CONNECT when
        // needed. Both paths now start the same residential SOCKS5 session.
        *stage = Stage::ResidentialConnect;
        let mut control = self.dialer.open_residential(deadline)?;
        *stage = Stage::ResidentialMethod;
        send(&mut control, &[5, 1, 2], deadline)?;
        expect(
            &mut control,
            &[5, 2],
            deadline,
            "residential UDP authentication method rejected",
        )?;
        *stage = Stage::ResidentialAuth;
        {
            let mut packet = AuthPacket([0; 513]);
            let len = self.residential.auth_packet(&mut packet.0);
            send(&mut control, &packet.0[..len], deadline)?;
        }
        expect(
            &mut control,
            &[1, 0],
            deadline,
            "residential UDP authentication rejected",
        )?;
        *stage = Stage::ResidentialAssociate;
        let (first_control, relay, residential_relay) = match outer {
            Some((first, relay)) => {
                let bound = udp_associate(&mut control, deadline, "residential")?;
                let inner = residential_relay(self.residential.endpoint(), bound);
                (Some(first), relay, Some(inner))
            }
            None => (
                None,
                local_udp_relay(&mut control, deadline, "residential")?,
                None,
            ),
        };
        if matches!(&target, UdpTarget::Address(addr) if *addr == SocketAddr::V4(relay)) {
            return Err("SOCKS5 UDP relay equals the requested destination".into());
        }
        *stage = Stage::LocalSocket;
        let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))
            .map_err(|error| format!("bind SOCKS5 UDP socket: {error}"))?;
        socket
            .connect(SocketAddr::V4(relay))
            .map_err(|error| format!("connect SOCKS5 UDP relay: {error}"))?;
        socket
            .set_nonblocking(true)
            .map_err(|_| "cannot configure SOCKS5 UDP socket".to_string())?;
        Ok(UdpChain {
            socket,
            residential_relay,
            target,
            _held: None,
            _first_control: first_control,
            _residential_control: control,
        })
    }

    pub(crate) fn restrict_vm_to_residential(&self, ip: Ipv4Addr) -> Result<(), String> {
        self.vm_residential_exit
            .set(ip)
            .map_err(|_| "vm_exit_already_set".into())
    }

    pub(crate) fn vm_residential_exit(&self) -> Option<Ipv4Addr> {
        self.vm_residential_exit.get().copied()
    }

    pub(crate) fn residential_only(&self) -> bool {
        self.vm_residential_exit().is_some()
    }

    pub fn allows_ip(&self, ip: Ipv4Addr) -> bool {
        if self.residential_only() {
            return false;
        }
        let address = u32::from(ip);
        self.direct_ips.iter().any(|network| {
            matches!(network.address, IpAddr::V4(network_ip)
                    if u32::from(network_ip) as u128 & network.mask == address as u128 & network.mask)
        })
    }

    pub fn allows_ipv6(&self, ip: Ipv6Addr) -> bool {
        if self.residential_only() {
            return false;
        }
        let address = u128::from(ip);
        self.direct_ips.iter().any(|network| {
            matches!(network.address, IpAddr::V6(network_ip)
                if u128::from(network_ip) & network.mask == address & network.mask)
        })
    }

    pub fn allows_domain(&self, name: &str) -> bool {
        if self.residential_only() {
            return false;
        }
        let Some(name) = dns_name(name) else {
            return false;
        };
        self.direct_domains
            .iter()
            .any(|domain| name.eq_ignore_ascii_case(domain))
            || self.direct_suffixes.iter().any(|suffix| {
                name.eq_ignore_ascii_case(suffix)
                    || (name.len() > suffix.len()
                        && name.as_bytes()[name.len() - suffix.len() - 1] == b'.'
                        && name[name.len() - suffix.len()..].eq_ignore_ascii_case(suffix))
            })
    }

    pub(crate) fn has_domain_allowlist(&self) -> bool {
        !self.residential_only()
            && (!self.direct_domains.is_empty() || !self.direct_suffixes.is_empty())
    }

    /// Ingress must reject these before either a direct or a chained client connection.
    /// Only the DNS owner is permitted to pass dns_upstream directly to chain().
    pub fn is_reserved_endpoint(&self, dest: SocketAddrV4) -> bool {
        dest == self.first_hop
            || self.is_residential_server(dest)
            || dest == self.dns_upstream
            || !valid_endpoint(dest, cfg!(test))
    }

    /// HTTPS RFC8484 POST /dns-query; the explicit port does not select DoT.
    pub fn dns_upstream(&self) -> SocketAddrV4 {
        self.dns_upstream
    }

    pub fn dns_tls_name(&self) -> &str {
        &self.dns_tls_name
    }

    pub fn health_domain(&self) -> &str {
        &self.health_domain
    }

    /// Whether the policy asks for fake-ip answers.
    pub(crate) fn fake_ip(&self) -> bool {
        self.fake_ip
    }

    /// Direct DoH settings for whitelisted names. The DNS resolver falls back
    /// to the residential chain when this optional path is unavailable.
    pub fn direct_dns(&self) -> Option<(SocketAddrV4, &str)> {
        if self.residential_only() {
            return None;
        }
        self.direct_dns
            .as_ref()
            .map(|(upstream, name)| (*upstream, name.as_str()))
    }
}

pub(crate) struct Validated {
    first_hop: SocketAddrV4,
    credential: String,
    dns_upstream: SocketAddrV4,
    dns_tls_name: String,
    direct_ips: Vec<Network>,
    direct_domains: Vec<String>,
    direct_suffixes: Vec<String>,
    health_domain: String,
    allow_loopback_residential: bool,
    limits: Limits,
    direct_dns: Option<(SocketAddrV4, String)>,
    fake_ip: bool,
}

impl Validated {
    pub(crate) fn new(config: Config) -> Result<Self, String> {
        let first_hop: SocketAddrV4 = config
            .first_hop
            .parse()
            .map_err(|_| "first_hop must be a literal loopback IPv4:port")?;
        if !first_hop.ip().is_loopback() || first_hop.port() == 0 {
            return Err("first_hop must be a literal loopback IPv4:port".into());
        }
        let dns_upstream: SocketAddrV4 = config
            .dns_upstream
            .parse()
            .map_err(|_| "dns_upstream must be a literal unicast IPv4:port")?;
        if !valid_endpoint(dns_upstream, true) {
            return Err("dns_upstream must be a literal unicast IPv4:port".into());
        }
        let direct_ips = config
            .direct_ips
            .iter()
            .map(|entry| network(entry).map_err(|e| format!("direct_ips: {e}: {entry:?}")))
            .collect::<Result<_, _>>()?;
        if !MAX_TCP_RANGE.contains(&config.max_tcp_connections) {
            return Err("max_tcp_connections must be between 16 and 1024".into());
        }
        if !TCP_IDLE_RANGE.contains(&config.tcp_idle_timeout_seconds) {
            return Err("tcp_idle_timeout_seconds must be between 30 and 86400".into());
        }
        if !HALF_CLOSE_RANGE.contains(&config.tcp_half_close_timeout_seconds) {
            return Err("tcp_half_close_timeout_seconds must be between 5 and 3600".into());
        }
        let direct_dns = match &config.direct_dns_upstream {
            None => None,
            Some(upstream) => {
                let upstream: SocketAddrV4 = upstream.parse().map_err(
                    |_| "direct_dns_upstream must be a literal public IPv4:port or null",
                )?;
                if !valid_endpoint(upstream, false) || upstream == first_hop {
                    return Err(
                        "direct_dns_upstream must be a literal public IPv4:port or null".into(),
                    );
                }
                let name = normalize_domain(config.direct_dns_tls_name.clone())
                    .map_err(|e| format!("direct_dns_tls_name: {e}"))?;
                Some((upstream, name))
            }
        };
        let limits = Limits {
            max_tcp: config.max_tcp_connections as usize,
            tcp_idle: Duration::from_secs(config.tcp_idle_timeout_seconds),
            half_close: Duration::from_secs(config.tcp_half_close_timeout_seconds),
        };
        Ok(Self {
            first_hop,
            credential: config.credential,
            dns_upstream,
            dns_tls_name: normalize_domain(config.dns_tls_name)
                .map_err(|e| format!("dns_tls_name: {e}"))?,
            direct_ips,
            direct_domains: config
                .direct_domains
                .into_iter()
                .map(normalize_domain)
                .collect::<Result<_, String>>()
                .map_err(|e| format!("direct_domains: {e}"))?,
            direct_suffixes: config
                .direct_suffixes
                .into_iter()
                .map(normalize_domain)
                .collect::<Result<_, String>>()
                .map_err(|e| format!("direct_suffixes: {e}"))?,
            health_domain: normalize_domain(config.health_domain)
                .map_err(|e| format!("health_domain: {e}"))?,
            allow_loopback_residential: config.allow_loopback_residential,
            limits,
            direct_dns,
            fake_ip: config.fake_ip,
        })
    }
}

fn valid_endpoint(endpoint: SocketAddrV4, allow_loopback: bool) -> bool {
    let ip = endpoint.ip();
    endpoint.port() != 0
        && !ip.is_unspecified()
        && !ip.is_multicast()
        && !ip.is_broadcast()
        && !ip.is_link_local()
        && (allow_loopback || !ip.is_loopback())
        && ip.octets()[0] != 0
        && ip.octets()[0] < 240
}

/// A host name a chain may carry: 1-253 bytes of dot-separated labels of
/// letters, digits, hyphens and underscores, with at least one dot.
pub(crate) fn valid_chain_name(name: &str) -> bool {
    (1..=253).contains(&name.len())
        && name.contains('.')
        && name.split('.').all(|label| {
            (1..=63).contains(&label.len())
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        })
}

fn valid_ipv6_endpoint(endpoint: SocketAddrV6) -> bool {
    let ip = endpoint.ip();
    endpoint.port() != 0
        && !ip.is_unspecified()
        && !ip.is_loopback()
        && !ip.is_multicast()
        && ip.to_ipv4_mapped().is_none()
        && !ip.is_unicast_link_local()
}

fn network(entry: &str) -> Result<Network, String> {
    let (ip, prefix) = match entry.split_once('/') {
        Some((ip, prefix)) => (
            ip,
            prefix
                .parse::<u8>()
                .map_err(|_| "invalid direct IP CIDR prefix")?,
        ),
        None => (entry, if entry.contains(':') { 128 } else { 32 }),
    };
    let address = ip
        .parse::<IpAddr>()
        .map_err(|_| "direct_ips accepts only literal IP addresses or CIDR")?;
    let width = match address {
        IpAddr::V4(_) => 32,
        IpAddr::V6(_) => 128,
    };
    if prefix > width {
        return Err("invalid direct IP CIDR prefix".into());
    }
    let mask = match address {
        IpAddr::V4(_) => {
            if prefix == 0 {
                0
            } else {
                u128::from(u32::MAX << u32::from(32 - prefix))
            }
        }
        IpAddr::V6(_) => {
            if prefix == 0 {
                0
            } else {
                u128::MAX << u32::from(128 - prefix)
            }
        }
    };
    let value = match address {
        IpAddr::V4(ip) => u32::from(ip) as u128,
        IpAddr::V6(ip) => u128::from(ip),
    };
    if value & mask != value {
        return Err("direct IP CIDR must use its network address".into());
    }
    Ok(Network { address, mask })
}

fn dns_name(name: &str) -> Option<&str> {
    let name = name.strip_suffix('.').unwrap_or(name);
    if name.is_empty() || name.len() > 253 || !name.is_ascii() || name.parse::<Ipv4Addr>().is_ok() {
        return None;
    }
    name.split('.')
        .all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && label.as_bytes()[0].is_ascii_alphanumeric()
                && label.as_bytes()[label.len() - 1].is_ascii_alphanumeric()
                && label
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        })
        .then_some(name)
}

fn normalize_domain(mut name: String) -> Result<String, String> {
    // Policy holds no secrets, so the rejected value may show.
    let Some(length) = dns_name(&name).map(str::len) else {
        return Err(format!(
            "policy domain must be an ASCII DNS hostname: {name:?}"
        ));
    };
    name.truncate(length);
    name.make_ascii_lowercase();
    Ok(name)
}

/// A buffer that held credentials; cleared when dropped.
struct WipedBytes(Vec<u8>);

impl Drop for WipedBytes {
    fn drop(&mut self) {
        credential::wipe(&mut self.0);
    }
}

struct AuthPacket([u8; 513]);

impl Drop for AuthPacket {
    fn drop(&mut self) {
        credential::wipe(&mut self.0);
    }
}

fn remaining(deadline: Instant) -> Result<Duration, String> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|value| !value.is_zero())
        .ok_or_else(|| "SOCKS5 chain setup deadline exceeded".into())
}

fn send(stream: &mut TcpStream, mut bytes: &[u8], deadline: Instant) -> Result<(), String> {
    while !bytes.is_empty() {
        stream
            .set_write_timeout(Some(remaining(deadline)?))
            .map_err(|_| "cannot configure chain deadline")?;
        match stream.write(bytes) {
            Ok(0) => return Err("SOCKS5 chain write closed".into()),
            Ok(count) => bytes = &bytes[count..],
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return Err("SOCKS5 chain write failed or timed out".into()),
        }
    }
    Ok(())
}

fn receive(stream: &mut TcpStream, mut bytes: &mut [u8], deadline: Instant) -> Result<(), String> {
    while !bytes.is_empty() {
        stream
            .set_read_timeout(Some(remaining(deadline)?))
            .map_err(|_| "cannot configure chain deadline")?;
        match stream.read(bytes) {
            Ok(0) => return Err("SOCKS5 chain reply closed".into()),
            Ok(count) => bytes = &mut bytes[count..],
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return Err("SOCKS5 chain read failed or timed out".into()),
        }
    }
    Ok(())
}

fn expect(
    stream: &mut TcpStream,
    expected: &[u8; 2],
    deadline: Instant,
    error: &str,
) -> Result<(), String> {
    let mut reply = [0; 2];
    receive(stream, &mut reply, deadline)?;
    if &reply != expected {
        return Err(error.into());
    }
    Ok(())
}

fn negotiate_no_auth(stream: &mut TcpStream, deadline: Instant) -> Result<(), String> {
    send(stream, &[5, 1, 0], deadline)?;
    expect(
        stream,
        &[5, 0],
        deadline,
        "SOCKS5 UDP no-auth method rejected",
    )
}

/// Where the residential server's UDP relay is, from its UDP ASSOCIATE reply.
/// An unspecified address means the server itself; one given by name is then
/// named to the first hop's relay as well, as it was for the TCP connection.
fn residential_relay(server: &Endpoint, bound: SocketAddrV4) -> UdpTarget {
    let address = match server {
        _ if !bound.ip().is_unspecified() => bound,
        Endpoint::Address(server) => SocketAddrV4::new(*server.ip(), bound.port()),
        Endpoint::Name(name, _) => return UdpTarget::named(name, bound.port()),
    };
    UdpTarget::Address(SocketAddr::V4(address))
}

/// Windows sends UDP only to the proxy it actually connected to. A wildcard
/// BND.ADDR uses that peer, including when a hostname has multiple answers.
/// A different IP would let the proxy redirect the local socket to a target.
fn local_udp_relay(
    control: &mut TcpStream,
    deadline: Instant,
    label: &str,
) -> Result<SocketAddrV4, String> {
    let bound = udp_associate(control, deadline, label)?;
    let SocketAddr::V4(peer) = control
        .peer_addr()
        .map_err(|_| "cannot identify UDP control peer")?
    else {
        return Err("unsupported UDP control peer".into());
    };
    if !bound.ip().is_unspecified() && bound.ip() != peer.ip() {
        return Err(format!(
            "{label} SOCKS5 UDP relay differs from control peer"
        ));
    }
    Ok(SocketAddrV4::new(*peer.ip(), bound.port()))
}

/// The relay address a UDP ASSOCIATE reply names, which may be unspecified.
fn udp_associate(
    stream: &mut TcpStream,
    deadline: Instant,
    label: &str,
) -> Result<SocketAddrV4, String> {
    send(stream, &[5, 3, 0, 1, 0, 0, 0, 0, 0, 0], deadline)?;
    let mut header = [0; 4];
    receive(stream, &mut header, deadline)?;
    if header[0] != 5 || header[2] != 0 {
        return Err(format!(
            "{label} SOCKS5 UDP ASSOCIATE returned a malformed response"
        ));
    }
    if header[1] != 0 {
        return Err(format!(
            "{label} SOCKS5 UDP ASSOCIATE rejected with reply code 0x{:02x}",
            header[1]
        ));
    }
    let (address, port) = match header[3] {
        1 => {
            let mut bound = [0; 6];
            receive(stream, &mut bound, deadline)?;
            (
                Ipv4Addr::new(bound[0], bound[1], bound[2], bound[3]),
                u16::from_be_bytes([bound[4], bound[5]]),
            )
        }
        4 => return Err("SOCKS5 UDP relay returned IPv6 address".into()),
        3 => {
            let mut length = [0];
            receive(stream, &mut length, deadline)?;
            if length[0] == 0 {
                return Err("SOCKS5 UDP relay returned empty hostname".into());
            }
            let mut host = vec![0; usize::from(length[0]) + 2];
            receive(stream, &mut host, deadline)?;
            let address = std::str::from_utf8(&host[..host.len() - 2])
                .ok()
                .and_then(|value| value.parse::<Ipv4Addr>().ok())
                .ok_or("SOCKS5 UDP relay returned non-literal hostname")?;
            (
                address,
                u16::from_be_bytes([host[host.len() - 2], host[host.len() - 1]]),
            )
        }
        _ => return Err("SOCKS5 UDP relay returned unsupported address type".into()),
    };
    if port == 0 {
        return Err("SOCKS5 UDP relay returned zero port".into());
    }
    Ok(SocketAddrV4::new(address, port))
}

/// The first hop's CONNECT to the residential server. A server given by name
/// goes out as that name (address type 3), so the first hop resolves it.
fn connect_residential(
    stream: &mut TcpStream,
    server: &Endpoint,
    deadline: Instant,
) -> Result<(), String> {
    let target = match server {
        Endpoint::Address(address) => ChainTarget::Address(SocketAddr::V4(*address)),
        Endpoint::Name(name, port) => ChainTarget::Name(name.clone(), *port),
    };
    send(stream, &dialer::target_request(&target)?, deadline)?;
    connect_reply(stream, deadline)
}

fn connect(stream: &mut TcpStream, dest: SocketAddrV4, deadline: Instant) -> Result<(), String> {
    connect_addr(stream, SocketAddr::V4(dest), deadline)
}

fn connect_addr(stream: &mut TcpStream, dest: SocketAddr, deadline: Instant) -> Result<(), String> {
    send(stream, &connect_request(dest), deadline)?;
    connect_reply(stream, deadline)
}

fn connect_request(dest: SocketAddr) -> Vec<u8> {
    let mut request = Vec::with_capacity(22);
    request.extend_from_slice(&[5, 1, 0]);
    match dest {
        SocketAddr::V4(dest) => {
            request.push(1);
            request.extend_from_slice(&dest.ip().octets());
            request.extend_from_slice(&dest.port().to_be_bytes());
        }
        SocketAddr::V6(dest) => {
            request.push(4);
            request.extend_from_slice(&dest.ip().octets());
            request.extend_from_slice(&dest.port().to_be_bytes());
        }
    }
    request
}

fn connect_reply(stream: &mut TcpStream, deadline: Instant) -> Result<(), String> {
    let mut header = [0; 4];
    receive(stream, &mut header, deadline)?;
    if header[0] != 5 || header[1] != 0 || header[2] != 0 {
        return Err("SOCKS5 CONNECT rejected or malformed".into());
    }
    let length = match header[3] {
        1 => 6,
        4 => 18,
        3 => {
            let mut length = [0];
            receive(stream, &mut length, deadline)?;
            if length[0] == 0 {
                return Err("SOCKS5 CONNECT returned an invalid bound address".into());
            }
            length[0] as usize + 2
        }
        _ => return Err("SOCKS5 CONNECT returned an unsupported address type".into()),
    };
    let mut bound = [0; 257];
    receive(stream, &mut bound[..length], deadline)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Shutdown, TcpListener, UdpSocket};
    use std::thread;

    fn endpoint(listener: &TcpListener) -> SocketAddrV4 {
        match listener.local_addr().unwrap() {
            SocketAddr::V4(address) => address,
            _ => unreachable!(),
        }
    }

    fn config(first_hop: SocketAddrV4) -> Config {
        Config {
            first_hop: first_hop.to_string(),
            credential: "fixture".into(),
            dns_upstream: "8.8.8.8:443".into(),
            dns_tls_name: "dns.google".into(),
            direct_ips: vec!["192.0.2.4".into(), "198.51.100.0/24".into()],
            direct_domains: vec!["Exact.Example".into()],
            direct_suffixes: vec!["suffix.example".into()],
            allow_loopback_residential: true,
            health_domain: default_health_domain(),
            max_tcp_connections: default_max_tcp(),
            tcp_idle_timeout_seconds: default_tcp_idle(),
            tcp_half_close_timeout_seconds: default_half_close(),
            direct_dns_upstream: default_direct_dns_upstream(),
            direct_dns_tls_name: default_direct_dns_tls_name(),
            fake_ip: default_fake_ip(),
            _legacy_tunnel_pool_max: None,
            _legacy_tunnel_pool_demand: None,
        }
    }

    #[test]
    fn earlier_pool_settings_still_load_but_are_neither_used_nor_written() {
        let first_hop = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 7892);
        let mut profile = serde_json::to_value(config(first_hop)).unwrap();
        profile["tunnel_pool_max"] = 4.into();
        profile["tunnel_pool_demand_seconds"] = 30.into();
        let config: Config = serde_json::from_value(profile).unwrap();
        assert!(Validated::new(config.clone()).is_ok());
        let written = serde_json::to_value(&config).unwrap();
        assert!(written.get("tunnel_pool_max").is_none());
        assert!(written.get("tunnel_pool_demand_seconds").is_none());
    }

    #[test]
    fn whitelisted_names_resolve_through_a_direct_doh_upstream_by_default() {
        let first_hop = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 7892);
        let defaults = config(first_hop);
        let written = serde_json::to_value(&defaults).unwrap();
        // Defaults stay unwritten, so older builds still read the profile.
        assert!(written.get("direct_dns_upstream").is_none());
        assert!(written.get("direct_dns_tls_name").is_none());
        let validated = Validated::new(defaults.clone()).unwrap();
        assert_eq!(
            validated.direct_dns,
            Some((
                SocketAddrV4::new(Ipv4Addr::new(223, 5, 5, 5), 443),
                "dns.alidns.com".into()
            ))
        );
        // `null` turns it off; an explicit value is kept and normalized.
        let mut off: serde_json::Value = written.clone();
        off["direct_dns_upstream"] = serde_json::Value::Null;
        let off: Config = serde_json::from_value(off).unwrap();
        assert_eq!(
            serde_json::to_value(&off).unwrap()["direct_dns_upstream"],
            serde_json::Value::Null
        );
        assert_eq!(Validated::new(off).unwrap().direct_dns, None);
        let mut custom = defaults.clone();
        custom.direct_dns_upstream = Some("119.29.29.29:443".into());
        custom.direct_dns_tls_name = "DoH.Pub".into();
        assert_eq!(
            Validated::new(custom).unwrap().direct_dns,
            Some((
                SocketAddrV4::new(Ipv4Addr::new(119, 29, 29, 29), 443),
                "doh.pub".into()
            ))
        );
        for bad in [
            "127.0.0.1:443",
            "0.0.0.0:443",
            "223.5.5.5:0",
            "dns.alidns.com:443",
            "224.0.0.1:443",
        ] {
            let mut invalid = defaults.clone();
            invalid.direct_dns_upstream = Some(bad.into());
            assert!(Validated::new(invalid).is_err(), "{bad}");
        }
    }

    #[test]
    fn forwarding_limits_default_stay_unwritten_and_reject_out_of_range_values() {
        let first_hop = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 7892);
        let defaults = config(first_hop);
        let written = serde_json::to_value(&defaults).unwrap();
        for key in [
            "max_tcp_connections",
            "tcp_idle_timeout_seconds",
            "tcp_half_close_timeout_seconds",
        ] {
            assert!(written.get(key).is_none(), "{key}");
        }
        assert_eq!(
            Validated::new(defaults.clone()).unwrap().limits,
            Limits::default()
        );
        let mut custom = defaults.clone();
        custom.max_tcp_connections = 512;
        custom.tcp_idle_timeout_seconds = 3600;
        custom.tcp_half_close_timeout_seconds = 30;
        let written = serde_json::to_value(&custom).unwrap();
        assert_eq!(written["max_tcp_connections"], 512);
        let limits = Validated::new(custom).unwrap().limits;
        assert_eq!(limits.max_tcp, 512);
        assert_eq!(limits.tcp_idle, Duration::from_secs(3600));
        assert_eq!(limits.half_close, Duration::from_secs(30));
        for (max_tcp, idle, half_close) in [
            (15, 1800, 60),
            (1025, 1800, 60),
            (256, 29, 60),
            (256, 1800, 4),
        ] {
            let mut invalid = defaults.clone();
            invalid.max_tcp_connections = max_tcp;
            invalid.tcp_idle_timeout_seconds = idle;
            invalid.tcp_half_close_timeout_seconds = half_close;
            assert!(Validated::new(invalid).is_err());
        }
    }

    fn policy(first_hop: SocketAddrV4, residential: SocketAddrV4) -> Policy {
        Policy::assemble(
            Validated::new(config(first_hop)).unwrap(),
            credential::fixture(residential),
        )
        .unwrap()
    }

    #[test]
    fn docker_restriction_removes_all_direct_exceptions_for_just_one_runtime() {
        let make = || {
            policy(
                "127.0.0.1:7892".parse().unwrap(),
                "127.0.0.1:9000".parse().unwrap(),
            )
        };
        let vm = make();
        let other = make();
        let exit = Ipv4Addr::new(192, 0, 2, 33);
        vm.restrict_vm_to_residential(exit).unwrap();
        assert!(vm.restrict_vm_to_residential(Ipv4Addr::LOCALHOST).is_err());
        assert_eq!(vm.vm_residential_exit(), Some(exit));
        for (p, allowed) in [(&vm, false), (&other, true)] {
            assert_eq!(p.allows_ip("198.51.100.1".parse().unwrap()), allowed);
            assert_eq!(p.allows_domain("exact.example"), allowed);
            assert_eq!(p.allows_domain("sub.suffix.example"), allowed);
            assert_eq!(p.has_domain_allowlist(), allowed);
            assert_eq!(p.direct_dns().is_some(), allowed);
        }
    }

    #[test]
    fn a_successful_direct_residential_probe_selects_the_direct_runtime_path() {
        let first = TcpListener::bind("127.0.0.1:0").unwrap();
        let first_endpoint = endpoint(&first);
        drop(first);
        let residential = crate::loopback::Server::start(|mut stream| {
            assert_eq!(read::<3>(&mut stream), [5, 1, 2]);
            stream.write_all(&[5, 2]).unwrap();
            read_credentials(&mut stream);
            stream.write_all(&[1, 0]).unwrap();
            request(&mut stream, "8.8.8.8:443".parse().unwrap());
            success(&mut stream);
        });
        let policy = policy(first_endpoint, residential.address());
        assert!(policy.prefer_direct_residential());
        assert_eq!(policy.public_summary()["residential_path"], "direct");
        drop(residential);
    }

    #[test]
    fn the_running_summary_names_the_residential_endpoint_but_not_the_login() {
        let summary = policy(
            "127.0.0.1:18080".parse().unwrap(),
            "198.51.100.9:1080".parse().unwrap(),
        )
        .public_summary();
        assert_eq!(summary["residential"], "198.51.100.9:1080");
        let text = summary.to_string();
        assert!(!text.contains("fixture-user") && !text.contains("fixture-password"));
    }

    #[test]
    fn an_http_residential_refuses_udp_without_dialing_anything() {
        let first = TcpListener::bind("127.0.0.1:0").unwrap();
        let policy = Policy::assemble(
            Validated::new(config(endpoint(&first))).unwrap(),
            credential::http_fixture("198.51.100.9:8080".parse().unwrap()),
        )
        .unwrap();
        let error = policy
            .chain_udp(SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 1), 443))
            .err()
            .unwrap();
        assert_eq!(error, RESIDENTIAL_HTTP_NO_UDP);
        first.set_nonblocking(true).unwrap();
        assert!(first.accept().is_err(), "nothing may reach the first hop");
        assert_eq!(policy.public_summary()["residential_protocol"], "http");
    }

    #[test]
    fn direct_ip_policy_accepts_ipv6_cidrs_without_changing_ipv4_matching() {
        let first = "127.0.0.1:18080".parse().unwrap();
        let residential = "198.51.100.9:1080".parse().unwrap();
        let mut config = config(first);
        config.direct_ips.push("2001:db8:1234::/48".into());
        let policy = Policy::assemble(
            Validated::new(config).unwrap(),
            credential::fixture(residential),
        )
        .unwrap();
        assert!(policy.allows_ipv6("2001:db8:1234::99".parse().unwrap()));
        assert!(!policy.allows_ipv6("2001:db8:5678::99".parse().unwrap()));
        assert!(policy.allows_ip("192.0.2.4".parse().unwrap()));
    }

    #[test]
    fn nested_udp_envelope_round_trips_and_rejects_wrong_source() {
        let target: SocketAddrV4 = "203.0.113.9:443".parse().unwrap();
        let relay: SocketAddrV4 = "198.51.100.7:53000".parse().unwrap();
        let payload = b"udp-payload";
        let inner = UdpChain::packet(target, payload);
        let outer = UdpChain::packet(relay, &inner);
        let expected = UdpTarget::Address(SocketAddr::V4(target));
        let relay = UdpTarget::Address(SocketAddr::V4(relay));
        assert_eq!(
            UdpChain::parse_packet(&outer, &relay, &expected).unwrap(),
            payload
        );
        let wrong = UdpTarget::Address("198.51.100.8:53000".parse().unwrap());
        assert!(UdpChain::parse_packet(&outer, &wrong, &expected).is_err());
    }

    #[test]
    fn named_udp_target_pins_the_first_reply_source_on_its_port() {
        let relay: SocketAddrV4 = "198.51.100.7:53000".parse().unwrap();
        let from = UdpTarget::Address(SocketAddr::V4(relay));
        let target = UdpTarget::named("media.example.com", 443);
        let reply = |source: &str| {
            let source: SocketAddrV4 = source.parse().unwrap();
            UdpChain::packet(relay, &UdpChain::packet(source, b"reply"))
        };
        // Another port never pins.
        assert!(UdpChain::parse_packet(&reply("203.0.113.9:444"), &from, &target).is_err());
        assert_eq!(
            UdpChain::parse_packet(&reply("203.0.113.9:443"), &from, &target).unwrap(),
            b"reply"
        );
        assert!(UdpChain::parse_packet(&reply("203.0.113.10:443"), &from, &target).is_err());
        assert!(UdpChain::parse_packet(&reply("203.0.113.9:443"), &from, &target).is_ok());
        // A proxy that echoes the name is accepted on the name and port.
        let echoed = UdpChain::named_packet("Media.Example.com", 443, b"named");
        let outer = UdpChain::packet(relay, &echoed);
        assert_eq!(
            UdpChain::parse_packet(&outer, &from, &target).unwrap(),
            b"named"
        );
        let other = UdpChain::packet(relay, &UdpChain::named_packet("other.example", 443, b"x"));
        assert!(UdpChain::parse_packet(&other, &from, &target).is_err());
    }

    #[test]
    fn a_residential_server_given_by_name_relays_udp_by_that_name() {
        let server = Endpoint::Name("gate.example".into(), 1080);
        // An unspecified relay address means the server: the first hop gets
        // its name, and the address it picked is pinned by the first reply.
        let relay = residential_relay(&server, "0.0.0.0:53000".parse().unwrap());
        let target = UdpTarget::Address("203.0.113.9:443".parse().unwrap());
        let inner = target.wrap(b"query");
        assert_eq!(
            relay.wrap(&inner),
            [
                &[0, 0, 0, 3, 12][..],
                b"gate.example",
                &53000u16.to_be_bytes(),
                &inner
            ]
            .concat()
        );
        let reply = |from: &str| UdpChain::packet(from.parse::<SocketAddr>().unwrap(), &inner);
        let first = reply("198.51.100.7:53000");
        assert_eq!(
            UdpChain::parse_packet(&first, &relay, &target).unwrap(),
            b"query"
        );
        let other = reply("198.51.100.8:53000");
        assert!(UdpChain::parse_packet(&other, &relay, &target).is_err());
        // A relay that names its own address is used as it is.
        let relay = residential_relay(&server, "198.51.100.7:53000".parse().unwrap());
        assert_eq!(relay.wrap(&inner), first);
        // A literal server keeps standing in with its own address.
        let server = Endpoint::Address("198.51.100.7:1080".parse().unwrap());
        let relay = residential_relay(&server, "0.0.0.0:53000".parse().unwrap());
        assert_eq!(relay.wrap(&inner), first);
    }

    #[test]
    fn named_udp_packet_carries_the_name_and_port() {
        assert_eq!(
            UdpChain::named_packet("a.example", 53, b"q"),
            [&[0, 0, 0, 3, 9][..], b"a.example", &[0, 53], b"q"].concat()
        );
    }

    #[test]
    fn nested_udp_envelope_preserves_an_ipv6_inner_destination() {
        let relay: SocketAddrV4 = "198.51.100.7:53000".parse().unwrap();
        let target: SocketAddrV6 = "[2001:db8:1234::9]:443".parse().unwrap();
        let payload = b"ipv6-udp-payload";
        let inner = UdpChain::packet(SocketAddr::V6(target), payload);
        let outer = UdpChain::packet(SocketAddr::V4(relay), &inner);
        assert_eq!(
            UdpChain::parse_packet(
                &outer,
                &UdpTarget::Address(SocketAddr::V4(relay)),
                &UdpTarget::Address(SocketAddr::V6(target))
            )
            .unwrap(),
            payload
        );
    }

    fn expect_residential_udp(stream: &mut TcpStream) {
        assert_eq!(read::<3>(stream), [5, 1, 2]);
        stream.write_all(&[5, 2]).unwrap();
        read_credentials(stream);
        stream.write_all(&[1, 0]).unwrap();
        assert_eq!(read::<10>(stream), [5, 3, 0, 1, 0, 0, 0, 0, 0, 0]);
    }

    #[test]
    fn vm_udp_probe_reopens_a_closed_control_without_sending_application_data() {
        let first = TcpListener::bind("127.0.0.1:0").unwrap();
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let policy = policy(endpoint(&first), endpoint(&server));
        policy.dialer.use_direct();
        let relay = UdpSocket::bind("127.0.0.1:0").unwrap();
        let [hi, lo] = relay.local_addr().unwrap().port().to_be_bytes();
        let worker = thread::spawn(move || {
            let mut one = accept(&server);
            expect_residential_udp(&mut one);
            one.shutdown(Shutdown::Write).unwrap();
            drop(one);
            let mut two = accept(&server);
            expect_residential_udp(&mut two);
            two.write_all(&[5, 0, 0, 1, 0, 0, 0, 0, hi, lo]).unwrap();
        });
        let mut attempts = vec![];
        assert!(policy.probe_vm_udp("198.51.100.1:443".parse().unwrap(), &mut attempts));
        worker.join().unwrap();
        let log = serde_json::to_value(&attempts).unwrap();
        assert_eq!(attempts.len(), 2);
        assert_eq!(log[0]["stage"], "residential_associate");
        assert_eq!(log[0]["outcome"], "closed");
        assert_eq!(log[1]["outcome"], "ok");
        assert!(!log.to_string().contains("fixture"));
        first.set_nonblocking(true).unwrap();
        assert_eq!(
            first.accept().unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        relay.set_nonblocking(true).unwrap();
        assert_eq!(
            relay.recv_from(&mut [0; 1]).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
    }

    #[test]
    fn vm_udp_flow_retries_one_early_eof_and_sends_the_payload_only_once() {
        let first = TcpListener::bind("127.0.0.1:0").unwrap();
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut policy = policy(endpoint(&first), endpoint(&server));
        policy.dialer.use_direct();
        policy.enable_vm_udp_recovery();
        let relay = UdpSocket::bind("127.0.0.1:0").unwrap();
        let [hi, lo] = relay.local_addr().unwrap().port().to_be_bytes();
        let worker = thread::spawn(move || {
            let mut one = accept(&server);
            assert_eq!(read::<3>(&mut one), [5, 1, 2]);
            one.shutdown(Shutdown::Write).unwrap();
            drop(one);
            let mut two = accept(&server);
            expect_residential_udp(&mut two);
            two.write_all(&[5, 0, 0, 1, 0, 0, 0, 0, hi, lo]).unwrap();
            let _ = two.read_to_end(&mut Vec::new());
        });
        let target: SocketAddrV4 = "203.0.113.9:443".parse().unwrap();
        let chain = policy.chain_udp(target).unwrap();
        let stats = policy.vm_udp_recovery().unwrap();
        assert_eq!(stats["retried"], 1);
        assert_eq!(stats["recovered"], 1);
        assert_eq!(stats["last_retry"]["stage"], "residential_method");
        relay.set_nonblocking(true).unwrap();
        let mut buf = [0; 64];
        assert_eq!(
            relay.recv(&mut buf).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        chain.send(b"once").unwrap();
        relay.set_nonblocking(false).unwrap();
        relay
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let n = relay.recv(&mut buf).unwrap();
        assert_eq!(&buf[..n], UdpChain::packet(target, b"once"));
        drop(chain);
        worker.join().unwrap();
        relay.set_nonblocking(true).unwrap();
        assert_eq!(
            relay.recv(&mut buf).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
    }

    #[test]
    fn vm_udp_named_flow_stops_after_two_closures_and_does_not_retry_explicit_rejection() {
        let first = TcpListener::bind("127.0.0.1:0").unwrap();
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut policy = policy(endpoint(&first), endpoint(&server));
        policy.dialer.use_direct();
        policy.enable_vm_udp_recovery();
        let worker = thread::spawn(move || {
            for _ in 0..2 {
                let mut stream = accept(&server);
                expect_residential_udp(&mut stream);
                stream.shutdown(Shutdown::Write).unwrap();
            }
            let mut third = accept(&server);
            expect_residential_udp(&mut third);
            third.write_all(&[5, 7, 0, 1]).unwrap();
        });
        assert_eq!(
            policy.chain_udp_name("example.org", 443).err().as_deref(),
            Some("SOCKS5 chain reply closed")
        );
        assert!(
            policy
                .chain_udp_name("example.org", 443)
                .err()
                .unwrap()
                .ends_with("0x07")
        );
        worker.join().unwrap();
        let stats = policy.vm_udp_recovery().unwrap();
        assert_eq!(stats["retried"], 1);
        assert_eq!(stats["recovered"], 0);
    }

    #[test]
    fn vm_udp_probe_has_a_shared_deadline_and_suppresses_unbounded_retries() {
        let first = TcpListener::bind("127.0.0.1:0").unwrap();
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let policy = policy(endpoint(&first), endpoint(&server));
        policy.dialer.use_direct();
        // The TCP handshake completes, but the server never replies to the greeting.
        let mut attempts = vec![];
        let start = Instant::now();
        assert!(!policy.probe_vm_udp_with(
            "198.51.100.1:443".parse().unwrap(),
            &mut attempts,
            Duration::from_millis(150),
            &[Duration::from_secs(1); 2]
        ));
        assert!(start.elapsed() < Duration::from_secs(2));
        assert_eq!(attempts.len(), 1);
        let log = serde_json::to_value(attempts).unwrap();
        assert_eq!(log[0]["stage"], "residential_method");
        assert_eq!(log[0]["outcome"], "timeout");
    }

    #[test]
    fn vm_udp_probe_does_not_retry_auth_refusal_unsupported_command_or_unsafe_relay() {
        for (reply, expected) in [
            (vec![1, 1], serde_json::json!("auth_rejected")),
            (
                vec![5, 7, 0, 1],
                serde_json::json!({"associate_rejected":7}),
            ),
            (
                vec![5, 0, 0, 1, 127, 0, 0, 2, 10, 10],
                serde_json::json!("invalid_relay"),
            ),
            (vec![7, 0, 0, 1], serde_json::json!("invalid_reply")),
        ] {
            let first = TcpListener::bind("127.0.0.1:0").unwrap();
            let server = TcpListener::bind("127.0.0.1:0").unwrap();
            let policy = policy(endpoint(&first), endpoint(&server));
            policy.dialer.use_direct();
            let worker = thread::spawn(move || {
                let mut stream = accept(&server);
                if reply.len() == 2 {
                    assert_eq!(read::<3>(&mut stream), [5, 1, 2]);
                    stream.write_all(&[5, 2]).unwrap();
                    read_credentials(&mut stream);
                } else {
                    expect_residential_udp(&mut stream);
                }
                stream.write_all(&reply).unwrap();
            });
            let mut attempts = vec![];
            assert!(!policy.probe_vm_udp("198.51.100.1:443".parse().unwrap(), &mut attempts));
            worker.join().unwrap();
            assert_eq!(attempts.len(), 1);
            assert_eq!(
                serde_json::to_value(attempts).unwrap()[0]["outcome"],
                expected
            );
        }
    }

    #[test]
    fn nested_udp_association_relays_a_payload_through_both_control_channels() {
        let first = TcpListener::bind("127.0.0.1:0").unwrap();
        let first_endpoint = endpoint(&first);
        let residential_endpoint = endpoint(&TcpListener::bind("127.0.0.1:0").unwrap());
        let first_relay = UdpSocket::bind("127.0.0.1:0").unwrap();
        let first_relay_endpoint = match first_relay.local_addr().unwrap() {
            SocketAddr::V4(address) => address,
            _ => unreachable!(),
        };
        let residential_relay = UdpSocket::bind("127.0.0.1:0").unwrap();
        let residential_relay_endpoint = match residential_relay.local_addr().unwrap() {
            SocketAddr::V4(address) => address,
            _ => unreachable!(),
        };
        let target: SocketAddrV4 = "203.0.113.9:443".parse().unwrap();
        let policy = policy(first_endpoint, residential_endpoint);

        let control = thread::spawn(move || {
            let mut first_control = accept(&first);
            assert_eq!(read::<3>(&mut first_control), [5, 1, 0]);
            first_control.write_all(&[5, 0]).unwrap();
            assert_eq!(read::<10>(&mut first_control)[..4], [5, 3, 0, 1]);
            first_control
                .write_all(&[
                    5,
                    0,
                    0,
                    1,
                    first_relay_endpoint.ip().octets()[0],
                    first_relay_endpoint.ip().octets()[1],
                    first_relay_endpoint.ip().octets()[2],
                    first_relay_endpoint.ip().octets()[3],
                    first_relay_endpoint.port().to_be_bytes()[0],
                    first_relay_endpoint.port().to_be_bytes()[1],
                ])
                .unwrap();

            let mut residential_control = accept(&first);
            assert_eq!(read::<3>(&mut residential_control), [5, 1, 0]);
            residential_control.write_all(&[5, 0]).unwrap();
            assert_eq!(read::<10>(&mut residential_control)[..4], [5, 1, 0, 1]);
            success(&mut residential_control);
            expect_residential_udp(&mut residential_control);
            residential_control
                .write_all(&[
                    5,
                    0,
                    0,
                    1,
                    residential_relay_endpoint.ip().octets()[0],
                    residential_relay_endpoint.ip().octets()[1],
                    residential_relay_endpoint.ip().octets()[2],
                    residential_relay_endpoint.ip().octets()[3],
                    residential_relay_endpoint.port().to_be_bytes()[0],
                    residential_relay_endpoint.port().to_be_bytes()[1],
                ])
                .unwrap();
        });

        let relay = thread::spawn(move || {
            let mut request = [0; 65_535];
            for _ in 0..2 {
                let (size, client) = first_relay.recv_from(&mut request).unwrap();
                let payload = &request[10..size];
                let response = UdpChain::packet(
                    residential_relay_endpoint,
                    &UdpChain::packet(target, &payload[10..]),
                );
                first_relay.send_to(&response, client).unwrap();
            }
        });

        let chain = policy.chain_udp(target).unwrap();
        chain.set_nonblocking(false).unwrap();
        assert_eq!(chain.send(b"udp-payload").unwrap(), 11);
        let mut response = [0; 64];
        assert_eq!(chain.recv(&mut response).unwrap(), 11);
        assert_eq!(&response[..11], b"udp-payload");
        // A full-size buffer, as the ingress lends, gets the payload moved to
        // its front with both SOCKS5 headers gone.
        assert_eq!(chain.send(b"second").unwrap(), 6);
        let mut full = vec![0xaa; 65_535];
        assert_eq!(chain.recv(&mut full).unwrap(), 6);
        assert_eq!(&full[..6], b"second");
        drop(chain);
        relay.join().unwrap();
        control.join().unwrap();
    }

    #[test]
    fn direct_udp_association_uses_one_residential_envelope_without_the_first_hop() {
        let first = TcpListener::bind("127.0.0.1:0").unwrap();
        let first_endpoint = endpoint(&first);
        drop(first);
        let residential = TcpListener::bind("127.0.0.1:0").unwrap();
        let residential_endpoint = endpoint(&residential);
        let relay = UdpSocket::bind("127.0.0.1:0").unwrap();
        let relay_endpoint = match relay.local_addr().unwrap() {
            SocketAddr::V4(address) => address,
            _ => unreachable!(),
        };
        let target: SocketAddrV4 = "203.0.113.9:443".parse().unwrap();
        let policy = policy(first_endpoint, residential_endpoint);
        policy.dialer.use_direct();

        let control = thread::spawn(move || {
            let mut stream = accept(&residential);
            expect_residential_udp(&mut stream);
            let [hi, lo] = relay_endpoint.port().to_be_bytes();
            stream.write_all(&[5, 0, 0, 1, 0, 0, 0, 0, hi, lo]).unwrap();
            let mut rest = Vec::new();
            let _ = stream.read_to_end(&mut rest);
        });
        let relay_worker = thread::spawn(move || {
            let mut request = [0; 65_535];
            let (size, client) = relay.recv_from(&mut request).unwrap();
            assert_eq!(&request[..4], &[0, 0, 0, 1]);
            assert_eq!(
                &request[4..10],
                &[
                    target.ip().octets()[0],
                    target.ip().octets()[1],
                    target.ip().octets()[2],
                    target.ip().octets()[3],
                    target.port().to_be_bytes()[0],
                    target.port().to_be_bytes()[1],
                ]
            );
            let response = UdpChain::packet(target, &request[10..size]);
            relay.send_to(&response, client).unwrap();
        });

        let chain = policy.chain_udp(target).unwrap();
        chain.set_nonblocking(false).unwrap();
        assert_eq!(chain.send(b"direct-udp").unwrap(), 10);
        let mut response = [0; 64];
        assert_eq!(chain.recv(&mut response).unwrap(), 10);
        assert_eq!(&response[..10], b"direct-udp");
        drop(chain);
        relay_worker.join().unwrap();
        control.join().unwrap();
    }

    #[test]
    fn udp_rejection_never_sends_a_datagram_or_falls_back_to_the_destination() {
        for direct in [true, false] {
            let first = TcpListener::bind("127.0.0.1:0").unwrap();
            let residential = TcpListener::bind("127.0.0.1:0").unwrap();
            let server = endpoint(&residential);
            let policy = policy(endpoint(&first), server);
            if direct {
                policy.dialer.use_direct();
            }
            let target = UdpSocket::bind("127.0.0.1:0").unwrap();
            let relay = UdpSocket::bind("127.0.0.1:0").unwrap();
            let [hi, lo] = relay.local_addr().unwrap().port().to_be_bytes();
            let control = thread::spawn(move || {
                let _outer = if direct {
                    None
                } else {
                    let mut stream = accept(&first);
                    assert_eq!(read::<3>(&mut stream), [5, 1, 0]);
                    stream.write_all(&[5, 0]).unwrap();
                    assert_eq!(read::<10>(&mut stream), [5, 3, 0, 1, 0, 0, 0, 0, 0, 0]);
                    stream.write_all(&[5, 0, 0, 1, 0, 0, 0, 0, hi, lo]).unwrap();
                    Some(stream)
                };
                let mut stream = if direct {
                    accept(&residential)
                } else {
                    let mut stream = accept(&first);
                    assert_eq!(read::<3>(&mut stream), [5, 1, 0]);
                    stream.write_all(&[5, 0]).unwrap();
                    request(&mut stream, server);
                    success(&mut stream);
                    stream
                };
                expect_residential_udp(&mut stream);
                stream.write_all(&[5, 9, 0, 1, 0, 0, 0, 0, 0, 0]).unwrap();
            });
            let result = policy
                .chain_udp(target.local_addr().unwrap())
                .and_then(|chain| chain.send(b"probe").map_err(|e| e.to_string()));
            control.join().unwrap();
            assert_eq!(
                result.err().as_deref(),
                Some("residential SOCKS5 UDP ASSOCIATE rejected with reply code 0x09")
            );
            for socket in [target, relay] {
                socket.set_nonblocking(true).unwrap();
                assert_eq!(
                    socket.recv(&mut [0; 1]).unwrap_err().kind(),
                    io::ErrorKind::WouldBlock
                );
            }
        }
    }

    #[test]
    fn neither_udp_path_accepts_a_different_host_as_the_local_socket_peer() {
        for direct in [true, false] {
            let first = TcpListener::bind("127.0.0.1:0").unwrap();
            let residential = TcpListener::bind("127.0.0.1:0").unwrap();
            let policy = policy(endpoint(&first), endpoint(&residential));
            if direct {
                policy.dialer.use_direct();
            }
            let control = thread::spawn(move || {
                let mut stream = if direct {
                    let mut stream = accept(&residential);
                    expect_residential_udp(&mut stream);
                    stream
                } else {
                    let mut stream = accept(&first);
                    assert_eq!(read::<3>(&mut stream), [5, 1, 0]);
                    stream.write_all(&[5, 0]).unwrap();
                    assert_eq!(read::<10>(&mut stream)[..4], [5, 3, 0, 1]);
                    stream
                };
                stream
                    .write_all(&[5, 0, 0, 1, 203, 0, 113, 9, 1, 187])
                    .unwrap();
            });
            let result = policy.chain_udp("203.0.113.9:443".parse::<SocketAddrV4>().unwrap());
            control.join().unwrap();
            assert!(
                result
                    .err()
                    .unwrap()
                    .contains("UDP relay differs from control peer")
            );
        }
    }

    #[test]
    fn direct_udp_refuses_a_downgrade_without_exposing_credentials() {
        let first = TcpListener::bind("127.0.0.1:0").unwrap();
        let residential = TcpListener::bind("127.0.0.1:0").unwrap();
        let policy = policy(endpoint(&first), endpoint(&residential));
        policy.dialer.use_direct();
        let control = thread::spawn(move || {
            let mut stream = accept(&residential);
            assert_eq!(read::<3>(&mut stream), [5, 1, 2]);
            stream.write_all(&[5, 0]).unwrap();
            assert_eq!(stream.read(&mut [0; 1]).unwrap(), 0);
        });
        let result = policy.chain_udp("203.0.113.9:443".parse::<SocketAddrV4>().unwrap());
        control.join().unwrap();
        assert_eq!(
            result.err().as_deref(),
            Some("residential UDP authentication method rejected")
        );
    }

    fn accept(listener: &TcpListener) -> TcpStream {
        let (stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        stream
            .set_write_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        stream
    }

    fn read<const N: usize>(stream: &mut TcpStream) -> [u8; N] {
        let mut bytes = [0; N];
        stream.read_exact(&mut bytes).unwrap();
        bytes
    }

    fn request(stream: &mut TcpStream, destination: SocketAddrV4) {
        let bytes = read::<10>(stream);
        assert_eq!(&bytes[..4], &[5, 1, 0, 1]);
        assert_eq!(&bytes[4..8], &destination.ip().octets());
        assert_eq!(&bytes[8..], &destination.port().to_be_bytes());
    }

    fn success(stream: &mut TcpStream) {
        stream.write_all(&[5, 0, 0, 1, 127, 0, 0, 1, 0, 0]).unwrap();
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
        forward.join().unwrap();
    }

    #[test]
    fn nested_connect_authenticates_only_after_outer_tunnel_and_reaches_literal_origin() {
        let first = TcpListener::bind("127.0.0.1:0").unwrap();
        let residential = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = TcpListener::bind("127.0.0.1:0").unwrap();
        let first_endpoint = endpoint(&first);
        let residential_endpoint = endpoint(&residential);
        let origin_endpoint = endpoint(&origin);
        let policy = policy(first_endpoint, residential_endpoint);
        let outer = thread::spawn(move || {
            let mut stream = accept(&first);
            assert_eq!(read::<3>(&mut stream), [5, 1, 0]);
            stream.write_all(&[5, 0]).unwrap();
            request(&mut stream, residential_endpoint);
            let target = TcpStream::connect(residential_endpoint).unwrap();
            success(&mut stream);
            relay(stream, target);
        });
        let inner = thread::spawn(move || {
            let mut stream = accept(&residential);
            assert_eq!(read::<3>(&mut stream), [5, 1, 2]);
            stream.write_all(&[5, 2]).unwrap();
            assert_eq!(read::<2>(&mut stream), [1, 12]);
            assert_eq!(&read::<12>(&mut stream), b"fixture-user");
            assert_eq!(read::<1>(&mut stream), [16]);
            assert_eq!(&read::<16>(&mut stream), b"fixture-password");
            stream.write_all(&[1, 0]).unwrap();
            request(&mut stream, origin_endpoint);
            let target = TcpStream::connect(origin_endpoint).unwrap();
            success(&mut stream);
            relay(stream, target);
        });
        let echo = thread::spawn(move || {
            let mut stream = accept(&origin);
            assert_eq!(read::<4>(&mut stream), *b"ping");
            stream.write_all(b"pong").unwrap();
        });
        let mut stream = policy.chain(origin_endpoint).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        stream.write_all(b"ping").unwrap();
        assert_eq!(read::<4>(&mut stream), *b"pong");
        drop(stream);
        echo.join().unwrap();
        inner.join().unwrap();
        outer.join().unwrap();
    }

    /// The first hop of every chain in these tests: accept `count` tunnels to
    /// the residential listener and relay each.
    fn first_hop_tunnels(
        first: TcpListener,
        residential: SocketAddrV4,
        count: usize,
    ) -> thread::JoinHandle<()> {
        thread::spawn(move || {
            let mut relays = Vec::new();
            for _ in 0..count {
                let mut stream = accept(&first);
                assert_eq!(read::<3>(&mut stream), [5, 1, 0]);
                stream.write_all(&[5, 0]).unwrap();
                request(&mut stream, residential);
                let target = TcpStream::connect(residential).unwrap();
                success(&mut stream);
                relays.push(thread::spawn(move || relay(stream, target)));
            }
            for relay in relays {
                relay.join().unwrap();
            }
        })
    }

    fn read_credentials(stream: &mut TcpStream) {
        assert_eq!(read::<2>(stream), [1, 12]);
        assert_eq!(&read::<12>(stream), b"fixture-user");
        assert_eq!(read::<1>(stream), [16]);
        assert_eq!(&read::<16>(stream), b"fixture-password");
    }

    #[test]
    fn credentials_and_connect_go_out_together_after_method_selection() {
        let first = TcpListener::bind("127.0.0.1:0").unwrap();
        let residential = TcpListener::bind("127.0.0.1:0").unwrap();
        let residential_endpoint = endpoint(&residential);
        let origin: SocketAddrV4 = "192.0.2.1:443".parse().unwrap();
        let policy = policy(endpoint(&first), residential_endpoint);
        let outer = first_hop_tunnels(first, residential_endpoint, 1);
        let inner = thread::spawn(move || {
            let mut stream = accept(&residential);
            assert_eq!(read::<3>(&mut stream), [5, 1, 2]);
            stream.write_all(&[5, 2]).unwrap();
            // Nothing is answered until CONNECT has arrived as well: a client
            // that waited for the authentication reply would time out here.
            read_credentials(&mut stream);
            request(&mut stream, origin);
            stream.write_all(&[1, 0]).unwrap();
            success(&mut stream);
        });
        let stream = policy.chain(origin).unwrap();
        drop(stream);
        inner.join().unwrap();
        outer.join().unwrap();
        assert!(policy.dialer.pipeline.load(Ordering::Relaxed));
    }

    #[test]
    fn a_proxy_that_drops_pipelined_requests_gets_one_sequential_retry_then_no_more_pipelining() {
        let first = TcpListener::bind("127.0.0.1:0").unwrap();
        let residential = TcpListener::bind("127.0.0.1:0").unwrap();
        let residential_endpoint = endpoint(&residential);
        let origin: SocketAddrV4 = "192.0.2.1:443".parse().unwrap();
        let policy = policy(endpoint(&first), residential_endpoint);
        let outer = first_hop_tunnels(first, residential_endpoint, 3);
        let inner = thread::spawn(move || {
            // First attempt: closes on seeing anything behind the credentials.
            let mut stream = accept(&residential);
            assert_eq!(read::<3>(&mut stream), [5, 1, 2]);
            stream.write_all(&[5, 2]).unwrap();
            read_credentials(&mut stream);
            drop(stream);
            // The retry and every later chain wait for each reply.
            for _ in 0..2 {
                let mut stream = accept(&residential);
                assert_eq!(read::<3>(&mut stream), [5, 1, 2]);
                stream.write_all(&[5, 2]).unwrap();
                read_credentials(&mut stream);
                stream
                    .set_read_timeout(Some(Duration::from_millis(300)))
                    .unwrap();
                let mut early = [0];
                assert!(
                    stream.read(&mut early).is_err(),
                    "CONNECT was sent before the authentication reply"
                );
                stream
                    .set_read_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                stream.write_all(&[1, 0]).unwrap();
                request(&mut stream, origin);
                success(&mut stream);
            }
        });
        drop(policy.chain(origin).unwrap());
        assert!(!policy.dialer.pipeline.load(Ordering::Relaxed));
        drop(policy.chain(origin).unwrap());
        inner.join().unwrap();
        outer.join().unwrap();
    }

    /// A residential handshake that waits for each reply: method selection,
    /// credentials, then the CONNECT only after the authentication reply.
    fn sequential_handshake(stream: &mut TcpStream, accepted: bool, origin: SocketAddrV4) {
        assert_eq!(read::<3>(stream), [5, 1, 2]);
        stream.write_all(&[5, 2]).unwrap();
        read_credentials(stream);
        stream
            .set_read_timeout(Some(Duration::from_millis(300)))
            .unwrap();
        let mut early = [0];
        assert!(
            stream.read(&mut early).is_err(),
            "CONNECT was sent before the authentication reply"
        );
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        if !accepted {
            stream.write_all(&[1, 1]).unwrap();
            return;
        }
        stream.write_all(&[1, 0]).unwrap();
        request(stream, origin);
        success(stream);
    }

    /// Refuses credentials that arrive together with the CONNECT. The
    /// CONNECT is read before the refusal goes out, so closing afterwards
    /// leaves nothing unread and the refusal is not lost to a reset.
    fn refuse_pipelined(stream: &mut TcpStream, origin: SocketAddrV4) {
        assert_eq!(read::<3>(stream), [5, 1, 2]);
        stream.write_all(&[5, 2]).unwrap();
        read_credentials(stream);
        request(stream, origin);
        stream.write_all(&[1, 1]).unwrap();
    }

    #[test]
    fn refused_pipelined_credentials_are_sent_step_by_step_then_pipelining_stops() {
        let first = TcpListener::bind("127.0.0.1:0").unwrap();
        let residential = TcpListener::bind("127.0.0.1:0").unwrap();
        let residential_endpoint = endpoint(&residential);
        let origin: SocketAddrV4 = "192.0.2.1:443".parse().unwrap();
        let policy = policy(endpoint(&first), residential_endpoint);
        let outer = first_hop_tunnels(first, residential_endpoint, 3);
        let inner = thread::spawn(move || {
            refuse_pipelined(&mut accept(&residential), origin);
            // The retry and every later chain wait for each reply.
            for _ in 0..2 {
                sequential_handshake(&mut accept(&residential), true, origin);
            }
        });
        drop(policy.chain(origin).unwrap());
        assert!(!policy.dialer.pipeline.load(Ordering::Relaxed));
        assert_eq!(policy.dialer.report()["rejected_retries"], 1);
        drop(policy.chain(origin).unwrap());
        assert_eq!(policy.dialer.report()["rejected_retries"], 1);
        inner.join().unwrap();
        outer.join().unwrap();
    }

    #[test]
    fn credentials_refused_both_ways_fail_once_retried_and_keep_pipelining() {
        let first = TcpListener::bind("127.0.0.1:0").unwrap();
        let residential = TcpListener::bind("127.0.0.1:0").unwrap();
        let residential_endpoint = endpoint(&residential);
        let origin: SocketAddrV4 = "192.0.2.1:443".parse().unwrap();
        let policy = policy(endpoint(&first), residential_endpoint);
        let outer = first_hop_tunnels(first, residential_endpoint, 2);
        let inner = thread::spawn(move || {
            refuse_pipelined(&mut accept(&residential), origin);
            sequential_handshake(&mut accept(&residential), false, origin);
        });
        // The first hop takes only two tunnels: a third attempt would wait
        // there until the deadline and fail with a timeout instead.
        assert_eq!(
            policy.chain(origin).unwrap_err(),
            "residential SOCKS5 authentication rejected"
        );
        inner.join().unwrap();
        outer.join().unwrap();
        assert!(policy.dialer.pipeline.load(Ordering::Relaxed));
        assert_eq!(policy.dialer.report()["rejected_retries"], 1);
    }

    #[test]
    fn a_refusal_after_pipelining_has_worked_is_still_asked_again_step_by_step() {
        let first = TcpListener::bind("127.0.0.1:0").unwrap();
        let residential = TcpListener::bind("127.0.0.1:0").unwrap();
        let residential_endpoint = endpoint(&residential);
        let origin: SocketAddrV4 = "192.0.2.1:443".parse().unwrap();
        let policy = policy(endpoint(&first), residential_endpoint);
        let outer = first_hop_tunnels(first, residential_endpoint, 3);
        let inner = thread::spawn(move || {
            let mut stream = accept(&residential);
            assert_eq!(read::<3>(&mut stream), [5, 1, 2]);
            stream.write_all(&[5, 2]).unwrap();
            read_credentials(&mut stream);
            request(&mut stream, origin);
            stream.write_all(&[1, 0]).unwrap();
            success(&mut stream);
            refuse_pipelined(&mut accept(&residential), origin);
            sequential_handshake(&mut accept(&residential), true, origin);
        });
        drop(policy.chain(origin).unwrap());
        assert!(policy.dialer.pipeline.load(Ordering::Relaxed));
        drop(policy.chain(origin).unwrap());
        inner.join().unwrap();
        outer.join().unwrap();
        assert!(!policy.dialer.pipeline.load(Ordering::Relaxed));
        assert_eq!(policy.dialer.report()["rejected_retries"], 1);
    }

    #[test]
    fn a_proxy_that_drops_the_connect_behind_accepted_credentials_stops_pipelining() {
        let first = TcpListener::bind("127.0.0.1:0").unwrap();
        let residential = TcpListener::bind("127.0.0.1:0").unwrap();
        let residential_endpoint = endpoint(&residential);
        let origin: SocketAddrV4 = "192.0.2.1:443".parse().unwrap();
        let policy = policy(endpoint(&first), residential_endpoint);
        let outer = first_hop_tunnels(first, residential_endpoint, 2);
        let inner = thread::spawn(move || {
            // Accepts the credentials, never answers the CONNECT read with them.
            let mut stream = accept(&residential);
            assert_eq!(read::<3>(&mut stream), [5, 1, 2]);
            stream.write_all(&[5, 2]).unwrap();
            read_credentials(&mut stream);
            request(&mut stream, origin);
            stream.write_all(&[1, 0]).unwrap();
            drop(stream);
            // Step by step, the same proxy answers.
            let mut stream = accept(&residential);
            assert_eq!(read::<3>(&mut stream), [5, 1, 2]);
            stream.write_all(&[5, 2]).unwrap();
            read_credentials(&mut stream);
            stream.write_all(&[1, 0]).unwrap();
            request(&mut stream, origin);
            success(&mut stream);
        });
        drop(policy.chain(origin).unwrap());
        inner.join().unwrap();
        outer.join().unwrap();
        assert!(!policy.dialer.pipeline.load(Ordering::Relaxed));
        assert_eq!(policy.dialer.report()["unanswered_retries"], 1);
    }

    #[test]
    fn a_proxy_that_hangs_on_the_dropped_connect_is_caught_within_seconds() {
        let first = TcpListener::bind("127.0.0.1:0").unwrap();
        let residential = TcpListener::bind("127.0.0.1:0").unwrap();
        let residential_endpoint = endpoint(&residential);
        let origin: SocketAddrV4 = "192.0.2.1:443".parse().unwrap();
        let policy = policy(endpoint(&first), residential_endpoint);
        let outer = first_hop_tunnels(first, residential_endpoint, 2);
        let inner = thread::spawn(move || {
            // Accepts the credentials, then neither answers the CONNECT read
            // with them nor closes.
            let mut hung = accept(&residential);
            assert_eq!(read::<3>(&mut hung), [5, 1, 2]);
            hung.write_all(&[5, 2]).unwrap();
            read_credentials(&mut hung);
            request(&mut hung, origin);
            hung.write_all(&[1, 0]).unwrap();
            // Step by step, the same proxy answers.
            let mut stream = accept(&residential);
            assert_eq!(read::<3>(&mut stream), [5, 1, 2]);
            stream.write_all(&[5, 2]).unwrap();
            read_credentials(&mut stream);
            stream.write_all(&[1, 0]).unwrap();
            request(&mut stream, origin);
            success(&mut stream);
            drop(hung);
        });
        let started = std::time::Instant::now();
        drop(policy.chain(origin).unwrap());
        let elapsed = started.elapsed();
        inner.join().unwrap();
        outer.join().unwrap();
        // Well inside the 16 s the readiness DNS probe waits, instead of the
        // 15 s setup deadline plus a retry.
        assert!(elapsed < Duration::from_secs(8), "{elapsed:?}");
        assert!(!policy.dialer.pipeline.load(Ordering::Relaxed));
        assert_eq!(policy.dialer.report()["unanswered_retries"], 1);
    }

    #[test]
    fn once_pipelining_has_worked_an_unanswered_connect_fails_without_a_retry() {
        let first = TcpListener::bind("127.0.0.1:0").unwrap();
        let residential = TcpListener::bind("127.0.0.1:0").unwrap();
        let residential_endpoint = endpoint(&residential);
        let origin: SocketAddrV4 = "192.0.2.1:443".parse().unwrap();
        let policy = policy(endpoint(&first), residential_endpoint);
        let outer = first_hop_tunnels(first, residential_endpoint, 2);
        let inner = thread::spawn(move || {
            for answered in [true, false] {
                let mut stream = accept(&residential);
                assert_eq!(read::<3>(&mut stream), [5, 1, 2]);
                stream.write_all(&[5, 2]).unwrap();
                read_credentials(&mut stream);
                request(&mut stream, origin);
                stream.write_all(&[1, 0]).unwrap();
                if answered {
                    success(&mut stream);
                }
            }
        });
        drop(policy.chain(origin).unwrap());
        assert_eq!(
            policy.chain(origin).unwrap_err(),
            "SOCKS5 chain reply closed"
        );
        // Counted before the retry connects, so this holds even though a
        // retry here would fail and report the same error.
        assert_eq!(policy.dialer.report()["unanswered_retries"], 0);
        inner.join().unwrap();
        outer.join().unwrap();
        assert!(policy.dialer.pipeline.load(Ordering::Relaxed));
    }

    #[test]
    fn rejected_outer_connect_sends_no_residential_authentication_or_fallback() {
        let first = TcpListener::bind("127.0.0.1:0").unwrap();
        let residential = TcpListener::bind("127.0.0.1:0").unwrap();
        let first_endpoint = endpoint(&first);
        let residential_endpoint = endpoint(&residential);
        let policy = policy(first_endpoint, residential_endpoint);
        let server = thread::spawn(move || {
            let mut stream = accept(&first);
            assert_eq!(read::<3>(&mut stream), [5, 1, 0]);
            stream.write_all(&[5, 0]).unwrap();
            request(&mut stream, residential_endpoint);
            stream.write_all(&[5, 5, 0, 1]).unwrap();
            let mut extra = [0];
            assert_eq!(stream.read(&mut extra).unwrap(), 0);
        });
        assert!(policy.chain("192.0.2.1:443".parse().unwrap()).is_err());
        server.join().unwrap();
        residential.set_nonblocking(true).unwrap();
        assert_eq!(
            residential.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }

    #[test]
    fn residential_must_select_authentication_and_never_downgrades() {
        let first = TcpListener::bind("127.0.0.1:0").unwrap();
        let policy = policy(endpoint(&first), "127.0.0.1:1080".parse().unwrap());
        let server = thread::spawn(move || {
            let mut stream = accept(&first);
            assert_eq!(read::<3>(&mut stream), [5, 1, 0]);
            stream.write_all(&[5, 0]).unwrap();
            request(&mut stream, "127.0.0.1:1080".parse().unwrap());
            success(&mut stream);
            assert_eq!(read::<3>(&mut stream), [5, 1, 2]);
            stream.write_all(&[5, 0]).unwrap();
            let mut extra = [0];
            assert_eq!(stream.read(&mut extra).unwrap(), 0);
        });
        assert!(policy.chain("192.0.2.1:443".parse().unwrap()).is_err());
        server.join().unwrap();
    }

    #[test]
    fn domain_whitelist_uses_exact_names_and_dot_boundary_suffixes() {
        let policy = policy(
            "127.0.0.1:7892".parse().unwrap(),
            "127.0.0.1:1080".parse().unwrap(),
        );
        for name in [
            "exact.example",
            "EXACT.EXAMPLE.",
            "suffix.example",
            "a.suffix.example",
        ] {
            assert!(policy.allows_domain(name));
        }
        for name in [
            "a.exact.example",
            "badsuffix.example",
            "suffix.example.evil",
            "a..suffix.example",
            "é.suffix.example",
        ] {
            assert!(!policy.allows_domain(name));
        }
        assert!(policy.allows_ip("192.0.2.4".parse().unwrap()));
        assert!(!policy.allows_ip("192.0.2.5".parse().unwrap()));
        assert!(policy.allows_ip("198.51.100.255".parse().unwrap()));
        assert!(!policy.allows_ip("198.51.101.1".parse().unwrap()));
        assert!(policy.has_domain_allowlist());
        assert!(policy.is_reserved_endpoint(policy.dns_upstream()));
        assert!(policy.chain(policy.first_hop).is_err());
        let server = policy.residential.endpoint().address().unwrap();
        assert!(policy.chain(server).is_err());
        assert_eq!(policy.matches_residence(*server.ip()), Some(true));
    }

    #[test]
    fn built_in_domestic_suffixes_are_few_canonical_and_spare_the_probe_names() {
        let suffixes = domestic::DIRECT_SUFFIXES;
        assert!(!suffixes.is_empty() && suffixes.len() <= 100);
        for suffix in suffixes {
            // Stored as written, so the rules page shows what the policy matches.
            assert_eq!(normalize_domain((*suffix).into()).unwrap(), *suffix);
            for other in suffixes {
                if suffix != other {
                    assert!(
                        !suffix.ends_with(&format!(".{other}")),
                        "{suffix} is already covered by {other}"
                    );
                }
            }
        }
        let unique: std::collections::HashSet<_> = suffixes.iter().collect();
        assert_eq!(unique.len(), suffixes.len());

        let mut config = config("127.0.0.1:7892".parse().unwrap());
        config.direct_ips.clear();
        config.direct_domains.clear();
        config.direct_suffixes = suffixes.iter().map(|suffix| (*suffix).into()).collect();
        let policy = Policy::assemble(
            Validated::new(config).unwrap(),
            credential::fixture("198.51.100.9:1080".parse().unwrap()),
        )
        .unwrap();
        for name in [
            "www.baidu.com",
            "mirrors.tuna.tsinghua.edu.cn",
            "registry.npmmirror.com",
        ] {
            assert!(policy.allows_domain(name), "{name}");
        }
        // Readiness, exit probe and DoH names must stay on the chain, or a fresh
        // install could not start.
        for name in [
            default_health_domain().as_str(),
            "my.ippure.com",
            "ip.net.coffee",
            "dns.google",
            "wpl-0000abcd-udp.example.com",
            "wpl-0000abcd-tcp.example.com",
            "notbaidu.com",
        ] {
            assert!(!policy.allows_domain(name), "{name}");
        }
    }

    #[test]
    fn rejects_ambiguous_networks_and_unsupported_endpoint_layouts() {
        for entry in [
            "example.com",
            "192.0.2.1/24",
            "192.0.2.0/33",
            "192.0.2.0/-1",
        ] {
            assert!(network(entry).is_err());
        }
        assert!(network("2001:db8::/32").is_ok());
        assert!(network("0.0.0.0/0").is_ok());
        for endpoint in ["192.0.2.1:1080", "[::1]:1080", "127.0.0.1:0"] {
            let mut config = config("127.0.0.1:7892".parse().unwrap());
            config.first_hop = endpoint.into();
            assert!(Validated::new(config).is_err());
        }
        let mut config = config("127.0.0.1:7892".parse().unwrap());
        config.dns_upstream = "127.0.0.1:43803".into();
        assert!(Validated::new(config).is_ok());
        assert!(remaining(Instant::now() - Duration::from_millis(1)).is_err());
    }

    #[test]
    fn production_endpoints_never_include_loopback() {
        // `chain`, `chain_udp` and `is_reserved_endpoint` pass `cfg!(test)` so
        // the other tests can reach local servers; only here does the
        // production value `false` run.
        for local in ["127.0.0.1:443", "127.255.255.254:8080"] {
            let local: SocketAddrV4 = local.parse().unwrap();
            assert!(!valid_endpoint(local, false), "{local}");
            assert!(valid_endpoint(local, true), "{local}");
        }
        assert!(valid_endpoint("192.0.2.1:443".parse().unwrap(), false));
        for reserved in [
            "0.0.0.0:443",
            "192.0.2.1:0",
            "224.0.0.1:443",
            "255.255.255.255:443",
            "169.254.1.1:443",
            "0.1.2.3:443",
            "240.0.0.1:443",
        ] {
            assert!(
                !valid_endpoint(reserved.parse().unwrap(), true),
                "{reserved}"
            );
        }
    }

    #[test]
    fn validation_errors_name_the_field_and_the_entry() {
        let first = "127.0.0.1:7892".parse().unwrap();
        let mut typo = config(first);
        typo.direct_ips = vec!["192.0.2.0/24".into(), "10.0.0.1/8".into()];
        let Err(error) = Validated::new(typo) else {
            panic!("a host address with a prefix must be rejected");
        };
        assert_eq!(
            error,
            "direct_ips: direct IP CIDR must use its network address: \"10.0.0.1/8\""
        );
        let mut domain = config(first);
        domain.direct_suffixes = vec!["bad_name.example".into()];
        let Err(error) = Validated::new(domain) else {
            panic!("an underscore label must be rejected");
        };
        assert_eq!(
            error,
            "direct_suffixes: policy domain must be an ASCII DNS hostname: \"bad_name.example\""
        );
    }

    #[test]
    fn local_residential_requires_explicit_opt_in_and_never_permits_endpoint_loops() {
        let first = "127.0.0.1:7892".parse().unwrap();
        let local = "127.0.0.1:1080".parse().unwrap();
        let mut denied = config(first);
        denied.allow_loopback_residential = false;
        assert!(
            Policy::assemble(Validated::new(denied).unwrap(), credential::fixture(local)).is_err()
        );
        assert!(
            Policy::assemble(
                Validated::new(config(first)).unwrap(),
                credential::fixture(first)
            )
            .is_err()
        );
    }

    #[test]
    fn a_residential_server_given_by_name_is_resolved_by_the_first_hop() {
        let first = TcpListener::bind("127.0.0.1:0").unwrap();
        let settings = crate::desktop_store::ResidentialSettings {
            protocol: credential::Protocol::Socks5,
            ip: "gate.example".into(),
            port: 7777,
            username: "fixture-user".into(),
            password: "fixture-password".into(),
        };
        let policy = Policy::assemble(
            Validated::new(config(endpoint(&first))).unwrap(),
            credential::from_settings(&settings).unwrap(),
        )
        .unwrap();
        assert_eq!(policy.public_summary()["residential"], "gate.example:7777");
        let exit = Ipv4Addr::new(198, 51, 100, 9);
        assert_eq!(policy.matches_residence(exit), None);
        let hop = thread::spawn(move || {
            let mut stream = accept(&first);
            assert_eq!(read::<3>(&mut stream), [5, 1, 0]);
            stream.write_all(&[5, 0]).unwrap();
            // The name goes out as it is (address type 3), never an address.
            assert_eq!(read::<5>(&mut stream), [5, 1, 0, 3, 12]);
            assert_eq!(&read::<12>(&mut stream), b"gate.example");
            assert_eq!(read::<2>(&mut stream), 7777u16.to_be_bytes());
            success(&mut stream);
            assert_eq!(read::<3>(&mut stream), [5, 1, 2]);
            stream.write_all(&[5, 2]).unwrap();
            read_credentials(&mut stream);
            stream.write_all(&[1, 0]).unwrap();
            request(&mut stream, "192.0.2.1:443".parse().unwrap());
            success(&mut stream);
        });
        drop(policy.chain("192.0.2.1:443".parse().unwrap()).unwrap());
        hop.join().unwrap();
    }

    #[test]
    fn stalled_handshake_obeys_its_deadline() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut client = TcpStream::connect(endpoint(&listener)).unwrap();
        let _server = accept(&listener);
        let mut reply = [0; 2];
        assert!(
            receive(
                &mut client,
                &mut reply,
                Instant::now() + Duration::from_millis(20)
            )
            .is_err()
        );
    }

    #[test]
    fn json_fields_are_strict_and_health_domain_has_a_default() {
        let json = r#"{"first_hop":"127.0.0.1:7892","credential":"fixture","dns_upstream":"8.8.8.8:443","dns_tls_name":"dns.google","direct_ips":[],"direct_domains":[],"direct_suffixes":[]}"#;
        let config: Config = serde_json::from_str(json).unwrap();
        assert_eq!(
            Validated::new(config.clone()).unwrap().health_domain,
            "ippure.com"
        );
        assert!(!config.fake_ip);
        assert!(
            serde_json::to_value(config)
                .unwrap()
                .get("fake_ip")
                .is_none()
        );
        assert!(
            serde_json::from_str::<Config>(&json.replace("\"credential\":", "\"unknown\":"))
                .is_err()
        );
        assert!(
            serde_json::from_str::<Config>(&json.replace(
                "\"credential\":\"fixture\"",
                "\"credential\":\"fixture\",\"credential\":\"duplicate\""
            ))
            .is_err()
        );
    }
}
