//! A single exact reply-tuple query per flow. Never scan, cache, or delete
//! a guest connection. Reject stale session marks and non-default zones.
use crate::{Network, Result, check};
use serde_json::{Value, json};
use std::{
    io,
    mem::size_of,
    net::{Ipv4Addr, SocketAddrV4},
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
};

fn attr(out: &mut Vec<u8>, kind: u16, data: &[u8]) {
    out.extend(((4 + data.len()) as u16).to_ne_bytes());
    out.extend(kind.to_ne_bytes());
    out.extend(data);
    out.resize(out.len().next_multiple_of(4), 0);
}
fn get(mut data: &[u8], kind: u16) -> Result<Option<&[u8]>> {
    let mut found = None;
    while !data.is_empty() {
        check(data.len() >= 4)?;
        let n = u16::from_ne_bytes([data[0], data[1]]) as usize;
        let k = u16::from_ne_bytes([data[2], data[3]]) & 0x3fff;
        check(n >= 4 && n.next_multiple_of(4) <= data.len())?;
        if k == kind {
            check(found.replace(&data[4..n]).is_none())?
        }
        data = &data[n.next_multiple_of(4)..];
    }
    Ok(found)
}
fn need(data: &[u8], k: u16) -> Result<&[u8]> {
    get(data, k)?.ok_or_else(|| "missing netlink field".into())
}
fn zone(data: &[u8], k: u16) -> Result<bool> {
    Ok(get(data, k)?.is_none_or(|z| z == [0, 0]))
}
fn be(b: &[u8]) -> Result<u32> {
    Ok(u32::from_be_bytes(b.try_into()?))
}
type Tuple = (u8, SocketAddrV4, SocketAddrV4);
fn parse(t: &[u8]) -> Result<Tuple> {
    let ips = need(t, 1)?;
    let proto = need(t, 2)?;
    let ip = |k| -> Result<Ipv4Addr> { Ok(Ipv4Addr::from(be(need(ips, k)?)?)) };
    let port = |k| -> Result<u16> { Ok(u16::from_be_bytes(need(proto, k)?.try_into()?)) };
    let [p] = need(proto, 1)? else {
        return Err("protocol".into());
    };
    Ok((
        *p,
        SocketAddrV4::new(ip(1)?, port(2)?),
        SocketAddrV4::new(ip(2)?, port(3)?),
    ))
}
fn encode((proto, from, to): Tuple) -> Vec<u8> {
    let mut ip = vec![];
    let mut l4 = vec![];
    let mut t = vec![];
    attr(&mut ip, 1, &from.ip().octets());
    attr(&mut ip, 2, &to.ip().octets());
    attr(&mut l4, 1, &[proto]);
    attr(&mut l4, 2, &from.port().to_be_bytes());
    attr(&mut l4, 3, &to.port().to_be_bytes());
    attr(&mut t, 0x8001, &ip);
    attr(&mut t, 0x8002, &l4);
    t
}

fn origin(body: &[u8], reply: Tuple, mark: u32, bridges: bool) -> Result<Value> {
    check(body.starts_with(&[2, 0, 0, 0]))?;
    let data = &body[4..];
    let orig = need(data, 1)?;
    let rev = need(data, 2)?;
    let (proto, src, dst) = parse(orig)?;
    if parse(rev)? != reply
        || proto != reply.0
        || src.port() == 0
        || dst.port() == 0
        || dst == reply.1
        || !zone(data, 18)?
        || !zone(orig, 3)?
        || !zone(rev, 3)?
        || get(data, 8)?.map(be).transpose()? != Some(mark)
        || !crate::firewall::accepts_source(*reply.2.ip(), *src.ip(), be(need(data, 3)?)?, bridges)
        || need(data, 12)?.len() != 4
    {
        return Ok(Value::Null);
    }
    Ok(json!(dst))
}

pub fn lookup(net: &Network, mark: u32, queries: &Value, bridges: bool) -> Result<Value> {
    let requests = queries.as_array().ok_or("queries")?;
    check((1..=16).contains(&requests.len()))?;
    // SAFETY: the descriptor is owned here. All kernel address and message
    // buffers below have their exact initialized sizes passed to libc.
    let fd = unsafe {
        libc::socket(
            libc::AF_NETLINK,
            libc::SOCK_RAW | libc::SOCK_CLOEXEC,
            libc::NETLINK_NETFILTER,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error().into());
    }
    let socket = unsafe { OwnedFd::from_raw_fd(fd) };
    let s = socket.as_raw_fd();
    let mut kernel: libc::sockaddr_nl = unsafe { std::mem::zeroed() };
    kernel.nl_family = libc::AF_NETLINK as _;
    let mut addr = kernel;
    let mut sz = size_of::<libc::sockaddr_nl>() as u32;
    unsafe {
        check(libc::bind(s, (&raw const kernel).cast(), sz) == 0)?;
        check(libc::getsockname(s, (&raw mut addr).cast(), &mut sz) == 0)?;
    }
    let mut results = vec![];
    let mut buf = [0; 16384];
    for (index, q) in requests.iter().enumerate() {
        let seq = index as u32 + 1;
        let proto = match q[0].as_str() {
            Some("tcp") => 6,
            Some("udp") => 17,
            _ => return Err("protocol".into()),
        };
        let peer: SocketAddrV4 = q[1].as_str().ok_or("peer")?.parse()?;
        check(*peer.ip() == net.guest && peer.port() != 0)?;
        let reply = (proto, SocketAddrV4::new(net.host, net.port), peer);
        let mut req = vec![0; 4];
        req.extend(0x101u16.to_ne_bytes());
        req.extend(5u16.to_ne_bytes());
        req.extend(seq.to_ne_bytes());
        req.extend(addr.nl_pid.to_ne_bytes());
        req.extend([2, 0, 0, 0]);
        attr(&mut req, 0x8002, &encode(reply));
        let len = req.len();
        req[..4].copy_from_slice(&(len as u32).to_ne_bytes());
        let n = unsafe {
            libc::sendto(
                s,
                req.as_ptr().cast(),
                len,
                0,
                (&raw const kernel).cast(),
                sz,
            )
        };
        check(n == len as isize)?;
        let mut result = None;
        'ack: loop {
            let mut p = libc::pollfd {
                fd: s,
                events: libc::POLLIN,
                revents: 0,
            };
            let mut sender = kernel;
            let n = unsafe {
                check(libc::poll(&mut p, 1, 2000) == 1)?;
                libc::recvfrom(
                    s,
                    buf.as_mut_ptr().cast(),
                    buf.len(),
                    libc::MSG_TRUNC,
                    (&raw mut sender).cast(),
                    &mut sz,
                )
            };
            check(n > 0 && n as usize <= buf.len() && sender.nl_pid == 0 && sender.nl_groups == 0)?;
            let mut msg = &buf[..n as usize];
            while !msg.is_empty() {
                check(msg.len() >= 16)?;
                let u32at = |i: usize| u32::from_ne_bytes(msg[i..i + 4].try_into().unwrap());
                let len = u32at(0) as usize;
                check(
                    len >= 20
                        && len.next_multiple_of(4) <= msg.len()
                        && u32at(8) == seq
                        && u32at(12) == addr.nl_pid
                        && msg[6] & 16 == 0,
                )?;
                match u16::from_ne_bytes([msg[4], msg[5]]) {
                    2 => {
                        check(len.next_multiple_of(4) == msg.len())?;
                        let err = u32at(16) as i32;
                        if err == -libc::ENOENT && result.is_none() {
                            result = Some(Value::Null)
                        } else {
                            check(err == 0 && result.is_some())?
                        }
                        break 'ack;
                    }
                    0x100 => {
                        check(result.is_none())?;
                        result = Some(origin(&msg[16..len], reply, mark, bridges)?);
                    }
                    _ => return Err("invalid conntrack response".into()),
                }
                msg = &msg[len.next_multiple_of(4)..];
            }
        }
        results.push(result.ok_or("no answer")?);
    }
    Ok(Value::Array(results))
}
