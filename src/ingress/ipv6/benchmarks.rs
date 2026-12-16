//! Run with `cargo test --release --locked --bin wsl-proxyctl ingress::ipv6::benchmarks -- --ignored --nocapture --test-threads=1`.
//! Only loopback sockets and an in-process lookup fixture. No WSL, DNS or remote proxy.
use super::super::{UDP_BATCH, metadata_lane::MetadataLanes};
use super::tests::{direct_flow, plan, v6};
use super::*;
use crate::query_bridge::BatchOrigins;
use std::net::Ipv6Addr;
use std::sync::mpsc;

const TIMEOUT: Duration = Duration::from_secs(3);

fn socket() -> UdpSocket {
    let socket = UdpSocket::bind((Ipv6Addr::LOCALHOST, 0)).unwrap();
    socket.set_read_timeout(Some(TIMEOUT)).unwrap();
    socket
}

fn report(case: &str, packets: usize, mut samples: Vec<Duration>, aggregate_only: bool) {
    samples.sort_unstable();
    let micros = |percent: usize| {
        samples[(samples.len() * percent).div_ceil(100) - 1].as_nanos() as f64 / 1000.0
    };
    println!(
        "INGRESS_BENCH {}",
        serde_json::json!({
            "case": case, "packets": packets, "samples": samples.len(),
            "stats": if aggregate_only {"aggregate"} else {"current"},
            "p50_us": micros(50), "p95_us": micros(95),
        })
    );
}

#[test]
#[ignore = "loopback benchmark, run alone in release mode"]
fn udp_forwarding() {
    udp_cases(false);
}

fn configure(shared: &Shared, aggregate_only: bool) {
    if aggregate_only {
        lock(&shared.timing).aggregate_only = true;
        lock(&shared.bridge).as_mut().unwrap().aggregate_only();
    }
}

fn udp_cases(aggregate_only: bool) {
    for count in [1, UDP_BATCH, 4 * UDP_BATCH] {
        let plan = plan();
        let shared = Arc::new(Shared::new());
        let runtime = crate::managed::Runtime::for_test(false);
        let ingress = socket();
        let upstream = socket();
        ingress.set_nonblocking(true).unwrap();
        let target: SocketAddrV6 = "[2001:db8::9]:443".parse().unwrap();
        let mut flows = BTreeMap::new();
        let mut guests = Vec::new();
        for _ in 0..count {
            let guest = socket();
            let peer = v6(&guest);
            // A connected loopback socket stands in for each established chain.
            let mut flow = direct_flow(&shared, peer, &upstream);
            flow.chained = true;
            flow.origin = target;
            flow.socket.set_nonblocking(true).unwrap();
            flows.insert(peer, flow);
            guests.push(guest);
        }
        *lock(&shared.bridge) = Some(MetadataLanes::udp_fixture(move |keys| {
            assert_eq!(keys.len(), count.min(UDP_BATCH));
            Ok(BatchOrigins {
                origins: vec![Some(target.into()); keys.len()],
                kernel_read_us: 0,
                decode_lookup_us: 0,
            })
        }));
        configure(&shared, aggregate_only);
        let mut batch = UdpBatch::new();
        let mut setups = ChainSetups::new();
        let mut requests = Vec::new();
        let mut replies = Vec::new();
        // Time just the two relay passes. Verify every 64-byte datagram
        // outside the measured regions, including its round and peer.
        for round in 0..520u32 {
            let packet = |index: usize| {
                let mut buf = [index as u8; 64];
                buf[..4].copy_from_slice(&round.to_le_bytes());
                buf
            };
            for (i, guest) in guests.iter().enumerate() {
                guest.send_to(&packet(i), v6(&ingress)).unwrap();
            }
            let start = Instant::now();
            for _ in 0..count.div_ceil(UDP_BATCH) {
                assert!(
                    receive_udp(
                        &plan,
                        &mut batch,
                        &ingress,
                        &shared,
                        Some(&runtime),
                        &mut flows,
                        &mut setups
                    )
                    .unwrap()
                );
            }
            let sent = start.elapsed();
            for _ in 0..count {
                let mut buf = [0; 64];
                let (size, from) = upstream.recv_from(&mut buf).unwrap();
                assert_eq!(size, buf.len());
                upstream.send_to(&buf, from).unwrap();
            }
            let start = Instant::now();
            for _ in 0..count.div_ceil(UDP_BATCH) {
                assert!(collect_udp(
                    &plan,
                    &mut batch,
                    &ingress,
                    &shared,
                    Some(&runtime),
                    &mut flows
                ));
            }
            let received = start.elapsed();
            for (i, guest) in guests.iter().enumerate() {
                let mut buf = [0; 64];
                assert_eq!(guest.recv(&mut buf).unwrap(), buf.len());
                assert_eq!(buf, packet(i));
            }
            if round >= 20 {
                requests.push(sent);
                replies.push(received);
            }
        }
        let timing = lock(&shared.timing).snapshot();
        let expected = (2 * count * 520) as u64;
        assert_eq!(timing["query"]["count"], expected);
        assert_eq!(
            timing["udp"]["total"]["count"],
            if aggregate_only { 0 } else { expected }
        );
        report("udp_send", count, requests, aggregate_only);
        report("udp_reply", count, replies, aggregate_only);
    }
}

#[test]
#[ignore = "loopback benchmark, run alone in release mode"]
fn tcp_lookup_during_udp_stall() {
    let plan = plan();
    let listener = TcpListener::bind((Ipv6Addr::LOCALHOST, 0)).unwrap();
    let address = listener.local_addr().unwrap();
    let ingress = socket();
    let udp = v6(&ingress);
    let guest = socket();
    let shared = Arc::new(Shared::new());
    let (entered, started) = mpsc::channel();
    let (observed, lookup) = mpsc::channel();
    *lock(&shared.bridge) = Some(MetadataLanes::fixture(
        move |_| {
            observed.send(Instant::now()).unwrap();
            Err("query_transport_test".into())
        },
        move |_| {
            entered.send(()).unwrap();
            thread::sleep(Duration::from_millis(100));
            Err("query_transport_test".into())
        },
    ));
    let state = shared.clone();
    let worker = thread::spawn(move || run(plan, listener, ingress, state, None));
    let mut samples = Vec::new();
    for round in 0..22 {
        guest.send_to(b"test", udp).unwrap();
        started.recv_timeout(TIMEOUT).unwrap();
        let start = Instant::now();
        let client = TcpStream::connect(address).unwrap();
        let elapsed = lookup.recv_timeout(TIMEOUT).unwrap().duration_since(start);
        drop(client);
        if round >= 2 {
            samples.push(elapsed);
        }
    }
    shared.request_stop();
    worker.join().unwrap().unwrap();
    report("tcp_lookup_during_100ms_udp", 1, samples, false);
}

// Measure one synchronous TCP lookup and a loopback dial separately. The
// address returned by the fixture is checked, never dialled. Only the timing
// wrapper around the dial changes. No remote handshake or payload is timed.
fn tcp_cases(aggregate_only: bool) {
    let plan = plan();
    let shared = Shared::new();
    let target: SocketAddrV6 = "[2001:db8::9]:443".parse().unwrap();
    let peer: SocketAddrV6 = "[::1]:40000".parse().unwrap();
    *lock(&shared.bridge) = Some(MetadataLanes::fixture(
        move |keys| {
            assert_eq!(keys.len(), 1);
            Ok(BatchOrigins {
                origins: vec![Some(target.into())],
                kernel_read_us: 0,
                decode_lookup_us: 0,
            })
        },
        |_| panic!("unexpected datagram"),
    ));
    configure(&shared, aggregate_only);
    let listener = TcpListener::bind((Ipv6Addr::LOCALHOST, 0)).unwrap();
    let addr = listener.local_addr().unwrap();
    let connect = || TcpStream::connect(addr).map_err(|e| e.to_string());
    let mut lookup = Vec::new();
    let mut setup = Vec::new();
    for round in 0..520 {
        let start = Instant::now();
        let origin = destination_v6(&plan, "tcp", peer, &shared).unwrap();
        let elapsed = start.elapsed();
        assert_eq!(origin, target);
        let start = Instant::now();
        let client = if aggregate_only {
            connect()
        } else {
            shared.tcp_setup.measure(connect)
        }
        .unwrap();
        let connected = start.elapsed();
        let _server = listener.accept().unwrap();
        // Do not accumulate ephemeral ports in TIME_WAIT across benchmark rounds.
        socket2::SockRef::from(&client)
            .set_linger(Some(Duration::ZERO))
            .unwrap();
        drop(client);
        if round >= 20 {
            lookup.push(elapsed);
            setup.push(connected);
        }
    }
    let timing = lock(&shared.timing).snapshot();
    let expected = if aggregate_only { 0 } else { 520 };
    assert_eq!(timing["query"]["count"], 520);
    assert_eq!(timing["tcp"]["total"]["count"], expected);
    assert_eq!(shared.tcp_setup.snapshot()["attempts"], expected);
    report("tcp_lookup", 1, lookup, aggregate_only);
    report("tcp_connect", 1, setup, aggregate_only);
}

/// Use a single release binary and reverse the order in each successive pair.
#[test]
#[ignore = "paired loopback benchmark, run alone in release mode"]
fn stats_overhead() {
    for pair in 0..10 {
        for aggregate_only in [pair % 2 == 0, pair % 2 != 0] {
            tcp_cases(aggregate_only);
            udp_cases(aggregate_only);
        }
    }
}
