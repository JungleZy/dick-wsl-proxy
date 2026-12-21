//! Windows-only lab relay. A received tuple goes to the controller on stdio.
//! No guest-selected address is ever dialled, even after a successful lookup.
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, TcpListener, TcpStream, UdpSocket};
use std::sync::Mutex;
use std::thread;
use std::time::Duration;

const HOST: Ipv4Addr = Ipv4Addr::new(10, 203, 254, 1);
const GUEST: Ipv4Addr = Ipv4Addr::new(10, 203, 254, 2);
const WAIT: Duration = Duration::from_secs(3);
static CONSOLE: Mutex<()> = Mutex::new(());

fn target(proto: &str, reply: &str) -> Option<u8> {
    match (proto, reply) {
        ("tcp", "198.51.100.21:18081") | ("udp", "198.51.100.22:18082") => Some(b'E'),
        ("tcp" | "udp", "192.0.2.53:53") => Some(b'D'),
        _ => None,
    }
}

fn classify(proto: &str, port: u16) -> Option<u8> {
    let _lock = CONSOLE.lock().ok()?;
    println!("LOOKUP {proto} {port}");
    io::stdout().flush().ok()?;
    let mut line = String::new();
    io::stdin().read_line(&mut line).ok()?;
    target(proto, line.trim())
}

// Length-prefixed echo and DNS over TCP. UDP preserves message boundaries.
fn receive(s: &mut TcpStream) -> io::Result<Vec<u8>> {
    let mut header = [0; 2];
    s.read_exact(&mut header)?;
    let size = u16::from_be_bytes(header) as usize;
    if size == 0 || size > 2048 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut msg = vec![0; size];
    s.read_exact(&mut msg)?;
    Ok(msg)
}

fn send(s: &mut TcpStream, data: &[u8]) -> io::Result<()> {
    s.write_all(&(data.len() as u16).to_be_bytes())?;
    s.write_all(data)
}

fn reply(kind: u8, payload: &[u8], origin: SocketAddrV4, tcp: bool) -> io::Result<Vec<u8>> {
    let mut msg = vec![kind];
    msg.extend_from_slice(payload);
    if tcp {
        let mut s = TcpStream::connect_timeout(&origin.into(), WAIT)?;
        s.set_read_timeout(Some(WAIT))?;
        send(&mut s, &msg)?;
        receive(&mut s)
    } else {
        let s = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))?;
        s.connect(origin)?;
        s.set_read_timeout(Some(WAIT))?;
        s.send(&msg)?;
        let mut buf = [0; 2048];
        let len = s.recv(&mut buf)?;
        Ok(buf[..len].to_vec())
    }
}

fn forward(
    proto: &str,
    peer: SocketAddr,
    data: &[u8],
    origin: SocketAddrV4,
    witness: bool,
) -> io::Result<Vec<u8>> {
    if witness {
        println!("WITNESS {proto} {}", peer.port());
        io::stdout().flush()?;
        return Ok([b"lab:".as_slice(), data].concat());
    }
    let kind = classify(proto, peer.port()).ok_or(io::ErrorKind::PermissionDenied)?;
    reply(kind, data, origin, proto == "tcp")
}

fn main() -> io::Result<()> {
    let args: Vec<_> = std::env::args().collect();
    let (addr, guest, port, witness) = match args[1].as_str() {
        "relay" => (HOST, GUEST, 46739, false),
        "witness" => (HOST, GUEST, 46740, true),
        "loopback" => (Ipv4Addr::LOCALHOST, Ipv4Addr::LOCALHOST, 0, false),
        _ => return Err(io::ErrorKind::InvalidInput.into()),
    };
    let origin = SocketAddrV4::new(Ipv4Addr::LOCALHOST, args[2].parse().unwrap());
    let tcp = TcpListener::bind((addr, port))?;
    let bound = tcp.local_addr()?;
    let udp = UdpSocket::bind(bound)?;
    println!("READY {}", bound.port());
    io::stdout().flush()?;
    thread::spawn(move || {
        let mut buf = [0; 2048];
        while let Ok((len, peer)) = udp.recv_from(&mut buf) {
            if peer.ip() == guest
                && let Ok(msg) = forward("udp", peer, &buf[..len], origin, witness)
            {
                let _ = udp.send_to(&msg, peer);
            }
        }
    });
    for item in tcp.incoming() {
        let mut s = item?;
        let peer = s.peer_addr()?;
        if peer.ip() != guest {
            continue;
        }
        thread::spawn(move || {
            let _ = s.set_read_timeout(Some(Duration::from_secs(30)));
            let _ = s.set_write_timeout(Some(WAIT));
            while let Ok(payload) = receive(&mut s) {
                let Ok(data) = forward("tcp", peer, &payload, origin, witness) else {
                    break;
                };
                if send(&mut s, &data).is_err() {
                    break;
                }
            }
        });
    }
    Ok(())
}

#[test]
fn only_the_three_fixtures_are_reachable() {
    assert_eq!(target("udp", "192.0.2.53:53"), Some(b'D'));
    assert_eq!(target("tcp", "192.0.2.53:53"), Some(b'D'));
    assert_eq!(target("udp", "198.51.100.22:18082"), Some(b'E'));
    assert_eq!(target("tcp", "198.51.100.21:18081"), Some(b'E'));
    assert_eq!(target("udp", "198.51.100.21:18081"), None);
    assert_eq!(target("tcp", "10.203.254.1:46739"), None);
    assert_eq!(target("tcp", "127.0.0.1:80"), None);
    assert_eq!(target("tcp", "-"), None);
}
