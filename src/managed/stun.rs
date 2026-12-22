//! A private residential probe, separate from ordinary UDP flows.
use super::Runtime;
use std::{
    net::{Ipv4Addr, SocketAddrV4},
    time::Duration,
};

pub(super) fn verified(
    expected: Option<Ipv4Addr>,
    observe: impl FnOnce() -> Option<Ipv4Addr>,
) -> bool {
    expected.is_none_or(|ip| observe() == Some(ip))
}

pub(crate) fn mapped_address(runtime: &Runtime) -> Option<Ipv4Addr> {
    const HOST: &str = "stun.cloudflare.com";
    if runtime.policy.allows_domain(HOST) {
        return None;
    }
    let peer = runtime
        .dns
        .resolve_ipv4(HOST)
        .ok()?
        .into_iter()
        .map(|ip| SocketAddrV4::new(ip, 3478))
        .find(|addr| {
            !runtime.policy.allows_ip(*addr.ip()) && !runtime.policy.is_reserved_endpoint(*addr)
        })?;
    // Only this fixed probe can use the residential association before
    // the gate opens. No application payload is sent on it.
    let relay = runtime.policy.chain_udp(peer).ok()?;
    exchange(relay)
}

fn exchange(relay: crate::policy::UdpChain) -> Option<Ipv4Addr> {
    // Normal forwarding polls nonblocking sockets. This private probe waits
    // on its own worker, so the read timeout must actually take effect.
    relay.set_nonblocking(false).ok()?;
    relay.set_read_timeout(Some(Duration::from_secs(3))).ok()?;
    let mut request = [0u8; 20];
    request[1] = 1;
    request[4..8].copy_from_slice(&0x2112a442u32.to_be_bytes());
    request[8..].copy_from_slice(&uuid::Uuid::new_v4().as_bytes()[..12]);
    let mut reply = [0u8; 2048];
    for _ in 0..2 {
        relay.send(&request).ok()?;
        if let Ok(n) = relay.recv(&mut reply)
            && let Some(ip) = mapped(&request, &reply[..n])
        {
            return Some(ip);
        }
    }
    None
}

fn mapped(request: &[u8; 20], reply: &[u8]) -> Option<Ipv4Addr> {
    if reply.len() < 20
        || reply[..2] != [1, 1]
        || reply[4..20] != request[4..]
        || usize::from(u16::from_be_bytes([reply[2], reply[3]])) + 20 != reply.len()
    {
        return None;
    }
    let mut tail = &reply[20..];
    while tail.len() >= 4 {
        let len = usize::from(u16::from_be_bytes([tail[2], tail[3]]));
        let value = tail.get(4..4 + len)?;
        if tail[..2] == [0, 32] && len == 8 && value[..2] == [0, 1] {
            return Some(Ipv4Addr::from(
                u32::from_be_bytes(value[4..8].try_into().ok()?) ^ 0x2112a442,
            ));
        }
        tail = tail.get(4 + len.next_multiple_of(4)..)?;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn strict_udp_requires_the_exact_authenticated_exit() {
        let expected = Some(Ipv4Addr::new(192, 0, 2, 10));
        assert!(!verified(expected, || None));
        assert!(!verified(expected, || Some(Ipv4Addr::new(192, 0, 2, 11))));
        assert!(verified(expected, || expected));
        assert!(verified(None, || panic!("legacy association only")));
    }

    #[test]
    fn a_nonblocking_chain_waits_for_a_delayed_datagram() {
        use std::net::{TcpListener, TcpStream, UdpSocket};
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let control = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let _peer = listener.accept().unwrap();
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        let proxy = UdpSocket::bind("127.0.0.1:0").unwrap();
        socket.connect(proxy.local_addr().unwrap()).unwrap();
        socket.set_nonblocking(true).unwrap();
        proxy
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let chain =
            crate::policy::UdpChain::for_test(socket, "192.0.2.5:3478".parse().unwrap(), control);
        let ip = Ipv4Addr::new(192, 0, 2, 8);
        let worker = std::thread::spawn(move || {
            let mut buf = [0; 128];
            let (n, client) = proxy.recv_from(&mut buf).unwrap();
            assert_eq!(n, 30);
            let mut reply = buf[..n].to_vec();
            reply[10..14].copy_from_slice(&[1, 1, 0, 12]);
            reply.extend([0, 32, 0, 8, 0, 1, 0, 0]);
            reply.extend((u32::from(ip) ^ 0x2112a442).to_be_bytes());
            std::thread::sleep(Duration::from_millis(40));
            proxy.send_to(&reply, client).unwrap();
        });
        assert_eq!(exchange(chain), Some(ip));
        worker.join().unwrap();
    }

    #[test]
    fn udp_requires_an_exact_transaction_and_complete_mapping() {
        let req = [6; 20];
        let mut reply = req.to_vec();
        reply[..4].copy_from_slice(&[1, 1, 0, 12]);
        reply.extend([0, 32, 0, 8, 0, 1, 0, 0]);
        let ip = Ipv4Addr::new(192, 0, 2, 5);
        reply.extend((u32::from(ip) ^ 0x2112a442).to_be_bytes());
        assert_eq!(mapped(&req, &reply), Some(ip));
        assert!(mapped(&[7; 20], &reply).is_none());
        for n in 0..reply.len() {
            assert!(mapped(&req, &reply[..n]).is_none());
        }
        reply[23] = 32;
        assert!(mapped(&req, &reply).is_none());
    }
}
