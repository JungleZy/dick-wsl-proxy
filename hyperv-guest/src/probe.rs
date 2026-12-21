//! Runs as an unprivileged, short-lived subprocess. Only fixed probe types
//! are accepted. No proxy variables or account data are inherited.
use crate::{Network, Result, check};
use serde_json::Value;
use std::{
    io::{Read, Write},
    net::{Ipv4Addr, SocketAddr, SocketAddrV4, TcpStream, ToSocketAddrs, UdpSocket},
    process::{Command, Stdio},
    time::Duration,
};
const WAIT: Duration = Duration::from_secs(5);
fn resolve(host: &str, port: u16) -> Result<SocketAddr> {
    (host, port)
        .to_socket_addrs()?
        .find(SocketAddr::is_ipv4)
        .ok_or_else(|| "address".into())
}

fn dns(name: &str, tcp: bool) -> Result<String> {
    let suffix = if tcp {
        "-tcp.example.com"
    } else {
        "-udp.example.com"
    };
    check(
        name.strip_prefix("wpl-")
            .and_then(|x| x.strip_suffix(suffix))
            .is_some_and(|s| s.len() == 8 && s.bytes().all(|b| b.is_ascii_hexdigit())),
    )?;
    let mut packet = vec![0, 0, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0];
    getrandom::fill(&mut packet[..2]).map_err(|_| "random")?;
    for part in name.split('.') {
        packet.push(part.len() as u8);
        packet.extend(part.as_bytes())
    }
    packet.extend([0, 0, 1, 0, 1]);
    let peer = "192.0.2.53:53".parse::<SocketAddr>()?;
    let mut data = vec![0; 65535];
    if tcp {
        let mut s = TcpStream::connect_timeout(&peer, WAIT)?;
        s.set_read_timeout(Some(Duration::from_secs(16)))?;
        s.write_all(&(packet.len() as u16).to_be_bytes())?;
        s.write_all(&packet)?;
        let mut len = [0; 2];
        s.read_exact(&mut len)?;
        data.truncate(u16::from_be_bytes(len) as usize);
        s.read_exact(&mut data)?;
    } else {
        let s = UdpSocket::bind("0.0.0.0:0")?;
        s.connect(peer)?;
        s.set_read_timeout(Some(Duration::from_secs(16)))?;
        s.send(&packet)?;
        let n = s.recv(&mut data)?;
        data.truncate(n);
    }
    check(
        data.len() >= packet.len()
            && data[..2] == packet[..2]
            && data[2] & 128 != 0
            && matches!(data[3] & 15, 0 | 3)
            && data[4..6] == [0, 1]
            && data[12..packet.len()].eq_ignore_ascii_case(&packet[12..]),
    )?;
    Ok("ok".into())
}

fn https(host: &str, exit: bool) -> Result<String> {
    check(
        !host.is_empty()
            && host.len() <= 253
            && !host.starts_with('-')
            && host
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.')),
    )?;
    let request = match (host, exit) {
        (_, false) => "HEAD /",
        ("my.ippure.com", true) => "GET /v1/info",
        ("api.ipify.org", true) => "GET /?format=json",
        _ => return Err("exit host".into()),
    };
    let peer = resolve(host, 443)?;
    // Use Ubuntu's certificate store and OpenSSL binary. Supplying the
    // resolved peer explicitly keeps DNS and the reported endpoint paired.
    let mut child = Command::new("/usr/bin/openssl")
        .args([
            "s_client",
            "-quiet",
            "-ignore_unexpected_eof",
            "-verify_return_error",
            "-verify_hostname",
            host,
            "-servername",
            host,
            "-connect",
            &peer.to_string(),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    child.stdin.take().unwrap().write_all(
        format!("{request} HTTP/1.0\r\nHost: {host}\r\nConnection: close\r\n\r\n").as_bytes(),
    )?;
    let mut bytes = Vec::new();
    child
        .stdout
        .take()
        .unwrap()
        .take(65537)
        .read_to_end(&mut bytes)?;
    if bytes.len() > 65536 {
        let _ = child.kill();
    }
    check(child.wait()?.success() && bytes.len() <= 65536)?;
    let text = std::str::from_utf8(&bytes)?;
    let (head, body) = text.split_once("\r\n\r\n").ok_or("http")?;
    let status = head
        .split_whitespace()
        .nth(1)
        .ok_or("status")?
        .parse::<u16>()?;
    let ip = peer.ip();
    if !exit {
        return Ok(format!("{ip} {status}"));
    }
    check(status == 200)?;
    let value: Value = serde_json::from_str(body)?;
    let address = value["ip"]
        .as_str()
        .ok_or("exit address")?
        .parse::<Ipv4Addr>()?;
    Ok(format!("{ip} {address}"))
}
fn request() -> Result<[u8; 20]> {
    let mut data = [0; 20];
    data[..8].copy_from_slice(&[0, 1, 0, 0, 0x21, 0x12, 0xa4, 0x42]);
    getrandom::fill(&mut data[8..]).map_err(|_| "random")?;
    Ok(data)
}
fn udp(peer: SocketAddr, packet: &[u8], timeout: Duration) -> Result<Vec<u8>> {
    let s = UdpSocket::bind("0.0.0.0:0")?;
    s.connect(peer)?;
    s.set_read_timeout(Some(timeout))?;
    s.send(packet)?;
    let mut data = vec![0; 2048];
    let n = s.recv(&mut data)?;
    data.truncate(n);
    Ok(data)
}
fn stun() -> Result<String> {
    let peer = resolve("stun.cloudflare.com", 3478)?;
    let packet = request()?;
    let data = udp(peer, &packet, WAIT)?;
    check(
        data.len() >= 20
            && data[..2] == [1, 1]
            && u16::from_be_bytes([data[2], data[3]]) as usize == data.len() - 20
            && data[4..20] == packet[4..],
    )?;
    let mut i = 20;
    while i + 4 <= data.len() {
        let n = u16::from_be_bytes([data[i + 2], data[i + 3]]) as usize;
        check(i + 4 + n <= data.len())?;
        if data[i..i + 2] == [0, 32] && n == 8 && data[i + 4..i + 6] == [0, 1] {
            let addr =
                Ipv4Addr::from(u32::from_be_bytes(data[i + 8..i + 12].try_into()?) ^ 0x2112a442);
            return Ok(format!("{} {addr}", peer.ip()));
        }
        i += 4 + n.next_multiple_of(4)
    }
    Err("no mapping".into())
}
pub fn probe(net: &Network, action: &str, arg: &str) -> Result<String> {
    match action {
        "dns_tcp" | "dns_udp" => dns(arg, action == "dns_tcp"),
        "https" | "exit" => https(arg, action == "exit"),
        "stun" => stun(),
        "raw_tcp" | "raw_udp" | "witness_tcp" | "witness_udp" | "alt_dns" => {
            let tcp = action.ends_with("tcp");
            let peer = if action.starts_with("witness") {
                SocketAddrV4::new(net.host, net.port + 1)
            } else if action == "alt_dns" {
                "192.0.2.54:53".parse()?
            } else {
                let ip = arg.parse::<Ipv4Addr>()?;
                check(
                    !ip.is_private()
                        && !ip.is_loopback()
                        && !ip.is_multicast()
                        && !ip.is_link_local()
                        && !ip.is_unspecified()
                        && !ip.is_broadcast(),
                )?;
                SocketAddrV4::new(ip, if tcp { 443 } else { 3478 })
            };
            let timeout = Duration::from_secs(2);
            let reached = if tcp {
                TcpStream::connect_timeout(&peer.into(), timeout).is_ok()
            } else {
                let stun = request()?;
                udp(
                    peer.into(),
                    if action == "raw_udp" {
                        &stun
                    } else {
                        b"hv-check"
                    },
                    timeout,
                )
                .is_ok()
            };
            Ok(if reached { "reached" } else { "blocked" }.into())
        }
        _ => Err("probe".into()),
    }
}
