// Ingress integration and flow behavior tests.
use super::tcp::relay;
use super::*;

fn tcp_pair() -> (TcpStream, TcpStream) {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let (server, _) = listener.accept().unwrap();
    for socket in [&client, &server] {
        socket
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        socket
            .set_write_timeout(Some(Duration::from_secs(3)))
            .unwrap();
    }
    (client, server)
}

#[test]
fn tcp_relays_both_directions_and_preserves_half_close() {
    let (mut client, ingress) = tcp_pair();
    let (upstream, mut origin) = tcp_pair();
    let shared = Arc::new(Shared::new());
    let relay_shared = Arc::clone(&shared);
    let flow = shared.flows.begin("tcp");
    let destination = match upstream.peer_addr().unwrap() {
        SocketAddr::V4(address) => address,
        _ => unreachable!(),
    };
    flow.destination(destination);
    flow.selected("direct", "enumerated_origin");
    flow.stage("relay");
    let worker = thread::spawn(move || relay(ingress, upstream, &relay_shared, &flow));

    // The server speaks first, while the client's write half remains open.
    origin.write_all(b"greeting").unwrap();
    let mut greeting = [0; 8];
    client.read_exact(&mut greeting).unwrap();
    assert_eq!(&greeting, b"greeting");
    let request = vec![42u8; BUFFER_SIZE * 4 + 7];
    client.write_all(&request).unwrap();
    client.shutdown(Shutdown::Write).unwrap();
    let mut received = Vec::new();
    origin.read_to_end(&mut received).unwrap();
    assert_eq!(received, request);
    origin.write_all(b"after client EOF").unwrap();
    origin.shutdown(Shutdown::Write).unwrap();
    let mut response = Vec::new();
    client.read_to_end(&mut response).unwrap();
    assert_eq!(response, b"after client EOF");
    worker.join().unwrap().unwrap();
    let ingress = Ingress {
        shared,
        worker: None,
        ipv6_worker: None,
    };
    let diagnostics = ingress.diagnostics();
    let traffic = &diagnostics["traffic"];
    assert_eq!(traffic["tx_bytes"], request.len() as u64);
    assert_eq!(traffic["rx_bytes"], 24);
    let row = &diagnostics["connections"]["recent"][0];
    assert_eq!(row["destination"], destination.to_string());
    assert_eq!(row["route"], "direct");
    assert_eq!(row["status"], "completed");
    assert_eq!(row["tx_bytes"], request.len() as u64);
    assert_eq!(row["rx_bytes"], 24);
    assert!(
        diagnostics["connections"]["active"]
            .as_array()
            .unwrap()
            .is_empty()
    );
}

#[test]
fn dns_metering_counts_partial_transport_without_retaining_questions() {
    struct ShortWriter {
        written: usize,
    }
    impl Write for ShortWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if self.written == 3 {
                return Err(io::ErrorKind::BrokenPipe.into());
            }
            let size = bytes.len().min(3 - self.written);
            self.written += size;
            Ok(size)
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let shared = Arc::new(Shared::new());
    let flow = shared.flows.begin("tcp");
    flow.destination("192.0.2.53:53".parse::<SocketAddr>().unwrap());
    flow.selected("dns", "system_dns");
    flow.stage("dns");
    let mut input = io::Cursor::new([0, 12, 1]);
    let mut metered = Metered {
        inner: &mut input,
        flow: &flow,
    };
    assert!(read_dns_query(&mut metered, &mut Vec::new()).is_err());
    let mut output = ShortWriter { written: 0 };
    let mut metered = Metered {
        inner: &mut output,
        flow: &flow,
    };
    assert!(metered.write_all(&[1; 5]).is_err());
    flow.failed();
    drop(flow);
    let ingress = Ingress {
        shared,
        worker: None,
        ipv6_worker: None,
    };
    let diagnostics = ingress.diagnostics();
    assert_eq!(diagnostics["traffic"]["tx_bytes"], 3);
    assert_eq!(diagnostics["traffic"]["rx_bytes"], 3);
    assert_eq!(
        diagnostics["connections"]["recent"][0]["failure_stage"],
        "dns"
    );
}

#[test]
fn stop_shuts_registered_streams_and_joins_relay() {
    let (mut client, ingress) = tcp_pair();
    let (upstream, mut origin) = tcp_pair();
    let peer = match ingress.peer_addr().unwrap() {
        SocketAddr::V4(peer) => peer,
        _ => unreachable!(),
    };
    let shared = Arc::new(Shared::new());
    let registration = shared.register(peer, &ingress).unwrap().unwrap();
    registration.attach_origin(&upstream).unwrap();
    let relay_shared = Arc::clone(&shared);
    let worker = thread::spawn(move || relay(ingress, upstream, &relay_shared, &registration.flow));
    shared.request_stop();
    // Repeated stops do not re-register or detach anything.
    shared.request_stop();
    worker.join().unwrap().unwrap();
    let mut byte = [0];
    assert_eq!(client.read(&mut byte).unwrap(), 0);
    assert_eq!(origin.read(&mut byte).unwrap(), 0);
    assert!(lock(&shared.active).is_empty());
}

#[test]
fn stopped_owner_refuses_new_shutdown_registrations() {
    let (_, ingress) = tcp_pair();
    let peer = match ingress.peer_addr().unwrap() {
        SocketAddr::V4(peer) => peer,
        _ => unreachable!(),
    };
    let shared = Arc::new(Shared::new());
    shared.request_stop();
    assert!(shared.register(peer, &ingress).unwrap().is_none());
    // Stopping is not a capacity refusal.
    assert_eq!(lock(&shared.counters).tcp_capacity_rejections, 0);
    assert!(lock(&shared.counters).last_error.is_none());
}

#[test]
fn full_tcp_table_refusal_is_counted_recorded_and_explained() {
    let (_client, ingress) = tcp_pair();
    let shared = Arc::new(Shared::new());
    {
        let mut active = lock(&shared.active);
        for index in 0..shared.limits.max_tcp {
            active.insert(
                SocketAddrV4::new(Ipv4Addr::LOCALHOST, 30_000 + index as u16),
                ActiveTcp {
                    client: ingress.try_clone().unwrap(),
                    origin: None,
                },
            );
        }
    }
    let peer = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 40_000);
    assert!(shared.register(peer, &ingress).unwrap().is_none());
    assert_eq!(lock(&shared.active).len(), shared.limits.max_tcp);
    assert!(!lock(&shared.active).contains_key(&peer));
    {
        let counters = lock(&shared.counters);
        assert_eq!(counters.tcp_capacity_rejections, 1);
        assert_eq!(counters.tcp_failures, 1);
        assert!(
            counters
                .last_error
                .as_deref()
                .is_some_and(|error| error.starts_with("tcp_capacity_reached:"))
        );
    }
    let (connections, _) = shared.flows.snapshot();
    assert!(connections["active"].as_array().unwrap().is_empty());
    let recent = connections["recent"].as_array().unwrap();
    assert_eq!(recent.len(), 1);
    assert_eq!(recent[0]["protocol"], "tcp");
    assert_eq!(recent[0]["status"], "failed");
    assert_eq!(recent[0]["route"], "reject");
    assert_eq!(recent[0]["reason"], "capacity_limit");
    assert_eq!(recent[0]["failure_stage"], "connect");
    assert!(recent[0]["destination"].is_null());
    assert!(!shared.is_stopping());
    assert!(lock(&shared.failure).is_none());
}

#[test]
fn a_reused_guest_port_is_refused_visibly_while_its_previous_connection_drains() {
    let (_client, ingress) = tcp_pair();
    let peer = match ingress.peer_addr().unwrap() {
        SocketAddr::V4(peer) => peer,
        _ => unreachable!(),
    };
    let shared = Arc::new(Shared::new());
    let first = shared.register(peer, &ingress).unwrap().unwrap();
    assert!(shared.register(peer, &ingress).unwrap().is_none());
    assert_eq!(lock(&shared.active).len(), 1);
    {
        let counters = lock(&shared.counters);
        assert_eq!(counters.tcp_capacity_rejections, 0);
        assert_eq!(counters.tcp_failures, 1);
        assert!(
            counters
                .last_error
                .as_deref()
                .is_some_and(|error| error.starts_with("tcp_peer_still_registered:"))
        );
    }
    let (connections, _) = shared.flows.snapshot();
    let recent = connections["recent"].as_array().unwrap();
    assert_eq!(recent.len(), 1);
    assert_eq!(recent[0]["reason"], "peer_busy");
    assert_eq!(recent[0]["status"], "failed");
    drop(first);
    assert!(lock(&shared.active).is_empty());
}

#[test]
fn a_reused_guest_port_is_free_once_the_previous_relay_unregisters() {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let (ingress, _) = listener.accept().unwrap();
    let SocketAddr::V4(peer) = client.local_addr().unwrap() else {
        unreachable!()
    };
    let shared = Arc::new(Shared::new());
    assert!(!shared.peer_registered(peer));
    let first = shared.register(peer, &ingress).unwrap().unwrap();
    // The accept loop holds a new connection from this port while this is true.
    assert!(shared.peer_registered(peer));
    assert_eq!(lock(&shared.counters).tcp_failures, 0);
    drop(first);
    assert!(!shared.peer_registered(peer));
    let second = shared.register(peer, &ingress).unwrap();
    assert!(second.is_some());
    assert_eq!(lock(&shared.counters).tcp_failures, 0);
}

fn udp_table_peer(index: usize) -> SocketAddrV4 {
    SocketAddrV4::new(Ipv4Addr::LOCALHOST, 20_000 + index as u16)
}

fn full_udp_table(
    shared: &Shared,
    now: Instant,
    answered: bool,
) -> (UdpSocket, BTreeMap<SocketAddrV4, UdpFlow>) {
    let origin = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    origin
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    let SocketAddr::V4(address) = origin.local_addr().unwrap() else {
        unreachable!()
    };
    let mut flows = BTreeMap::new();
    for index in 0..MAX_UDP {
        let stats = shared.flows.begin("udp");
        stats.destination(address);
        stats.selected("direct", "enumerated_origin");
        let mut flow = UdpFlow::connect(address, address, stats).unwrap();
        for _ in 0..if answered { 2 } else { 1 } {
            assert_eq!(flow.socket.send(b"x").unwrap(), 1);
            flow.stats.tx(1);
            flow.activity.sent(now);
            let mut byte = [0];
            let (size, source) = origin.recv_from(&mut byte).unwrap();
            assert_eq!(size, 1);
            if answered {
                origin.send_to(&byte, source).unwrap();
                flow.socket.set_nonblocking(false).unwrap();
                flow.socket
                    .set_read_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                assert_eq!(flow.socket.recv(&mut byte).unwrap(), 1);
                flow.socket.set_nonblocking(true).unwrap();
                flow.stats.rx(1);
                flow.activity.replied(now);
            }
        }
        flows.insert(udp_table_peer(index), flow);
    }
    (origin, flows)
}

#[test]
fn udp_full_table_reclaims_completed_reused_lru_without_touching_inflight() {
    let shared = Shared::new();
    let now = Instant::now();
    let (origin, mut flows) = full_udp_table(&shared, now, true);
    // The oldest socket is reused again and becomes genuinely busy. The
    // next two have identical activity, so endpoint order breaks the tie.
    let busy = flows.get_mut(&udp_table_peer(0)).unwrap();
    assert_eq!(busy.socket.send(b"busy").unwrap(), 4);
    busy.stats.tx(4);
    busy.activity.sent(now);
    let mut packet = [0; 8];
    assert_eq!(origin.recv_from(&mut packet).unwrap().0, 4);
    for index in 3..MAX_UDP {
        let flow = flows.get_mut(&udp_table_peer(index)).unwrap();
        flow.activity.sent(now + Duration::from_millis(1));
        flow.activity.replied(now + Duration::from_millis(1));
    }
    assert!(admit_udp(&mut flows, &shared, now + Duration::from_secs(1)));
    assert_eq!(flows.len(), MAX_UDP - 1);
    assert!(flows.contains_key(&udp_table_peer(0)));
    assert!(!flows.contains_key(&udp_table_peer(1)));
    assert!(flows.contains_key(&udp_table_peer(2)));
    let replacement_peer = udp_table_peer(MAX_UDP);
    let SocketAddr::V4(address) = origin.local_addr().unwrap() else {
        unreachable!()
    };
    let mut replacement = UdpFlow::connect(address, address, shared.flows.begin("udp")).unwrap();
    assert_eq!(replacement.socket.send(b"new").unwrap(), 3);
    replacement.stats.tx(3);
    replacement.activity.sent(now + Duration::from_secs(1));
    assert_eq!(origin.recv_from(&mut packet).unwrap().0, 3);
    flows.insert(replacement_peer, replacement);
    assert_eq!(flows.len(), MAX_UDP);
    assert!(admit_udp(&mut flows, &shared, now + Duration::from_secs(1)));
    assert!(flows.contains_key(&replacement_peer));
    assert!(flows.contains_key(&udp_table_peer(0)));
    assert!(!flows.contains_key(&udp_table_peer(2)));
    let counters = lock(&shared.counters);
    assert_eq!(counters.udp_quiet_reclaims, 2);
    assert_eq!(counters.udp_capacity_rejections, 0);
    assert_eq!(counters.udp_failures, 0);
}

#[test]
fn udp_full_table_rejects_when_every_real_exchange_is_unanswered() {
    let shared = Shared::new();
    let now = Instant::now();
    let (_origin, mut flows) = full_udp_table(&shared, now, false);
    let mut byte = [0];
    for flow in flows.values() {
        assert_eq!(
            flow.socket.recv(&mut byte).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
    }
    // Empty receive queues must not turn the 128 in-flight sends into
    // eviction candidates. No extra socket or accounting owner is retained.
    assert!(!admit_udp(
        &mut flows,
        &shared,
        now + Duration::from_secs(1)
    ));
    assert_eq!(flows.len(), MAX_UDP);
    let counters = lock(&shared.counters);
    assert_eq!(counters.udp_capacity_rejections, 1);
    assert_eq!(counters.udp_quiet_reclaims, 0);
    assert_eq!(counters.udp_idle_expirations, 0);
    assert_eq!(counters.udp_failures, 1);
    assert_eq!(
        counters.last_error.as_deref(),
        Some("UDP flow capacity reached: all mappings busy")
    );
}

#[test]
fn udp_pressure_prefers_long_idle_unanswered_flow_and_accounts_once() {
    let shared = Shared::new();
    let now = Instant::now();
    let (_origin, mut flows) = full_udp_table(&shared, now, true);
    let idle_peer = udp_table_peer(7);
    flows.get_mut(&idle_peer).unwrap().activity.sent(now);
    for (peer, flow) in &mut flows {
        if *peer != idle_peer {
            flow.activity.sent(now + Duration::from_secs(2));
            flow.activity.replied(now + Duration::from_secs(2));
        }
    }
    assert!(admit_udp(
        &mut flows,
        &shared,
        now + Duration::from_secs(31)
    ));
    assert!(!flows.contains_key(&idle_peer));
    assert_eq!(flows.len(), MAX_UDP - 1);
    // Admission below capacity does not shorten anyone's ordinary lease.
    assert!(admit_udp(
        &mut flows,
        &shared,
        now + Duration::from_secs(31)
    ));
    assert_eq!(flows.len(), MAX_UDP - 1);
    let counters = lock(&shared.counters);
    assert_eq!(counters.udp_idle_expirations, 1);
    assert_eq!(counters.udp_idle_with_response_debt, 1);
    assert_eq!(counters.udp_quiet_reclaims, 0);
    // Response debt is observational, not an application timeout: legitimate
    // fire-and-forget UDP does not become a transport failure at idle expiry.
    assert_eq!(counters.udp_failures, 0);
}

#[test]
fn udp_flow_keeps_source_for_multiple_and_empty_datagrams() {
    let origin = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    origin
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    let address = match origin.local_addr().unwrap() {
        SocketAddr::V4(address) => address,
        _ => unreachable!(),
    };
    let stats = Arc::new(FlowStats::new());
    let flow = UdpFlow::connect(address, address, stats.begin("udp")).unwrap();
    let mut source = None;
    let mut buffer = [0; 32];
    for message in [b"first".as_slice(), b"".as_slice(), b"third".as_slice()] {
        assert_eq!(flow.socket.send(message).unwrap(), message.len());
        let (size, peer) = origin.recv_from(&mut buffer).unwrap();
        assert_eq!(&buffer[..size], message);
        assert_eq!(*source.get_or_insert(peer), peer);
        origin.send_to(message, peer).unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            match flow.socket.recv(&mut buffer) {
                Ok(size) => {
                    assert_eq!(&buffer[..size], message);
                    break;
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    assert!(Instant::now() < deadline, "UDP reply timed out");
                    thread::sleep(POLL_INTERVAL);
                }
                Err(error) => panic!("UDP reply: {error}"),
            }
        }
    }
}

fn metadata_plan() -> Plan {
    let guest = Ipv4Addr::new(172, 20, 0, 2);
    Plan {
        target: "test-distro".into(),
        isolated_vm: false,
        guest,
        ingress: SocketAddrV4::new(Ipv4Addr::new(172, 20, 0, 1), 18080),
        origins: vec![SocketAddrV4::new(guest, 443)],
        system_dns: None,
        cookie: 1,
        ipv6: None,
    }
}

#[test]
fn hyperv_keeps_host_and_private_peers_out_of_the_direct_allowlist() {
    let mut plan = metadata_plan();
    plan.system_dns = Some("192.0.2.53".parse().unwrap());
    plan.origins.clear();
    let runtime = crate::managed::Runtime::for_test_with_direct_ips(false, &["10.203.254.1"]);
    let peer = "10.203.254.1:443".parse().unwrap();
    assert!(matches!(
        route(&plan, Some(&runtime), "tcp", peer),
        Ok(Route::Direct(_))
    ));
    plan.isolated_vm = true;
    assert!(route(&plan, Some(&runtime), "tcp", peer).is_err());
    assert!(route(&plan, Some(&runtime), "udp", peer).is_err());
}

/// The fourth packet changes destination. The fifth returns to the original
/// address after that association has been invalidated. Neither may be sent.
pub(super) fn queued_udp_fixture<K: Ord + Copy + Send + 'static>(
    shared: &Arc<Shared>,
    peer: K,
    origin: SocketAddr,
) -> (ChainSetups<K, UdpChain>, UdpSocket) {
    let mut changed = origin;
    changed.set_port(origin.port() + 1);
    *lock(&shared.bridge) = Some(MetadataLanes::udp_fixture(move |keys| {
        assert_eq!(keys.len(), 5);
        Ok(crate::query_bridge::BatchOrigins {
            origins: [origin, origin, origin, changed, origin].map(Some).to_vec(),
            kernel_read_us: 0,
            decode_lookup_us: 0,
        })
    }));
    let relay = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    socket.connect(relay.local_addr().unwrap()).unwrap();
    let chain = UdpChain::for_test(socket, origin, tcp_pair().0);
    let mut setups = ChainSetups::new();
    setups
        .start(peer, origin, &[0], shared.flows.begin("udp"), move || {
            Ok(chain)
        })
        .map_err(|(_, error)| error)
        .unwrap();
    for i in 1..5 {
        assert_eq!(
            setups.hold(peer, origin, &[i], Instant::now()),
            Hold::Queued
        );
    }
    (setups, relay)
}

pub(super) fn check_udp_fixture(shared: &Shared, relay: UdpSocket, header_size: usize) {
    let counters = lock(&shared.counters);
    assert_eq!(counters.metadata_queries, 5);
    assert_eq!(counters.udp_failures, 2);
    drop(counters);
    relay
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let mut packet = [0; 64];
    for i in 0..3 {
        let size = relay.recv(&mut packet).unwrap();
        assert_eq!(&packet[header_size..size], &[i]);
    }
    relay.set_nonblocking(true).unwrap();
    assert_eq!(
        relay.recv(&mut packet).unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
}

#[test]
fn ipv4_handshake_fifo_rechecks_each_datagram_and_cannot_retarget_after_reuse() {
    let mut plan = metadata_plan();
    plan.system_dns = Some("10.0.0.53".parse().unwrap());
    let peer = SocketAddrV4::new(plan.guest, 49152);
    let origin = "203.0.113.7:3478".parse().unwrap();
    let shared = Arc::new(Shared::new());
    let (setups, relay) = queued_udp_fixture(&shared, peer, origin);
    let ingress = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    ingress.set_nonblocking(true).unwrap();
    let runtime = crate::managed::Runtime::for_test(false);
    let worker_shared = shared.clone();
    let worker = thread::spawn(move || {
        relay_udp(
            Arc::new(plan),
            ingress,
            worker_shared,
            Some(runtime),
            setups,
        )
    });
    let deadline = Instant::now() + Duration::from_secs(3);
    while lock(&shared.counters).udp_failures < 2 && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    shared.request_stop();
    worker.join().unwrap().unwrap();
    check_udp_fixture(&shared, relay, 10);
}

#[test]
fn a_changed_dns_alias_cannot_reuse_an_existing_udp_chain() {
    let origin = "198.18.0.2:443".parse().unwrap();
    let target: SocketAddrV4 = "203.0.113.7:443".parse().unwrap();
    let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let chain = UdpChain::for_test(socket, target.into(), tcp_pair().0);
    let flow = UdpFlow::from_chain(origin, chain, Shared::new().flows.begin("udp")).unwrap();
    assert!(flow.matches_route(Route::Chain(target)));
    assert!(!flow.matches_route(Route::Chain("203.0.113.8:443".parse().unwrap())));
    assert!(!flow.matches_route(Route::Direct(target)));
    assert!(!flow.matches_route(Route::ChainName));
    assert!(!flow.matches_route(Route::Dns));
}

#[test]
fn handshake_queue_rejects_the_same_origin_on_a_different_generation() {
    assert!(verify_held_origin(Some(2), 7, Some((3, 7))).is_err());
    assert!(verify_held_origin(Some(2), 7, None).is_err());
    assert_eq!(verify_held_origin(None, 7, None), Ok(7));
    let shared = Shared::new();
    assert!(held_by_setup(Hold::Full, &shared));
    assert_eq!(lock(&shared.counters).udp_chain_buffer_drops, 1);
}

#[test]
fn ipv4_udp_and_dns_rechecks_continue_while_tcp_lookup_is_stalled() {
    use crate::query_bridge::{BatchOrigins, LookupBatch};
    use std::sync::mpsc;
    let plan = metadata_plan();
    let peer = SocketAddrV4::new(plan.guest, 49152);
    let origin = plan.origins[0];
    let shared = Shared::new();
    let (entered, started) = mpsc::channel();
    let (release, wait) = mpsc::channel();
    *lock(&shared.bridge) = Some(MetadataLanes::fixture(
        move |keys| {
            assert_eq!(keys[0].protocol, "tcp");
            entered.send(()).unwrap();
            wait.recv_timeout(Duration::from_secs(6)).unwrap();
            Err("query_transport_test".into())
        },
        move |keys| {
            assert!(keys.iter().all(|key| key.protocol == "udp"));
            assert_eq!(matches!(keys, LookupBatch::One(_)), keys.len() == 1);
            Ok(BatchOrigins {
                origins: vec![Some(origin.into()); keys.len()],
                kernel_read_us: 1,
                decode_lookup_us: 0,
            })
        },
    ));
    thread::scope(|scope| {
        let tcp = scope.spawn(|| destination(&plan, "tcp", peer, &shared));
        started.recv_timeout(Duration::from_secs(2)).unwrap();
        let key = Lookup {
            protocol: "udp",
            peer: peer.into(),
        };
        let mut queries = UdpQueries::default();
        let mut single = queries.lookup(&plan, &[key], &shared);
        assert!(matches!(single.observations, Ok(Observations::One(_))));
        assert_eq!(single.next(&plan, &shared), Ok(origin));
        assert!(single.take_observation().is_err());
        let mut group = queries.lookup(&plan, &[key; UDP_BATCH], &shared);
        for _ in 0..UDP_BATCH {
            assert_eq!(group.next(&plan, &shared), Ok(origin));
        }
        // The extra DNS response authorization is a single UDP query.
        assert_eq!(destination(&plan, "udp", peer, &shared), Ok(origin));
        release.send(()).unwrap();
        assert_eq!(tcp.join().unwrap().unwrap_err(), "query_transport_test");
    });
    assert_eq!(lock(&shared.timing).snapshot()["batches"], 4);
    let counters = lock(&shared.counters);
    assert_eq!(counters.metadata_successes, UDP_BATCH as u64 + 2);
    assert_eq!(counters.metadata_udp_failures, 0);
    assert_eq!(counters.metadata_tcp_failures, 1);
}

#[test]
fn single_udp_lookups_never_reuse_an_earlier_answer_or_skip_peer_checks() {
    use crate::query_bridge::BatchOrigins;
    let plan = metadata_plan();
    let shared = Shared::new();
    let peer = SocketAddrV4::new(plan.guest, 49152);
    let origin = plan.origins[0];
    let mut answers = [Some(origin.into()), None, Some(plan.ingress.into())].into_iter();
    let key = Lookup {
        protocol: "udp",
        peer: peer.into(),
    };
    *lock(&shared.bridge) = Some(MetadataLanes::udp_fixture(move |keys| {
        assert_eq!(keys.len(), 1);
        assert_eq!(keys[0].peer, key.peer);
        Ok(BatchOrigins {
            origins: vec![answers.next().unwrap()],
            kernel_read_us: 0,
            decode_lookup_us: 0,
        })
    }));
    let mut queries = UdpQueries::default();
    let mut lookup = |key| queries.lookup(&plan, &[key], &shared).next(&plan, &shared);
    assert_eq!(lookup(key), Ok(origin));
    assert!(lookup(key).unwrap_err().contains("mapping_missing"));
    assert!(lookup(key).unwrap_err().contains("no longer authorized"));
    for invalid in [
        Lookup {
            protocol: "tcp",
            ..key
        },
        Lookup {
            peer: SocketAddrV4::new(plan.guest, 0).into(),
            ..key
        },
        Lookup {
            peer: "192.0.2.3:49152".parse().unwrap(),
            ..key
        },
    ] {
        assert!(lookup(invalid).unwrap_err().contains("unauthorized"));
    }
    shared.request_stop();
    assert!(lookup(key).unwrap_err().contains("stopped"));
    assert_eq!(lock(&shared.timing).snapshot()["batches"], 3);
}

#[test]
fn a_late_udp_lookup_cannot_authorize_the_next_datagram_on_the_same_port() {
    use crate::query_bridge::BatchOrigins;
    let mut plan = metadata_plan();
    let first = plan.origins[0];
    let second = SocketAddrV4::new(plan.guest, 8443);
    plan.origins.push(second);
    let key = Lookup {
        protocol: "udp",
        peer: SocketAddrV4::new(plan.guest, 49152).into(),
    };
    let shared = Shared::new();
    let (release, wait) = mpsc::channel();
    let mut answers = [first, second].into_iter();
    *lock(&shared.bridge) = Some(MetadataLanes::udp_fixture(move |_| {
        let origin = answers.next().unwrap();
        if origin == first {
            wait.recv_timeout(Duration::from_secs(2)).unwrap();
        }
        Ok(BatchOrigins {
            origins: vec![Some(origin.into())],
            kernel_read_us: 0,
            decode_lookup_us: 0,
        })
    }));
    let mut queries = UdpQueries::default();
    assert_eq!(
        queries
            .single(key, &shared, Duration::ZERO)
            .err()
            .as_deref(),
        Some("query_transport_timeout")
    );
    assert!(queries.reply.is_none());
    let timings = lock(&shared.timing).snapshot();
    assert_eq!(timings["udp"]["timeouts"], 1);
    assert_eq!(timings["tcp"]["timeouts"], 0);
    release.send(()).unwrap();
    assert_eq!(
        queries.lookup(&plan, &[key], &shared).next(&plan, &shared),
        Ok(second)
    );
    assert!(queries.reply.is_some());
}

#[test]
fn unavailable_metadata_never_falls_back_to_an_enumerated_origin() {
    let plan = metadata_plan();
    let guest = plan.guest;
    let shared = Shared::new();
    let peer = SocketAddrV4::new(guest, 49152);
    for protocol in ["tcp", "udp"] {
        let error = destination(&plan, protocol, peer, &shared).unwrap_err();
        assert!(error.starts_with("query_transport_closed:"));
    }
    let counters = lock(&shared.counters);
    assert_eq!(counters.metadata_queries, 2);
    assert_eq!(counters.metadata_transport_failures, 2);
    assert_eq!(counters.metadata_successes, 0);
    assert!(!shared.is_stopping());
    assert!(lock(&shared.failure).is_none());
    drop(counters);

    let origin = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let SocketAddr::V4(target) = origin.local_addr().unwrap() else {
        unreachable!()
    };
    let mut flow = UdpFlow::connect(plan.origins[0], target, shared.flows.begin("udp")).unwrap();
    let now = Instant::now();
    flow.activity.sent(now);
    for _ in 0..2 {
        let mut observations = UdpQueries::default().lookup(
            &plan,
            &[Lookup {
                protocol: "udp",
                peer: SocketAddr::V4(peer),
            }],
            &shared,
        );
        let error = observations.next(&plan, &shared).unwrap_err();
        assert!(error.starts_with("query_transport_closed:"));
        // Failed authorization never clears response debt or permits early
        // pressure reclaim; the production loop also drops this mapping.
        assert_eq!(
            flow.activity.reclaimable(now + Duration::from_secs(1)),
            None
        );
    }
    let counters = lock(&shared.counters);
    assert_eq!(counters.metadata_queries, 4);
    assert_eq!(counters.metadata_transport_failures, 4);
    assert_eq!(counters.metadata_successes, 0);
}

#[test]
fn metadata_failures_are_visible_without_stopping_ingress() {
    let shared = Arc::new(Shared::new());
    let udp_error = "query_lookup_missing: UDP mapping expired".to_string();
    shared.record_metadata("udp", &Err(udp_error.clone()));
    shared.record_error("udp", udp_error);
    let tcp_error = "query_transport_read: metadata lane closed".to_string();
    shared.record_metadata("tcp", &Err(tcp_error.clone()));
    shared.record_error("tcp", tcp_error);
    shared.record_metadata("udp", &Ok(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 443)));

    let ingress = Ingress {
        shared: Arc::clone(&shared),
        worker: None,
        ipv6_worker: None,
    };
    let diagnostics = ingress.diagnostics();
    let counters = &diagnostics["counters"];
    assert_eq!(counters["metadata_queries"], 3);
    assert_eq!(counters["metadata_successes"], 1);
    assert_eq!(counters["metadata_tcp_failures"], 1);
    assert_eq!(counters["metadata_udp_failures"], 1);
    assert_eq!(counters["metadata_transport_failures"], 1);
    assert_eq!(counters["tcp_failures"], 1);
    assert_eq!(counters["udp_failures"], 1);
    assert_eq!(
        counters["last_error"],
        "query_transport_read: metadata lane closed"
    );
    assert!(!shared.is_stopping());
    assert!(lock(&shared.failure).is_none());
}

#[test]
fn diagnostics_saturate_and_bound_utf8_errors() {
    let shared = Shared::new();
    {
        let mut counters = lock(&shared.counters);
        counters.metadata_queries = u64::MAX;
        counters.metadata_udp_failures = u64::MAX;
        counters.metadata_transport_failures = u64::MAX;
        counters.udp_failures = u64::MAX;
    }
    let error = format!("query_transport_read: {}", "界".repeat(MAX_ERROR_BYTES));
    shared.record_metadata("udp", &Err(error.clone()));
    shared.record_error("udp", error);

    let counters = lock(&shared.counters);
    assert_eq!(counters.metadata_queries, u64::MAX);
    assert_eq!(counters.metadata_udp_failures, u64::MAX);
    assert_eq!(counters.metadata_transport_failures, u64::MAX);
    assert_eq!(counters.udp_failures, u64::MAX);
    let error = counters.last_error.as_ref().unwrap();
    assert!(error.len() <= MAX_ERROR_BYTES);
    assert!(error.starts_with("query_transport_read: "));
    assert!(error.ends_with('界'));
}

#[test]
fn dns_tcp_reads_multiple_frames_without_merging_or_losing_eof() {
    let first = [1u8; 12];
    let second = [2u8; 19];
    let mut wire = Vec::new();
    for query in [first.as_slice(), second.as_slice()] {
        wire.extend_from_slice(&(query.len() as u16).to_be_bytes());
        wire.extend_from_slice(query);
    }
    let mut wire = io::Cursor::new(wire);
    let mut query = Vec::new();
    assert!(read_dns_query(&mut wire, &mut query).unwrap());
    assert_eq!(query, first);
    assert!(read_dns_query(&mut wire, &mut query).unwrap());
    assert_eq!(query, second);
    assert!(!read_dns_query(&mut wire, &mut query).unwrap());
}

#[test]
fn dns_tcp_rejects_partial_prefix_partial_payload_and_short_query() {
    for wire in [vec![0], vec![0, 12, 1], vec![0, 0], vec![0, 11]] {
        assert!(read_dns_query(&mut io::Cursor::new(wire), &mut Vec::new()).is_err());
    }
}

#[test]
fn dns_tcp_idle_between_frames_ends_cleanly_but_not_inside_one() {
    /// Yields `bytes`, then fails every read with `kind`, like a socket whose
    /// read deadline passed.
    struct Stalled {
        bytes: io::Cursor<Vec<u8>>,
        kind: io::ErrorKind,
    }
    impl Read for Stalled {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            match self.bytes.read(buffer)? {
                0 => Err(io::Error::from(self.kind)),
                read => Ok(read),
            }
        }
    }
    let stalled = |bytes: &[u8], kind| Stalled {
        bytes: io::Cursor::new(bytes.to_vec()),
        kind,
    };
    // Windows reports the read deadline as TimedOut, Unix as WouldBlock.
    for kind in [io::ErrorKind::TimedOut, io::ErrorKind::WouldBlock] {
        assert_eq!(
            read_dns_query(&mut stalled(&[], kind), &mut Vec::new()),
            Ok(false)
        );
        // Inside the length prefix or the query, the client stopped mid-frame.
        assert!(read_dns_query(&mut stalled(&[0], kind), &mut Vec::new()).is_err());
        assert!(read_dns_query(&mut stalled(&[0, 12, 1], kind), &mut Vec::new()).is_err());
    }
    assert_eq!(
        read_dns_query(
            &mut stalled(&[], io::ErrorKind::ConnectionReset),
            &mut Vec::new()
        ),
        Err("TCP DNS frame read failed: ConnectionReset".into())
    );
}

#[test]
fn dns_udp_slot_releases_capacity_when_unwinding() {
    let shared = Arc::new(Shared::new());
    shared.dns_udp_active.store(1, Ordering::Release);
    let slot = DnsUdpSlot(Arc::clone(&shared));
    let result = std::panic::catch_unwind(move || {
        let _slot = slot;
        panic!("test worker panic");
    });
    assert!(result.is_err());
    assert_eq!(shared.dns_udp_active.load(Ordering::Acquire), 0);
}

#[test]
fn stop_drains_workers_and_reports_prior_failure_once() {
    let shared = Arc::new(Shared::new());
    shared.fail("prior forwarding failure".into());
    let drained = Arc::new(AtomicBool::new(false));
    let worker_drained = Arc::clone(&drained);
    let worker = thread::spawn(move || {
        worker_drained.store(true, Ordering::Release);
        Ok(())
    });
    let mut ingress = Ingress {
        shared,
        worker: Some(worker),
        ipv6_worker: None,
    };

    assert_eq!(ingress.stop().unwrap_err(), "prior forwarding failure");
    assert!(drained.load(Ordering::Acquire));
    assert!(ingress.worker.is_none());
    ingress.stop().unwrap();
}

#[test]
fn finished_flows_reach_sqlite_through_the_sink_and_flush_waits_for_them() {
    let path = std::env::temp_dir().join(format!(
        "wpl-flow-sink-{}-{}.sqlite",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_file(&path);
    let (sink, events) = FlowSink::new(64);
    let recorder = crate::desktop_store::spawn_connection_recorder(path.clone(), events).unwrap();
    let stats = Arc::new(FlowStats::recording(
        Some("Test-Target".into()),
        Some(sink.clone()),
    ));
    let ok = stats.begin("tcp");
    ok.destination(SocketAddr::from(([192, 0, 2, 10], 443)));
    ok.selected("chain", "default_chain");
    ok.stage("relay");
    ok.tx(7);
    drop(ok);
    stats.begin("udp").failed();
    let still_active = stats.begin("tcp");
    assert!(sink.flush(Duration::from_secs(10)));
    let rows = crate::desktop_store::connection_records(&path, None, None, None, 50).unwrap();
    assert_eq!(rows["total"], 2, "only finished flows are persisted");
    assert_eq!(rows["failed_total"], 1);
    let completed = &rows["records"][1];
    assert_eq!(completed["destination"], "192.0.2.10:443");
    assert_eq!(completed["status"], "completed");
    assert_eq!(completed["target"], "Test-Target");
    assert_eq!(completed["tx_bytes"], 7);
    assert_eq!(rows["records"][0]["route"], "reject");
    assert_eq!(sink.dropped(), 0);
    drop(still_active);
    drop(stats);
    drop(sink);
    recorder.join().unwrap();
    assert_eq!(
        crate::desktop_store::connection_records(&path, None, None, None, 50).unwrap()["total"],
        3,
        "the recorder drains the queue before it exits"
    );
    let _ = std::fs::remove_file(path);
}

#[test]
fn dns_alias_ledger_states_reach_diagnostics_but_upstream_text_does_not() {
    assert!(
        dns_failure(
            "UDP",
            "durable DNS alias range exhausted; automatic reset is forbidden"
        )
        .starts_with("dns_alias_space_exhausted:")
    );
    assert!(
        dns_failure(
            "UDP",
            "DNS session alias capacity exhausted; restart session explicitly"
        )
        .starts_with("dns_alias_session_full:")
    );
    assert!(
        dns_failure(
            "TCP",
            "DNS alias ledger has an uncertain pending commit; manual recovery required"
        )
        .starts_with("dns_alias_ledger_pending:")
    );
    assert_eq!(
        dns_failure("TCP", "read DNS HTTPS body: name.example refused"),
        "managed TCP DNS answer failed"
    );
}

#[test]
fn a_quiet_connection_closes_at_the_configured_idle_deadline() {
    let (_client, ingress) = tcp_pair();
    let (upstream, _origin) = tcp_pair();
    let limits = crate::policy::Limits {
        max_tcp: 16,
        tcp_idle: Duration::from_millis(300),
        half_close: Duration::from_secs(60),
    };
    let shared = Shared::with_flows(FlowStats::new(), limits);
    let flow = shared.flows.begin("tcp");
    let started = Instant::now();
    let error = relay(ingress, upstream, &shared, &flow).unwrap_err();
    let elapsed = started.elapsed();
    assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    // The readiness wait never sleeps past the deadline.
    assert!(
        elapsed >= Duration::from_millis(300) && elapsed < Duration::from_secs(2),
        "{elapsed:?}"
    );
}

fn half_close_limits() -> crate::policy::Limits {
    crate::policy::Limits {
        max_tcp: 16,
        tcp_idle: Duration::from_secs(60),
        half_close: Duration::from_millis(300),
    }
}

#[test]
fn a_guest_slow_to_close_after_a_delivered_response_is_not_a_failure() {
    let (mut client, ingress) = tcp_pair();
    let (upstream, mut origin) = tcp_pair();
    // The origin answers and closes; the guest has everything in its own
    // buffer but keeps its side open past the half-close deadline.
    origin.write_all(b"whole response").unwrap();
    origin.shutdown(Shutdown::Write).unwrap();
    let shared = Shared::with_flows(FlowStats::new(), half_close_limits());
    let flow = shared.flows.begin("tcp");
    let ended = relay(ingress, upstream, &shared, &flow).unwrap();
    assert_eq!(ended, super::tcp::Ended::Closed);
    let mut response = Vec::new();
    client.read_to_end(&mut response).unwrap();
    assert_eq!(response, b"whole response");
}

#[test]
fn an_upload_cut_at_the_half_close_deadline_resets_the_origin() {
    let (client, ingress) = tcp_pair();
    let (upstream, mut origin) = tcp_pair();
    // The origin answers and closes its side, then stops reading; the guest
    // keeps uploading, so its data piles up in the relay until the deadline.
    origin.write_all(b"response").unwrap();
    origin.shutdown(Shutdown::Write).unwrap();
    let uploader = thread::spawn(move || {
        let mut client = client;
        let chunk = [7; 64 * 1024];
        while client.write_all(&chunk).is_ok() {}
    });
    let shared = Shared::with_flows(FlowStats::new(), half_close_limits());
    let flow = shared.flows.begin("tcp");
    let error = relay(ingress, upstream, &shared, &flow).unwrap_err();
    assert_eq!(error.to_string(), "TCP half-close deadline");
    // A clean end here would let the origin take the cut upload as whole.
    let mut buffer = [0; 64 * 1024];
    let error = loop {
        match origin.read(&mut buffer) {
            Ok(0) => panic!("the origin saw a clean end of a cut upload"),
            Ok(_) => {}
            Err(error) => break error,
        }
    };
    assert!(
        matches!(
            error.kind(),
            io::ErrorKind::ConnectionReset | io::ErrorKind::ConnectionAborted
        ),
        "{error:?}"
    );
    uploader.join().unwrap();
}

#[test]
fn an_origin_silent_after_the_guest_closed_is_still_a_failure() {
    let (mut client, ingress) = tcp_pair();
    let (upstream, _origin) = tcp_pair();
    // The guest sends its request and closes; the origin never answers.
    client.write_all(b"request").unwrap();
    client.shutdown(Shutdown::Write).unwrap();
    let shared = Shared::with_flows(FlowStats::new(), half_close_limits());
    let flow = shared.flows.begin("tcp");
    let error = relay(ingress, upstream, &shared, &flow).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    assert_eq!(error.to_string(), "TCP half-close deadline");
}

#[test]
fn a_guest_reset_ends_the_relay_without_a_failure() {
    let (client, ingress) = tcp_pair();
    let (upstream, mut origin) = tcp_pair();
    let shared = Arc::new(Shared::new());
    let flow = shared.flows.begin("tcp");
    let relay_shared = Arc::clone(&shared);
    let worker = thread::spawn(move || relay(ingress, upstream, &relay_shared, &flow));
    // The origin sends a response the guest never reads; the guest then
    // closes, which resets the connection because data is left unread.
    origin.write_all(&[7; 64 * 1024]).unwrap();
    thread::sleep(Duration::from_millis(200));
    drop(client);
    let ended = worker.join().unwrap().unwrap();
    assert_eq!(ended, super::tcp::Ended::ClientReset);
}

#[test]
fn a_cut_upstream_reaches_the_guest_as_a_reset_not_a_clean_end() {
    let (mut client, ingress) = tcp_pair();
    let (upstream, mut origin) = tcp_pair();
    let shared = Arc::new(Shared::new());
    let flow = shared.flows.begin("tcp");
    let relay_shared = Arc::clone(&shared);
    let worker = thread::spawn(move || relay(ingress, upstream, &relay_shared, &flow));
    origin.write_all(b"partial").unwrap();
    let mut received = [0; 7];
    client.read_exact(&mut received).unwrap();
    assert_eq!(&received, b"partial");
    // The origin side breaks mid-transfer.
    socket2::SockRef::from(&origin)
        .set_linger(Some(Duration::ZERO))
        .unwrap();
    drop(origin);
    assert!(worker.join().unwrap().is_err());
    // A clean end here would let the guest take the cut transfer as whole.
    let error = client.read(&mut [0; 16]).unwrap_err();
    assert!(
        matches!(
            error.kind(),
            io::ErrorKind::ConnectionReset | io::ErrorKind::ConnectionAborted
        ),
        "{error:?}"
    );
}

#[test]
fn an_upstream_reset_is_still_a_relay_error() {
    let (mut client, ingress) = tcp_pair();
    let (upstream, origin) = tcp_pair();
    let shared = Arc::new(Shared::new());
    let flow = shared.flows.begin("tcp");
    let relay_shared = Arc::clone(&shared);
    let worker = thread::spawn(move || relay(ingress, upstream, &relay_shared, &flow));
    // The guest sends a request the origin never reads; the origin then
    // closes with it unread, resetting the upstream side.
    client.write_all(&[7; 64 * 1024]).unwrap();
    thread::sleep(Duration::from_millis(200));
    drop(origin);
    let error = worker.join().unwrap().unwrap_err();
    assert!(
        matches!(
            error.kind(),
            io::ErrorKind::ConnectionReset | io::ErrorKind::ConnectionAborted
        ),
        "{error:?}"
    );
    drop(client);
}

#[test]
fn fake_addresses_route_by_name_and_unknown_ones_are_refused() {
    let guest = Ipv4Addr::new(172, 20, 0, 2);
    let plan = Plan {
        target: "test-distro".into(),
        isolated_vm: false,
        guest,
        ingress: SocketAddrV4::new(Ipv4Addr::new(172, 20, 0, 1), 18080),
        origins: Vec::new(),
        system_dns: Some(Ipv4Addr::new(10, 255, 255, 254)),
        cookie: 1,
        ipv6: None,
    };
    let runtime = crate::managed::Runtime::for_test(true);
    runtime.dns.set_fake_ip(true).unwrap();
    let fake = runtime.dns.assign_fake("media.example.com").unwrap();
    for protocol in ["tcp", "udp"] {
        assert_eq!(
            route_details(
                &plan,
                Some(&runtime),
                protocol,
                SocketAddrV4::new(fake, 443)
            ),
            Ok((Route::ChainName, "fake_ip"))
        );
    }
    // In the fake range but standing for no name: refused, never chained
    // or dialled as an address.
    let unknown = SocketAddrV4::new(Ipv4Addr::new(198, 19, 0, 9), 443);
    assert!(route_details(&plan, Some(&runtime), "tcp", unknown).is_err());
    // Port 53 to a fake address is still alternate plaintext DNS.
    assert!(route_details(&plan, Some(&runtime), "udp", SocketAddrV4::new(fake, 53)).is_err());
    // An ordinary address is unaffected.
    assert_eq!(
        route_details(
            &plan,
            Some(&runtime),
            "tcp",
            SocketAddrV4::new(Ipv4Addr::new(203, 0, 113, 9), 443)
        ),
        Ok((
            Route::Chain(SocketAddrV4::new(Ipv4Addr::new(203, 0, 113, 9), 443)),
            "default_chain"
        ))
    );
}

#[test]
fn vm_direct_gate_rejects_changed_endpoints_and_udp_after_close() {
    let runtime = crate::managed::Runtime::for_test_with_direct_ips(false, &["203.0.113.0/24"]);
    let mut plan = metadata_plan();
    plan.isolated_vm = true;
    plan.system_dns = Some("192.0.2.53".parse().unwrap());
    let white = "203.0.113.5:443".parse().unwrap();
    let normal: SocketAddrV4 = "93.184.216.34:443".parse().unwrap();
    let alias = runtime
        .dns
        .assign_alias("allowed.example", *normal.ip())
        .unwrap();
    let addressed = SocketAddrV4::new(alias, 443);
    assert!(vm_direct_allowed(Some(&runtime), addressed, normal));
    assert!(!vm_direct_allowed(Some(&runtime), addressed, white));
    assert!(!vm_direct_allowed(Some(&runtime), normal, normal));
    assert!(vm_direct_allowed(Some(&runtime), white, white));
    assert!(!vm_direct_allowed(
        Some(&runtime),
        white,
        "203.0.113.5:80".parse().unwrap()
    ));
    assert!(!vm_direct_allowed(None, white, white));
    assert_eq!(
        route(&plan, Some(&runtime), "udp", white),
        Ok(Route::Chain(white))
    );
    runtime.policy.stop_dialing();
    assert!(route(&plan, Some(&runtime), "udp", white).is_err());
    assert!(route(&plan, Some(&runtime), "udp", normal).is_err());
    assert_eq!(
        route(&plan, Some(&runtime), "tcp", white),
        Ok(Route::Direct(white))
    );
    assert!(route(&plan, Some(&runtime), "udp", "8.8.8.8:53".parse().unwrap()).is_err());
}

#[test]
fn docker_vm_never_dials_a_direct_ip_or_a_preexisting_alias() {
    let runtime = crate::managed::Runtime::for_test_with_direct_ips(false, &["203.0.113.0/24"]);
    let mut plan = metadata_plan();
    plan.isolated_vm = true;
    plan.system_dns = Some("192.0.2.53".parse().unwrap());
    let target: SocketAddrV4 = "203.0.113.5:443".parse().unwrap();
    let alias = runtime
        .dns
        .assign_alias("allowed.example", *target.ip())
        .unwrap();
    runtime
        .policy
        .restrict_vm_to_residential(Ipv4Addr::new(192, 0, 2, 11))
        .unwrap();
    for original in [target, SocketAddrV4::new(alias, 443)] {
        assert!(!vm_direct_allowed(Some(&runtime), original, target));
        assert_eq!(
            route(&plan, Some(&runtime), "tcp", original),
            Ok(Route::Chain(target))
        );
    }
    assert_eq!(
        route(
            &plan,
            Some(&runtime),
            "udp",
            "192.0.2.53:53".parse().unwrap()
        ),
        Ok(Route::Dns)
    );
    runtime.policy.stop_dialing();
    assert!(!vm_direct_allowed(Some(&runtime), target, target));
    assert!(route(&plan, Some(&runtime), "udp", target).is_err());
    assert!(route(&plan, Some(&runtime), "tcp", "8.8.8.8:53".parse().unwrap()).is_err());
}

#[test]
fn allowlisted_tcp_is_direct_but_udp_stays_on_the_residential_chain() {
    let plan = Plan {
        target: "test-distro".into(),
        isolated_vm: false,
        guest: Ipv4Addr::new(172, 20, 0, 2),
        ingress: SocketAddrV4::new(Ipv4Addr::new(172, 20, 0, 1), 18080),
        origins: Vec::new(),
        system_dns: Some(Ipv4Addr::new(10, 255, 255, 254)),
        cookie: 1,
        ipv6: None,
    };
    let runtime = crate::managed::Runtime::for_test_with_direct_ips(false, &["203.0.113.0/24"]);
    let stun = SocketAddrV4::new(Ipv4Addr::new(203, 0, 113, 7), 3478);
    assert_eq!(
        route_details(&plan, Some(&runtime), "tcp", stun),
        Ok((Route::Direct(stun), "ip_or_cidr"))
    );
    // UDP stays in the residential chain. An allowlisted STUN server must
    // never receive a socket sourced by Windows.
    assert_eq!(
        route_details(&plan, Some(&runtime), "udp", stun),
        Ok((Route::Chain(stun), "allowlist_udp"))
    );
    let other = SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 7), 3478);
    assert_eq!(
        route_details(&plan, Some(&runtime), "udp", other),
        Ok((Route::Chain(other), "default_chain"))
    );
    // A whitelisted domain's alias is resolved to the real address. TCP dials
    // that address directly, while UDP keeps the residential chain.
    let real = Ipv4Addr::new(203, 0, 113, 50);
    let alias = runtime
        .dns
        .assign_alias("stun.allowed.example", real)
        .unwrap();
    assert_ne!(alias, real);
    let addressed = SocketAddrV4::new(alias, 3478);
    let actual = SocketAddrV4::new(real, 3478);
    assert_eq!(
        route_details(&plan, Some(&runtime), "tcp", addressed),
        Ok((Route::Direct(actual), "domain_alias"))
    );
    assert_eq!(
        route_details(&plan, Some(&runtime), "udp", addressed),
        Ok((Route::Chain(actual), "allowlist_udp"))
    );
}

/// Until `shared` is stopped, as an ingress half with nothing to do.
fn idle_until_stopped(shared: &Shared) -> Result<(), String> {
    while !shared.is_stopping() {
        thread::sleep(Duration::from_millis(1));
    }
    Ok(())
}

#[test]
fn either_ingress_half_failing_stops_the_other_and_its_error_is_returned() {
    let shared = Shared::new();
    let result = run_halves(
        || shared.request_stop(),
        || idle_until_stopped(&shared),
        || Err("udp half failed".into()),
    );
    assert_eq!(result.unwrap_err(), "udp half failed");
    assert!(shared.is_stopping());

    let shared = Shared::new();
    let result = run_halves(
        || shared.request_stop(),
        || Err("accept half failed".into()),
        || idle_until_stopped(&shared),
    );
    assert_eq!(result.unwrap_err(), "accept half failed");

    // A panicking accept half is an error for the worker, not a hang.
    let shared = Shared::new();
    let result = run_halves(
        || shared.request_stop(),
        || -> Result<(), String> { panic!("test accept half panic") },
        || idle_until_stopped(&shared),
    );
    assert_eq!(result.unwrap_err(), "TCP accept worker panicked");
}

#[test]
fn a_connection_is_accepted_while_the_udp_half_is_stuck() {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let address = listener.local_addr().unwrap();
    let plan = Arc::new(Plan {
        target: "test-distro".into(),
        isolated_vm: false,
        guest: Ipv4Addr::LOCALHOST,
        ingress: SocketAddrV4::new(Ipv4Addr::LOCALHOST, 18080),
        origins: Vec::new(),
        system_dns: None,
        cookie: 1,
        ipv6: None,
    });
    let shared = Arc::new(Shared::new());
    let (unstick, stuck) = std::sync::mpsc::channel::<()>();
    let (shared_ref, plan_ref, listener_ref) = (&shared, &plan, &listener);
    thread::scope(|scope| {
        let worker = scope.spawn(move || {
            run_halves(
                || shared_ref.request_stop(),
                || accept_tcp(plan_ref, listener_ref, shared_ref, None),
                // Stuck, as on a metadata lookup that does not come back.
                move || {
                    let _ = stuck.recv();
                    Ok(())
                },
            )
        });
        let _client = TcpStream::connect(address).unwrap();
        // Admitted: its forwarding worker ran and, with no metadata bridge
        // in this test, failed its lookup.
        let deadline = Instant::now() + Duration::from_secs(5);
        while !lock(&shared.counters)
            .last_error
            .as_deref()
            .is_some_and(|error| error.contains("query_transport_closed"))
        {
            assert!(
                Instant::now() < deadline,
                "the connection waited behind the stuck UDP half"
            );
            thread::sleep(Duration::from_millis(10));
        }
        drop(unstick);
        assert_eq!(worker.join().unwrap(), Ok(()));
    });
    assert!(shared.is_stopping());
}

/// Run the real accept, relay, lookup and stop paths with loopback origins.
/// No guest setup or port custodian is started. Keep both flows active at
/// stop, including when a previous forwarding failure has to be reported.
#[test]
fn repeated_live_tcp_udp_shutdown_releases_every_owner() {
    use crate::query_bridge::{BatchOrigins, LookupBatch};
    let cycles = std::env::var("WSL_PROXY_TEST_CYCLES")
        .ok()
        .and_then(|n| n.parse::<u32>().ok())
        .unwrap_or(8);
    assert!((1..=1000).contains(&cycles));
    let timeout = Some(Duration::from_secs(4));
    let addr = (Ipv4Addr::LOCALHOST, 0);
    let socket = || {
        let s = UdpSocket::bind(addr).unwrap();
        s.set_read_timeout(timeout).unwrap();
        s
    };
    let tcp_origin = crate::loopback::Server::start(|mut peer| {
        let mut bytes = [0; 4];
        peer.read_exact(&mut bytes).unwrap();
        peer.write_all(&bytes).unwrap();
        // Keep the origin alive until stop interrupts the relay.
        match peer.read(&mut bytes) {
            Ok(0) => (),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::ConnectionReset | io::ErrorKind::ConnectionAborted
                ) => {}
            other => panic!("origin did not close: {other:?}"),
        }
    });
    let udp_origin = socket();
    let SocketAddr::V4(udp_target) = udp_origin.local_addr().unwrap() else {
        unreachable!()
    };
    let tcp_target = tcp_origin.address();
    for round in 0..cycles {
        let listener = TcpListener::bind(addr).unwrap();
        listener.set_nonblocking(true).unwrap();
        let SocketAddr::V4(tcp_addr) = listener.local_addr().unwrap() else {
            unreachable!()
        };
        let udp = socket();
        let udp_addr = udp.local_addr().unwrap();
        udp.set_nonblocking(true).unwrap();
        let plan = Arc::new(Plan {
            guest: Ipv4Addr::LOCALHOST,
            ingress: tcp_addr,
            origins: vec![tcp_target, udp_target],
            ..metadata_plan()
        });
        let shared = Arc::new(Shared::new());
        let life = Arc::downgrade(&shared);
        let queue_owner = Arc::new(());
        let queues = Arc::downgrade(&queue_owner);
        let fixture = |origin: SocketAddrV4| {
            let owner = queue_owner.clone();
            move |batch: LookupBatch| {
                let _keep = &owner;
                Ok(BatchOrigins {
                    origins: vec![Some(origin.into()); batch.len()],
                    kernel_read_us: 0,
                    decode_lookup_us: 0,
                })
            }
        };
        *lock(&shared.bridge) = Some(MetadataLanes::fixture(
            fixture(tcp_target),
            fixture(udp_target),
        ));
        drop(queue_owner);
        let state = shared.clone();
        let worker = thread::spawn(move || run(plan, listener, udp, state, None));
        let mut ingress = Ingress {
            shared,
            worker: Some(worker),
            ipv6_worker: None,
        };
        let mut client = TcpStream::connect(tcp_addr).unwrap();
        client.set_read_timeout(timeout).unwrap();
        let payload = round.to_be_bytes();
        client.write_all(&payload).unwrap();
        let mut bytes = [0; 4];
        client.read_exact(&mut bytes).unwrap();
        assert_eq!(bytes, payload);
        let guest = socket();
        guest.send_to(&payload, udp_addr).unwrap();
        let (n, peer) = udp_origin.recv_from(&mut bytes).unwrap();
        assert_eq!(&bytes[..n], payload);
        udp_origin.send_to(&bytes, peer).unwrap();
        assert_eq!(guest.recv(&mut bytes).unwrap(), 4);
        assert_eq!(bytes, payload);
        let report = ingress.diagnostics();
        assert_eq!(report["active_tcp"], 1);
        assert_eq!(report["connections"]["active"].as_array().unwrap().len(), 2);
        for protocol in ["tcp", "udp"] {
            assert_eq!(report["metadata_lanes"][protocol]["queue_depth"], 0);
        }
        if round % 2 == 0 {
            ingress
                .shared
                .record_failure("simulated forwarding failure".to_owned());
            assert_eq!(ingress.stop().unwrap_err(), "simulated forwarding failure");
        } else {
            ingress.stop().unwrap();
        }
        assert!(ingress.worker.is_none());
        assert!(queues.upgrade().is_none());
        let stopped = ingress.diagnostics();
        assert_eq!(stopped["active_tcp"], 0);
        assert_eq!(stopped["active_dns_udp"], 0);
        assert!(
            stopped["connections"]["active"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        assert!(stopped["metadata_lanes"].is_null());
        ingress.stop().unwrap();
        drop(ingress);
        assert!(life.upgrade().is_none());
        drop(client);
        drop(guest);
        // The UDP listener must already be reusable, even on the error path.
        drop(UdpSocket::bind(udp_addr).unwrap());
        if (round + 1) % 10 == 0 {
            println!("INGRESS_CYCLE {}", round + 1);
            // The isolated Windows sampler acknowledges each snapshot before
            // this process allocates sockets for the next iteration.
            if std::env::var_os("WSL_PROXY_TEST_SAMPLE").is_some() {
                std::io::stdout().flush().unwrap();
                let mut line = String::new();
                std::io::stdin().read_line(&mut line).unwrap();
                assert_eq!(line.trim(), "continue");
            }
        }
    }
}
