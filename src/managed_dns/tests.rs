// Managed DNS wire, alias, ledger, and transport tests.
use super::ledger::read_alias_highwater;
use super::wire::{FORMERR, REFUSED, SERVFAIL, a_address, put_name, word};
use super::*;
use std::fs;
use std::io::{self, BufRead, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::thread;

fn query(host: &str) -> Vec<u8> {
    let mut wire = vec![0, 7, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0];
    put_name(&mut wire, host);
    wire.extend_from_slice(&[0, 1, 0, 1]);
    wire
}

fn response(query_wire: &[u8], ip: Ipv4Addr) -> Vec<u8> {
    let mut wire = query_wire.to_vec();
    wire[2..4].copy_from_slice(&0x81a0u16.to_be_bytes());
    wire[6..8].copy_from_slice(&1u16.to_be_bytes());
    wire.extend_from_slice(&[0xc0, 12, 0, 1, 0, 1, 0, 0, 0, 60, 0, 4]);
    wire.extend_from_slice(&ip.octets());
    wire
}

fn resolve(
    query_wire: &[u8],
    upstream: Result<Vec<u8>, String>,
    direct: bool,
    aliases: &Mutex<Aliases>,
) -> Result<Vec<u8>, String> {
    let query = Message::query(query_wire)?;
    let upstream = upstream?;
    let answer = Message::response(&upstream, &query)?;
    finish_answer(&query, &upstream, &answer, direct, aliases, MAX_DNS)
}

#[test]
fn shared_true_ip_does_not_grant_other_names() {
    let aliases = Mutex::new(Aliases::default());
    let true_ip = Ipv4Addr::new(93, 184, 216, 34);
    let white = query("allowed.example");
    let other = query("other.example");
    let rewritten = resolve(&white, Ok(response(&white, true_ip)), true, &aliases).unwrap();
    let parsed = Message::parse(&rewritten).unwrap();
    let alias = a_address(&rewritten, &parsed.answers[0]).unwrap();
    assert!(reserved(alias));
    assert_eq!(parsed.flags & 0x20, 0);
    let ordinary = resolve(&other, Ok(response(&other, true_ip)), false, &aliases).unwrap();
    let parsed = Message::parse(&ordinary).unwrap();
    assert_eq!(a_address(&ordinary, &parsed.answers[0]).unwrap(), true_ip);
    let table = aliases.lock().unwrap();
    assert_eq!(table.lookup(true_ip, Instant::now()).unwrap(), None);
    assert_eq!(table.lookup(alias, Instant::now()).unwrap(), Some(true_ip));
    assert!(table.live.contains_key("allowed.example"));
}

#[test]
fn compressed_cname_is_flattened_without_lending_alias_to_shared_owner() {
    let wire = query("allowed.example");
    let mut upstream = wire.clone();
    upstream[2..4].copy_from_slice(&0x81a0u16.to_be_bytes());
    upstream[6..8].copy_from_slice(&2u16.to_be_bytes());
    upstream.extend_from_slice(&[0xc0, 12, 0, 5, 0, 1, 0, 0, 0, 20]);
    let mut canonical = Vec::new();
    put_name(&mut canonical, "shared.cdn.example");
    upstream.extend_from_slice(&(canonical.len() as u16).to_be_bytes());
    let canonical_at = upstream.len() as u16;
    upstream.extend_from_slice(&canonical);
    upstream.extend_from_slice(&(0xc000 | canonical_at).to_be_bytes());
    upstream.extend_from_slice(&[0, 1, 0, 1, 0, 0, 0, 60, 0, 4, 1, 1, 1, 1]);
    let aliases = Mutex::new(Aliases::default());
    let result = resolve(&wire, Ok(upstream), true, &aliases).unwrap();
    let parsed = Message::parse(&result).unwrap();
    assert_eq!(parsed.answers.len(), 1);
    assert_eq!(parsed.answers[0].name, "allowed.example");
    assert_eq!(parsed.answers[0].kind, 1);
    assert_eq!(parsed.answers[0].ttl, 0);
    assert!(reserved(a_address(&result, &parsed.answers[0]).unwrap()));
    assert!(
        !aliases
            .lock()
            .unwrap()
            .live
            .contains_key("shared.cdn.example")
    );
}

#[test]
fn additional_records_cannot_create_or_borrow_alias_grants() {
    let aliases = Mutex::new(Aliases::default());
    let wire = query("allowed.example");
    let mut upstream = response(&wire, Ipv4Addr::new(1, 1, 1, 1));
    upstream[11] = 1;
    put_name(&mut upstream, "unrelated.example");
    upstream.extend_from_slice(&[0, 1, 0, 1, 0, 0, 0, 60, 0, 4, 8, 8, 8, 8]);
    let result = resolve(&wire, Ok(upstream.clone()), true, &aliases).unwrap();
    assert_eq!(word(&result, 10).unwrap(), 0);
    assert_eq!(aliases.lock().unwrap().entries.len(), 1);
    let length = upstream.len();
    upstream[length - 4..].copy_from_slice(&[198, 18, 0, 1]);
    assert!(resolve(&wire, Ok(upstream), false, &aliases).is_err());
}

#[test]
fn alias_capacity_is_atomic_and_aaaa_never_gets_an_alias() {
    let mut table = Aliases::default();
    let now = Instant::now();
    for offset in 0..MAX_ALIASES {
        table.entries.insert(
            Ipv4Addr::from(ALIAS_START + offset as u32),
            Alias {
                real: Ipv4Addr::new(1, 1, 1, 1),
                expires: now + Duration::from_secs(60),
            },
        );
    }
    assert!(
        table
            .assign("full.example", &[Ipv4Addr::new(8, 8, 8, 8)], 60, now)
            .is_err()
    );
    assert!(table.live.is_empty());
    let mut wire = query("ipv6.example");
    let length = wire.len();
    wire[length - 4..length - 2].copy_from_slice(&28u16.to_be_bytes());
    assert_eq!(Message::query(&wire).unwrap().question.kind, 28);
}

#[test]
fn ordinary_in_questions_and_dnssec_pass_through_without_aliases() {
    let aliases = Mutex::new(Aliases::default());
    for kind in [2u16, 15, 16, 28, 33, 65] {
        let mut wire = query("_service.example");
        let length = wire.len();
        wire[length - 4..length - 2].copy_from_slice(&kind.to_be_bytes());
        let mut upstream = wire.clone();
        upstream[2..4].copy_from_slice(&0x8180u16.to_be_bytes());
        assert_eq!(
            resolve(&wire, Ok(upstream.clone()), false, &aliases).unwrap(),
            upstream
        );
    }
    let mut wire = query("allowed.example");
    wire[11] = 1;
    wire.extend_from_slice(&[0, 0, 41, 16, 0, 0, 0, 0x80, 0, 0, 0]);
    assert!(Message::query(&wire).unwrap().dnssec);
    assert!(aliases.lock().unwrap().entries.is_empty());
    let table = aliases.lock().unwrap();
    assert!(!table.ledger.path.as_ref().unwrap().exists());
    assert!(
        !table
            .ledger
            .path
            .as_ref()
            .unwrap()
            .parent()
            .unwrap()
            .exists()
    );
}

#[test]
fn udp_truncation_can_retry_full_answer_over_tcp_without_grant_leaks() {
    let aliases = Mutex::new(Aliases::default());
    let wire = query("many.example");
    let query = Message::query(&wire).unwrap();
    let mut upstream = wire.clone();
    upstream[2..4].copy_from_slice(&0x8180u16.to_be_bytes());
    upstream[6..8].copy_from_slice(&32u16.to_be_bytes());
    for last in 1..=32u8 {
        upstream.extend_from_slice(&[0xc0, 12, 0, 1, 0, 1, 0, 0, 0, 60, 0, 4, 1, 1, 1, last]);
    }
    let response = Message::response(&upstream, &query).unwrap();
    let udp = finish_answer(&query, &upstream, &response, true, &aliases, query.udp_size).unwrap();
    assert_ne!(word(&udp, 2).unwrap() & 0x0200, 0);
    assert!(aliases.lock().unwrap().entries.is_empty());
    let tcp = finish_answer(&query, &upstream, &response, true, &aliases, MAX_DNS).unwrap();
    assert_eq!(word(&tcp, 2).unwrap() & 0x0200, 0);
    assert_eq!(word(&tcp, 6).unwrap(), 32);
    assert_eq!(aliases.lock().unwrap().entries.len(), 32);
}

#[test]
fn https_ipv4_hints_cannot_borrow_a_reserved_alias() {
    let mut wire = query("other.example");
    let length = wire.len();
    wire[length - 4..length - 2].copy_from_slice(&65u16.to_be_bytes());
    let mut upstream = wire.clone();
    upstream[2..4].copy_from_slice(&0x8180u16.to_be_bytes());
    upstream[7] = 1;
    upstream.extend_from_slice(&[0xc0, 12, 0, 65, 0, 1, 0, 0, 0, 60, 0, 11]);
    upstream.extend_from_slice(&[0, 1, 0, 0, 4, 0, 4, 198, 18, 0, 1]);
    let parsed = Message::query(&wire).unwrap();
    assert!(Message::response(&upstream, &parsed).is_err());
}

#[test]
fn mapped_aaaa_cannot_borrow_a_reserved_alias() {
    let mut wire = query("other.example");
    let length = wire.len();
    wire[length - 4..length - 2].copy_from_slice(&28u16.to_be_bytes());
    let mut upstream = wire.clone();
    upstream[2..4].copy_from_slice(&0x8180u16.to_be_bytes());
    upstream[7] = 1;
    upstream.extend_from_slice(&[0xc0, 12, 0, 28, 0, 1, 0, 0, 0, 60, 0, 16]);
    upstream.extend_from_slice(&Ipv4Addr::new(198, 18, 0, 1).to_ipv6_mapped().octets());
    let parsed = Message::query(&wire).unwrap();
    assert!(Message::response(&upstream, &parsed).is_err());
}

#[test]
fn https_ipv6_hints_cannot_borrow_a_reserved_alias() {
    let mut wire = query("other.example");
    let length = wire.len();
    wire[length - 4..length - 2].copy_from_slice(&65u16.to_be_bytes());
    let mut upstream = wire.clone();
    upstream[2..4].copy_from_slice(&0x8180u16.to_be_bytes());
    upstream[7] = 1;
    upstream.extend_from_slice(&[0xc0, 12, 0, 65, 0, 1, 0, 0, 0, 60, 0, 23]);
    upstream.extend_from_slice(&[0, 1, 0, 0, 6, 0, 16]);
    upstream.extend_from_slice(&Ipv4Addr::new(198, 18, 0, 1).to_ipv6_mapped().octets());
    let parsed = Message::query(&wire).unwrap();
    assert!(Message::response(&upstream, &parsed).is_err());
}

#[test]
fn aliases_never_cross_names_and_reclaim_same_pair_after_expiry() {
    let mut table = Aliases::default();
    let now = Instant::now();
    let ip = Ipv4Addr::new(1, 1, 1, 1);
    let first = table.assign("first.example", &[ip], 1, now).unwrap()[0];
    let second = table.assign("second.example", &[ip], 60, now).unwrap()[0];
    assert_ne!(first, second);
    assert!(table.lookup(first, now + Duration::from_secs(2)).is_err());
    let renewed = table
        .assign("first.example", &[ip], 60, now + Duration::from_secs(2))
        .unwrap()[0];
    assert_eq!(first, renewed);
    assert_eq!(
        table.lookup(first, now + Duration::from_secs(2)).unwrap(),
        Some(ip)
    );
    assert!(table.lookup(Ipv4Addr::new(198, 19, 255, 254), now).is_err());
}

#[test]
fn upstream_errors_and_reserved_injections_fail_closed() {
    let aliases = Mutex::new(Aliases::default());
    let wire = query("other.example");
    assert!(resolve(&wire, Err("upstream unavailable".into()), false, &aliases).is_err());
    assert!(
        resolve(
            &wire,
            Ok(response(&wire, Ipv4Addr::new(198, 18, 0, 1))),
            false,
            &aliases
        )
        .is_err()
    );
    assert!(aliases.lock().unwrap().entries.is_empty());
}

#[test]
fn malformed_question_response_edns_and_compression_are_rejected() {
    let wire = query("allowed.example");
    let parsed = Message::query(&wire).unwrap();
    let mut answer = response(&wire, Ipv4Addr::new(1, 1, 1, 1));
    answer[1] ^= 1;
    assert!(Message::response(&answer, &parsed).is_err());
    let mut trailing = wire.clone();
    trailing.push(0);
    assert!(Message::query(&trailing).is_err());
    let mut edns = wire.clone();
    edns[11] = 1;
    edns.extend_from_slice(&[0, 0, 41, 16, 0, 0, 0, 0, 0, 0, 4, 0, 1, 0, 8]);
    assert!(Message::query(&edns).is_err());
    let mut loop_wire = wire;
    loop_wire[12..14].copy_from_slice(&[0xc0, 12]);
    assert!(Message::query(&loop_wire).is_err());
}

#[test]
fn https_requires_dns_content_type_and_unambiguous_bounded_framing() {
    let body = query("test.example");
    let mut http = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/dns-message\r\nContent-Length: {}\r\n\r\n",
        body.len()
    )
    .into_bytes();
    http.extend_from_slice(&body);
    assert_eq!(read_http(&mut io::Cursor::new(http)).unwrap().body, body);
    assert!(read_http(&mut io::Cursor::new(b"HTTP/1.1 503 Error\r\n\r\n")).is_err());
    assert!(
        read_http(&mut io::Cursor::new(
            b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: 12\r\n\r\n012345678901"
        ))
        .is_err()
    );
    assert!(read_http(&mut io::Cursor::new(b"HTTP/1.1 200 OK\r\nContent-Type: application/dns-message\r\nContent-Length: 999999\r\n\r\n")).is_err());
}

#[test]
fn chunked_https_bodies_join_and_stop_at_their_own_end() {
    let body = query("test.example");
    let (head, tail) = body.split_at(5);
    let response = |headers: &str, chunks: &[u8]| {
        let mut http =
            format!("HTTP/1.1 200 OK\r\nContent-Type: application/dns-message\r\n{headers}\r\n")
                .into_bytes();
        http.extend_from_slice(chunks);
        http
    };
    let chunks = |end: &[u8]| {
        let mut bytes = format!("{:x}\r\n", head.len()).into_bytes();
        bytes.extend_from_slice(head);
        bytes.extend_from_slice(format!("\r\n{:X}\r\n", tail.len()).as_bytes());
        bytes.extend_from_slice(tail);
        bytes.extend_from_slice(end);
        bytes
    };

    // Two chunks make one body; the next response on a kept-alive connection
    // is left unread.
    let mut next = chunks(b"\r\n0\r\n\r\n");
    next.extend_from_slice(b"HTTP/1.1 200 OK");
    let mut reader = io::Cursor::new(response("Transfer-Encoding: chunked\r\n", &next));
    let reply = read_http(&mut reader).unwrap();
    assert_eq!(reply.body, body);
    assert!(reply.keep_alive);
    let mut rest = String::new();
    reader.read_to_string(&mut rest).unwrap();
    assert_eq!(rest, "HTTP/1.1 200 OK");

    let complete = chunks(b"\r\n0\r\n\r\n");
    for (headers, chunks) in [
        // Two framings for one body.
        (
            "Transfer-Encoding: chunked\r\nContent-Length: 12\r\n",
            complete.clone(),
        ),
        ("Transfer-Encoding: gzip, chunked\r\n", complete.clone()),
        (
            "Transfer-Encoding: chunked\r\nTransfer-Encoding: chunked\r\n",
            complete.clone(),
        ),
        // No framing at all.
        ("", complete.clone()),
        // A trailer could restate the content type or length.
        (
            "Transfer-Encoding: chunked\r\n",
            chunks(b"\r\n0\r\nContent-Type: text/html\r\n\r\n"),
        ),
        // The chunk data must end with CRLF.
        ("Transfer-Encoding: chunked\r\n", chunks(b"XX0\r\n\r\n")),
        // Chunk sizes are bare hex: no extensions, no sign, at most 8 digits.
        (
            "Transfer-Encoding: chunked\r\n",
            b"5;ext=1\r\nhello\r\n0\r\n\r\n".to_vec(),
        ),
        ("Transfer-Encoding: chunked\r\n", b"\r\n".to_vec()),
        (
            "Transfer-Encoding: chunked\r\n",
            b"000000001\r\nx\r\n0\r\n\r\n".to_vec(),
        ),
        // Larger than one DNS message.
        ("Transfer-Encoding: chunked\r\n", b"10000\r\n".to_vec()),
        // A complete but too short body.
        (
            "Transfer-Encoding: chunked\r\n",
            b"3\r\nabc\r\n0\r\n\r\n".to_vec(),
        ),
        // Cut off before the last chunk.
        ("Transfer-Encoding: chunked\r\n", chunks(b"\r\n")),
    ] {
        assert!(
            read_http(&mut io::Cursor::new(response(headers, &chunks))).is_err(),
            "{headers:?} {:?}",
            String::from_utf8_lossy(&chunks)
        );
    }
}

#[test]
fn only_an_http11_response_without_close_keeps_the_connection() {
    let body = query("test.example");
    let reply = |status: &str, extra: &str| {
        let mut http = format!(
            "{status}\r\nContent-Type: application/dns-message\r\n{extra}Content-Length: {}\r\n\r\n",
            body.len()
        )
        .into_bytes();
        http.extend_from_slice(&body);
        read_http(&mut io::Cursor::new(http)).unwrap().keep_alive
    };
    assert!(reply("HTTP/1.1 200 OK", ""));
    assert!(reply("HTTP/1.1 200 OK", "Connection: keep-alive\r\n"));
    assert!(!reply("HTTP/1.1 200 OK", "Connection: close\r\n"));
    assert!(!reply(
        "HTTP/1.1 200 OK",
        "Connection: Keep-Alive, Close\r\n"
    ));
    assert!(!reply("HTTP/1.0 200 OK", ""));
}

#[test]
fn one_connection_carries_consecutive_queries_with_exact_framing() {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let address = listener.local_addr().unwrap();
    let first = query("one.example");
    let second = query("two.example");
    let answers = [first.clone(), second.clone()];
    let server = thread::spawn(move || {
        let (socket, _) = listener.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let mut reader = io::BufReader::new(socket);
        for answer in answers {
            let mut length = 0;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if line == "\r\n" {
                    break;
                }
                if let Some(value) = line.strip_prefix("Content-Length: ") {
                    length = value.trim().parse().unwrap();
                }
                assert!(!line.to_ascii_lowercase().starts_with("connection: close"));
            }
            let mut request = vec![0; length];
            reader.read_exact(&mut request).unwrap();
            let mut reply = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/dns-message\r\nContent-Length: {}\r\n\r\n",
                answer.len()
            )
            .into_bytes();
            reply.extend_from_slice(&answer);
            reader.get_mut().write_all(&reply).unwrap();
        }
    });
    let socket = TcpStream::connect(address).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    let mut reader = io::BufReader::new(socket);
    for expected in [first, second] {
        let response = super::http::post_query(&mut reader, "dns.example", &expected).unwrap();
        assert_eq!(response.body, expected);
        assert!(response.keep_alive);
        assert!(reader.buffer().is_empty());
    }
    server.join().unwrap();
}

#[test]
fn idle_upstreams_expire_and_stay_bounded() {
    let pool = IdlePool::new();
    let start = Instant::now();
    assert_eq!(pool.take(start), None);
    for index in 0..MAX_IDLE_UPSTREAMS + 2 {
        pool.put(index, start);
    }
    // The newest kept connection comes back first; extras beyond the cap were dropped.
    assert_eq!(
        pool.take(start),
        Some((MAX_IDLE_UPSTREAMS - 1, Duration::ZERO))
    );
    // It reports how long it was idle.
    assert_eq!(
        pool.take(start + Duration::from_secs(3)),
        Some((MAX_IDLE_UPSTREAMS - 2, Duration::from_secs(3)))
    );
    pool.put(99, start);
    assert_eq!(pool.take(start + UPSTREAM_IDLE), None);
}

#[test]
fn actual_tls_boundary_rejects_a_plaintext_dns_https_impostor() {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let address = listener.local_addr().unwrap();
    let server = thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut hello = [0; 4096];
        let received = socket.read(&mut hello).unwrap();
        assert!(
            received > 0 && hello[0] == 22,
            "client must send a TLS handshake, not HTTP/DNS plaintext"
        );
        let _ = socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 12\r\n\r\n012345678901");
    });
    let connector = TlsConnector::builder().build().unwrap();
    let socket = TcpStream::connect(address).unwrap();
    let stream = DeadlineStream {
        socket,
        deadline: Instant::now() + Duration::from_secs(2),
    };
    assert!(connector.connect("dns.google", stream).is_err());
    server.join().unwrap();
}

fn write_highwater(path: &Path, high: u32) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut bytes = *b"WDA1\0\0\0\0";
    bytes[4..].copy_from_slice(&high.to_be_bytes());
    fs::write(path, bytes).unwrap();
}

#[test]
fn durable_aliases_do_not_reuse_old_session_or_crash_reserved_numbers() {
    let owner = AliasLedger::default();
    let path = owner.path.as_ref().unwrap().clone();
    let now = Instant::now();
    let mut first = Aliases {
        ledger: AliasLedger::at(path.clone()),
        ..Aliases::default()
    };
    let old = first
        .assign("first.example", &[Ipv4Addr::new(1, 1, 1, 1)], 60, now)
        .unwrap()[0];
    assert_eq!(read_alias_highwater(&path).unwrap(), ALIAS_BLOCK);
    assert_eq!(
        first
            .assign("first.example", &[Ipv4Addr::new(1, 1, 1, 1)], 60, now)
            .unwrap()[0],
        old
    );
    assert_eq!(read_alias_highwater(&path).unwrap(), ALIAS_BLOCK);
    assert_eq!(
        first.lookup(old, now).unwrap(),
        Some(Ipv4Addr::new(1, 1, 1, 1))
    );
    drop(first);
    let mut second = Aliases {
        ledger: AliasLedger::at(path.clone()),
        ..Aliases::default()
    };
    let new = second
        .assign("second.example", &[Ipv4Addr::new(8, 8, 8, 8)], 60, now)
        .unwrap()[0];
    assert_eq!(u32::from(new), u32::from(old) + ALIAS_BLOCK);
    assert!(second.lookup(old, now).is_err());
    assert_eq!(
        second.lookup(new, now).unwrap(),
        Some(Ipv4Addr::new(8, 8, 8, 8))
    );
    assert_eq!(read_alias_highwater(&path).unwrap(), 2 * ALIAS_BLOCK);
}

#[test]
fn durable_aliases_reuse_the_same_name_and_ip_after_a_new_session() {
    let owner = AliasLedger::default();
    let path = owner.path.as_ref().unwrap().clone();
    let now = Instant::now();
    let ip = Ipv4Addr::new(1, 1, 1, 1);
    let mut first = Aliases {
        ledger: AliasLedger::at(path.clone()),
        ..Aliases::default()
    };
    let old = first.assign("same.example", &[ip], 1, now).unwrap()[0];
    assert_eq!(read_alias_highwater(&path).unwrap(), ALIAS_BLOCK);
    drop(first);

    let mut second = Aliases {
        ledger: AliasLedger::at(path.clone()),
        ..Aliases::default()
    };
    let reused = second
        .assign("same.example", &[ip], 60, now + Duration::from_secs(2))
        .unwrap()[0];
    assert_eq!(reused, old);
    assert_eq!(read_alias_highwater(&path).unwrap(), ALIAS_BLOCK);
}

#[test]
fn durable_alias_exhaustion_is_atomic_and_never_resets() {
    let owner = AliasLedger::default();
    let path = owner.path.as_ref().unwrap().clone();
    write_highwater(&path, ALIAS_SPACE - 1);
    let mut ledger = AliasLedger::at(path.clone());
    assert!(ledger.allocate(2).is_err());
    assert_eq!(read_alias_highwater(&path).unwrap(), ALIAS_SPACE - 1);
    assert_eq!(
        ledger.allocate(1).unwrap(),
        vec![Ipv4Addr::new(198, 19, 255, 254)]
    );
    assert_eq!(read_alias_highwater(&path).unwrap(), ALIAS_SPACE);
    assert!(AliasLedger::at(path.clone()).allocate(1).is_err());
    assert_eq!(read_alias_highwater(&path).unwrap(), ALIAS_SPACE);
}

#[test]
fn explicit_idle_reset_removes_the_ledger_including_an_uncertain_commit() {
    let owner = AliasLedger::default();
    let path = owner.path.as_ref().unwrap().clone();
    write_highwater(&path, ALIAS_BLOCK);
    fs::write(path.with_extension("map"), b"WDM1").unwrap();
    AliasLedger::reset_at(&path).unwrap();
    assert!(!path.exists());
    assert!(!path.with_extension("map").exists());

    // An uncertain commit still blocks allocation; the confirmed reset clears it.
    write_highwater(&path, ALIAS_BLOCK);
    fs::write(path.with_extension("pending"), b"uncertain").unwrap();
    assert!(AliasLedger::at(path.clone()).allocate(1).is_err());
    AliasLedger::reset_at(&path).unwrap();
    assert!(!path.exists());
    assert!(!path.with_extension("pending").exists());
    assert!(AliasLedger::at(path.clone()).allocate(1).is_ok());

    // A pending commit that is not a regular file is never deleted.
    write_highwater(&path, ALIAS_BLOCK);
    fs::create_dir(path.with_extension("pending")).unwrap();
    assert!(AliasLedger::reset_at(&path).is_err());
    assert!(path.with_extension("pending").is_dir());
    assert!(
        path.exists(),
        "nothing is deleted when one entry is foreign"
    );
    fs::remove_dir(path.with_extension("pending")).unwrap();
}

#[test]
fn corrupt_or_uncertain_ledger_and_file_errors_fail_closed() {
    let owner = AliasLedger::default();
    let path = owner.path.as_ref().unwrap().clone();
    write_highwater(&path, 32);
    fs::write(&path, b"corrupt").unwrap();
    assert!(AliasLedger::at(path.clone()).allocate(1).is_err());
    assert_eq!(fs::read(&path).unwrap(), b"corrupt");
    write_highwater(&path, 32);
    fs::write(path.with_extension("pending"), b"uncertain").unwrap();
    assert!(AliasLedger::at(path.clone()).allocate(1).is_err());
    assert_eq!(read_alias_highwater(&path).unwrap(), 32);
    let invalid_parent = path.parent().unwrap().join("not-a-directory");
    fs::write(&invalid_parent, b"file").unwrap();
    let mut table = Aliases {
        ledger: AliasLedger::at(invalid_parent.join("dns-alias.highwater")),
        ..Aliases::default()
    };
    assert!(
        table
            .assign(
                "blocked.example",
                &[Ipv4Addr::new(1, 1, 1, 1)],
                60,
                Instant::now()
            )
            .is_err()
    );
    assert!(table.entries.is_empty());
    assert!(table.live.is_empty());
}

#[test]
fn synthetic_wire_ttl_zero_does_not_shorten_authenticated_session_grant() {
    let aliases = Mutex::new(Aliases::default());
    let wire = query("allowed.example");
    let real = Ipv4Addr::new(1, 1, 1, 1);
    let result = resolve(&wire, Ok(response(&wire, real)), true, &aliases).unwrap();
    let parsed = Message::parse(&result).unwrap();
    assert_eq!(parsed.answers[0].ttl, 0);
    let alias = a_address(&result, &parsed.answers[0]).unwrap();
    let now = Instant::now();
    let table = aliases.lock().unwrap();
    assert_eq!(
        table.lookup(alias, now + Duration::from_secs(30)).unwrap(),
        Some(real)
    );
    assert!(table.lookup(alias, now + Duration::from_secs(61)).is_err());
}

fn ttl_of_first_answer(wire: &[u8]) -> u32 {
    let parsed = Message::parse(wire).unwrap();
    parsed.answers[0].ttl
}

fn negative(query_wire: &[u8], rcode: u16, soa_ttl: u32, minimum: u32) -> Vec<u8> {
    let mut wire = query_wire.to_vec();
    wire[2..4].copy_from_slice(&(0x8180u16 | rcode).to_be_bytes());
    wire[8..10].copy_from_slice(&1u16.to_be_bytes());
    let mut rdata = Vec::new();
    put_name(&mut rdata, "ns.example");
    put_name(&mut rdata, "admin.example");
    for value in [1u32, 7200, 900, 1_209_600, minimum] {
        rdata.extend_from_slice(&value.to_be_bytes());
    }
    put_name(&mut wire, "example");
    wire.extend_from_slice(&[0, 6, 0, 1]);
    wire.extend_from_slice(&soa_ttl.to_be_bytes());
    wire.extend_from_slice(&(rdata.len() as u16).to_be_bytes());
    wire.extend_from_slice(&rdata);
    wire
}

fn key_for(query_wire: &[u8]) -> cache::Key {
    let query = Message::query(query_wire).unwrap();
    cache::Key::new(
        &query.question.name,
        query.question.kind,
        query.question.class,
        query.flags,
        query.dnssec,
    )
}

#[test]
fn a_direct_outage_bypasses_only_the_failing_resolvers_direct_route() {
    let dns = ManagedDns::new(fake_ip_policy(false)).unwrap();
    let wire = query("allowed.example");
    let allowed = Message::query(&wire).unwrap();
    let other = Message::query(&query("other.example")).unwrap();
    let answer = response(&wire, Ipv4Addr::new(93, 184, 216, 34));
    let mut direct = 0;
    let mut chain = 0;
    for _ in 0..10 {
        let result = dns
            .resolver
            .ask_with(&allowed, |route, _| match route {
                Route::Direct(..) => {
                    direct += 1;
                    Err("timed out".into())
                }
                Route::Chain => {
                    chain += 1;
                    assert_eq!(dns.resolver.direct_slots.busy(), 0);
                    Ok(answer.clone())
                }
            })
            .unwrap();
        assert_eq!(result, answer);
    }
    assert_eq!((direct, chain), (2, 10));
    for message in [&other, &allowed] {
        assert_eq!(
            dns.resolver
                .ask_with(message, |route, _| {
                    assert!(matches!(route, Route::Chain));
                    Err("chain unavailable".into())
                })
                .unwrap_err(),
            "chain unavailable"
        );
    }
    let report = dns.resolver.report();
    assert_eq!(report["direct_circuit"]["skipped"], 9);
    assert_eq!(report["direct_circuit"]["consecutive_failures"], 2);
    assert_eq!(report["active_direct"], 0);
    assert_eq!(report["active_chain"], 0);

    let healthy = ManagedDns::new(fake_ip_policy(false)).unwrap();
    let result = healthy
        .resolver
        .ask_with(&allowed, |route, _| {
            assert!(matches!(route, Route::Direct(..)));
            Ok(answer.clone())
        })
        .unwrap();
    assert_eq!(result, answer);
    assert!(
        healthy
            .resolver
            .ask_with(&other, |route, _| {
                assert!(matches!(route, Route::Chain));
                Err("chain unavailable".into())
            })
            .is_err()
    );
}

#[test]
fn a_dns_refusal_falls_back_without_marking_a_working_transport_down() {
    let dns = ManagedDns::new(fake_ip_policy(false)).unwrap();
    let wire = query("allowed.example");
    let allowed = Message::query(&wire).unwrap();
    let answer = response(&wire, Ipv4Addr::new(93, 184, 216, 34));
    for unusable in [
        Err("connection failed".to_string()),
        Ok(negative(&wire, 5, 300, 300)),
        Err("connection failed".into()),
        Ok(response(&wire, Ipv4Addr::LOCALHOST)),
    ] {
        let mut attempts = Vec::new();
        let result = dns
            .resolver
            .ask_with(&allowed, |route, _| match route {
                Route::Direct(..) => {
                    attempts.push("direct");
                    unusable.clone()
                }
                Route::Chain => {
                    attempts.push("chain");
                    Ok(answer.clone())
                }
            })
            .unwrap();
        assert_eq!(result, answer);
        assert_eq!(attempts, ["direct", "chain"]);
    }
    assert_eq!(
        dns.resolver.report()["direct_circuit"]["consecutive_failures"],
        0
    );
}

#[test]
fn a_direct_answer_the_whitelist_would_refuse_is_asked_through_the_chain() {
    let wire = query("allowed.example");
    let message = Message::query(&wire).unwrap();
    let aliases = Mutex::new(Aliases::default());
    let public = response(&wire, Ipv4Addr::new(93, 184, 216, 34));
    assert!(direct_answer_usable(&message, &public));
    assert!(resolve(&wire, Ok(public), true, &aliases).is_ok());
    let mut zero_ttl = response(&wire, Ipv4Addr::new(93, 184, 216, 34));
    let at = zero_ttl.len() - 10;
    zero_ttl[at..at + 4].copy_from_slice(&0u32.to_be_bytes());
    let mut other_id = response(&wire, Ipv4Addr::new(93, 184, 216, 34));
    other_id[1] ^= 1;
    for refused in [
        response(&wire, Ipv4Addr::new(10, 0, 0, 1)),
        response(&wire, Ipv4Addr::UNSPECIFIED),
        response(&wire, Ipv4Addr::new(127, 0, 0, 1)),
        zero_ttl,
        other_id,
    ] {
        // `answer_for` would fail on these and leave the guest without a reply.
        assert!(resolve(&wire, Ok(refused.clone()), true, &aliases).is_err());
        assert!(!direct_answer_usable(&message, &refused));
    }
    assert!(direct_answer_usable(
        &message,
        &negative(&wire, 3, 300, 300)
    ));
    // SERVFAIL and REFUSED fall back too (decision 18), for any query type.
    for rcode in [2, 5] {
        assert!(!direct_answer_usable(
            &message,
            &negative(&wire, rcode, 300, 300)
        ));
    }
    let aaaa = typed("allowed.example", 28);
    let aaaa_message = Message::query(&aaaa).unwrap();
    assert!(direct_answer_usable(
        &aaaa_message,
        &negative(&aaaa, 0, 300, 300)
    ));
    assert!(!direct_answer_usable(
        &aaaa_message,
        &negative(&aaaa, 2, 300, 300)
    ));
}

#[test]
fn a_cached_answer_counts_its_ttl_down_and_answers_the_new_query() {
    let cache = Cache::default();
    let first = query("cached.example");
    let now = Instant::now();
    cache.put(
        key_for(&first),
        &response(&first, Ipv4Addr::new(93, 184, 216, 34)),
        now,
    );
    // A later query with another ID and letter case.
    let mut second = query("CaChEd.example");
    second[..2].copy_from_slice(&0x4242u16.to_be_bytes());
    let hit = cache
        .get(&key_for(&second), &second, now + Duration::from_secs(25))
        .unwrap();
    assert_eq!(&hit[..2], &0x4242u16.to_be_bytes());
    assert_eq!(&hit[12..12 + 16], &second[12..12 + 16]);
    assert_eq!(ttl_of_first_answer(&hit), 35);
    let query = Message::query(&second).unwrap();
    assert!(Message::response(&hit, &query).is_ok());
    // Gone once the shortest TTL has run out.
    assert!(
        cache
            .get(&key_for(&second), &second, now + Duration::from_secs(60))
            .is_none()
    );
    assert!(
        cache
            .get(&key_for(&second), &second, now + Duration::from_secs(59))
            .is_some()
    );
}

// Build a valid TXT answer whose wire, key name and single TTL offset
// together occupy exactly the requested number of cache bytes.
fn sized_txt(name: &str, bytes: usize, ttl: u32) -> (Vec<u8>, Vec<u8>) {
    let q = typed(name, 16);
    let mut wire = q.clone();
    wire[2..4].copy_from_slice(&0x8180u16.to_be_bytes());
    wire[6..8].copy_from_slice(&1u16.to_be_bytes());
    wire.extend_from_slice(&[0xc0, 12, 0, 16, 0, 1]);
    wire.extend_from_slice(&ttl.to_be_bytes());
    let size = bytes - name.len() - size_of::<usize>();
    assert!(size <= MAX_DNS);
    let length = u16::try_from(size - wire.len() - 2).unwrap();
    wire.extend_from_slice(&length.to_be_bytes());
    while wire.len() < size {
        let chunk = (size - wire.len() - 1).min(255);
        wire.push(chunk as u8);
        wire.resize(wire.len() + chunk, b'x');
    }
    Message::response(&wire, &Message::query(&q).unwrap()).unwrap();
    (q, wire)
}

#[test]
fn cache_byte_limit_evicts_multiple_earliest_expiries_and_keeps_large_answers_intact() {
    let dns = ManagedDns::new(fake_ip_policy(false)).unwrap();
    let cache = &dns.resolver.answers;
    let now = Instant::now();
    let chunk = 32 * 1024;
    let count = cache::MAX_BYTES / chunk;
    for i in 0..count {
        let ttl = match i {
            3 => 1,
            7 => 2,
            _ => 600,
        };
        let (q, answer) = sized_txt(&format!("entry-{i}.example"), chunk, ttl);
        cache.put(key_for(&q), &answer, now);
    }
    let report = dns.report();
    assert_eq!(report["cache_bytes"], cache::MAX_BYTES);
    assert_eq!(report["cache_limit_bytes"], cache::MAX_BYTES);
    assert_eq!(report["cache_entries"], count);
    assert_eq!(report["cache_evictions"], 0);
    let later = now + Duration::from_secs(1);
    let (q, large) = sized_txt("large.example", 2 * chunk, 120);
    cache.put(key_for(&q), &large, later);
    assert_eq!(cache.get(&key_for(&q), &q, later).unwrap(), large);
    assert_eq!(cache.usage().bytes, cache::MAX_BYTES);
    assert_eq!(cache.len(), count - 1);
    assert_eq!(cache.usage().evictions, 2);
    for i in [0, 3, 7] {
        let query = typed(&format!("entry-{i}.example"), 16);
        assert_eq!(
            cache.lookup(&key_for(&query), &query, later).is_some(),
            i == 0
        );
    }
    // Replacing the large answer at capacity must credit its old size first.
    cache.refresh(key_for(&q), &large, later);
    assert_eq!(cache.usage().evictions, 2);
    assert_eq!(cache.usage().bytes, cache::MAX_BYTES);
}

#[test]
fn cache_entry_limit_still_applies_to_small_responses() {
    let cache = Cache::default();
    let now = Instant::now();
    for i in 0..=cache::MAX_ENTRIES {
        let (q, answer) = sized_txt(
            &format!("small-{i}.example"),
            128,
            if i == 1 { 1 } else { 60 },
        );
        cache.put(key_for(&q), &answer, now);
    }
    assert_eq!(cache.len(), cache::MAX_ENTRIES);
    assert_eq!(cache.usage().bytes, 128 * cache::MAX_ENTRIES);
    assert_eq!(cache.usage().evictions, 1);
    let earliest = typed("small-1.example", 16);
    assert!(cache.lookup(&key_for(&earliest), &earliest, now).is_none());
}

#[test]
fn cache_accounting_tracks_refresh_failure_replacement_and_expiration() {
    let cache = Cache::default();
    let now = Instant::now();
    let name = "refresh.example";
    let (q, first) = sized_txt(name, 2048, 1);
    let key = key_for(&q);
    cache.put(key.clone(), &first, now);
    let later = now + Duration::from_secs(1);
    cache.refresh(key.clone(), &negative(&q, 2, 300, 300), later);
    assert_eq!(cache.usage().bytes, 2048);
    assert!(cache.lookup(&key, &q, later).unwrap().stale);
    let (_, smaller) = sized_txt(name, 256, 600);
    cache.refresh(key.clone(), &smaller, later);
    assert_eq!(cache.usage().bytes, 256);
    let (other, answer) = sized_txt("other.example", 512, 30);
    let expired_first = later + Duration::from_secs(3600);
    cache.put(key_for(&other), &answer, expired_first);
    assert_eq!(cache.usage().bytes, 768);
    assert!(cache.lookup(&key, &q, expired_first).unwrap().stale);
    let (_, zero) = sized_txt(name, 512, 0);
    cache.refresh(key.clone(), &zero, expired_first);
    assert_eq!(cache.usage().bytes, 512);
    assert!(cache.lookup(&key, &q, expired_first).is_none());
    cache.put(key, &first, expired_first + Duration::from_secs(3630));
    assert_eq!(cache.usage().bytes, 2048);
    assert_eq!(cache.len(), 1);
    assert_eq!(cache.usage().evictions, 0);
}

#[test]
fn unusable_answers_are_never_cached() {
    let cache = Cache::default();
    let now = Instant::now();
    let q = query("nope.example");
    let mut zero = response(&q, Ipv4Addr::new(93, 184, 216, 34));
    let at = zero.len() - 10;
    zero[at..at + 4].copy_from_slice(&0u32.to_be_bytes());
    cache.put(key_for(&q), &zero, now);
    let mut truncated = response(&q, Ipv4Addr::new(93, 184, 216, 34));
    truncated[2..4].copy_from_slice(&0x83a0u16.to_be_bytes());
    cache.put(key_for(&q), &truncated, now);
    let mut servfail = response(&q, Ipv4Addr::new(93, 184, 216, 34));
    servfail[2..4].copy_from_slice(&0x81a2u16.to_be_bytes());
    cache.put(key_for(&q), &servfail, now);
    // An empty answer without an SOA has no negative lifetime.
    let mut empty = q.clone();
    empty[2..4].copy_from_slice(&0x8183u16.to_be_bytes());
    cache.put(key_for(&q), &empty, now);
    assert_eq!(cache.len(), 0);
}

#[test]
fn negative_answers_live_as_long_as_their_soa_allows() {
    let cache = Cache::default();
    let now = Instant::now();
    let q = query("missing.example");
    cache.put(key_for(&q), &negative(&q, 3, 600, 45), now);
    assert!(
        cache
            .get(&key_for(&q), &q, now + Duration::from_secs(44))
            .is_some()
    );
    assert!(
        cache
            .get(&key_for(&q), &q, now + Duration::from_secs(45))
            .is_none()
    );
    // NODATA (NOERROR, no answer) is cached the same way, e.g. a missing AAAA.
    let mut aaaa = query("v4only.example");
    let len = aaaa.len();
    aaaa[len - 4..len - 2].copy_from_slice(&28u16.to_be_bytes());
    cache.put(key_for(&aaaa), &negative(&aaaa, 0, 30, 300), now);
    let hit = cache
        .get(&key_for(&aaaa), &aaaa, now + Duration::from_secs(10))
        .unwrap();
    let parsed = Message::response(&hit, &Message::query(&aaaa).unwrap()).unwrap();
    assert!(parsed.answers.is_empty());
}

#[test]
fn query_bits_that_change_the_answer_are_part_of_the_key() {
    let plain = query("keyed.example");
    let mut checking_disabled = plain.clone();
    checking_disabled[2..4].copy_from_slice(&0x0110u16.to_be_bytes());
    assert_ne!(key_for(&plain), key_for(&checking_disabled));
    let mut case = query("KEYED.example");
    case[..2].copy_from_slice(&[9, 9]);
    assert_eq!(key_for(&plain), key_for(&case));
}

#[test]
fn a_cached_whitelisted_answer_still_gets_its_alias() {
    let aliases = Mutex::new(Aliases::default());
    let cache = Cache::default();
    let now = Instant::now();
    let white = query("allowed.example");
    let true_ip = Ipv4Addr::new(93, 184, 216, 34);
    let upstream = response(&white, true_ip);
    let first = resolve(&white, Ok(upstream.clone()), true, &aliases).unwrap();
    cache.put(key_for(&white), &upstream, now);
    let hit = cache
        .get(&key_for(&white), &white, now + Duration::from_secs(5))
        .unwrap();
    let second = resolve(&white, Ok(hit), true, &aliases).unwrap();
    let alias = |wire: &[u8]| a_address(wire, &Message::parse(wire).unwrap().answers[0]).unwrap();
    assert!(reserved(alias(&first)));
    assert_eq!(alias(&first), alias(&second));
    assert_eq!(
        aliases
            .lock()
            .unwrap()
            .lookup(alias(&second), Instant::now())
            .unwrap(),
        Some(true_ip)
    );
}

#[test]
fn an_expired_answer_is_served_stale_for_a_while_with_a_short_ttl() {
    let cache = Cache::default();
    let q = query("stale.example");
    let now = Instant::now();
    cache.put(
        key_for(&q),
        &response(&q, Ipv4Addr::new(93, 184, 216, 34)),
        now,
    );
    // Still fresh: counted down, not stale.
    let fresh = cache
        .lookup(&key_for(&q), &q, now + Duration::from_secs(50))
        .unwrap();
    assert!(!fresh.stale);
    assert_eq!(ttl_of_first_answer(&fresh.wire), 10);
    // Past its 60 s TTL: a plain get misses, a lookup serves it stale.
    let later = now + Duration::from_secs(61);
    assert!(cache.get(&key_for(&q), &q, later).is_none());
    let stale = cache.lookup(&key_for(&q), &q, later).unwrap();
    assert!(stale.stale);
    assert_eq!(ttl_of_first_answer(&stale.wire), 30);
    assert!(Message::response(&stale.wire, &Message::query(&q).unwrap()).is_ok());
    // A stale whitelisted answer still gets an alias.
    let aliases = Mutex::new(Aliases::default());
    let rewritten = resolve(&q, Ok(stale.wire), true, &aliases).unwrap();
    assert!(reserved(
        a_address(&rewritten, &Message::parse(&rewritten).unwrap().answers[0]).unwrap()
    ));
    // An hour after expiry it is gone.
    assert!(
        cache
            .lookup(&key_for(&q), &q, now + Duration::from_secs(60 + 3600))
            .is_none()
    );
    assert!(
        cache
            .lookup(&key_for(&q), &q, now + Duration::from_secs(60 + 3599))
            .is_some()
    );
}

#[test]
fn a_refresh_drops_an_answer_the_upstream_says_not_to_keep_but_not_on_failure() {
    let q = query("refresh.example");
    let now = Instant::now();
    let later = now + Duration::from_secs(61);
    let old = response(&q, Ipv4Addr::new(93, 184, 216, 34));
    let mut zero_ttl = response(&q, Ipv4Addr::new(93, 184, 216, 35));
    let ttl_at = zero_ttl.len() - 10;
    zero_ttl[ttl_at..ttl_at + 4].copy_from_slice(&0u32.to_be_bytes());
    // NXDOMAIN without an SOA in its authority section.
    let mut no_soa = q.clone();
    no_soa[2..4].copy_from_slice(&0x8183u16.to_be_bytes());
    // A normal answer that may not be reused (zero TTL, or an empty one
    // without SOA): the expired copy must not be served stale any more.
    for fresh in [zero_ttl, no_soa] {
        let cache = Cache::default();
        cache.put(key_for(&q), &old, now);
        assert!(cache.lookup(&key_for(&q), &q, later).unwrap().stale);
        cache.refresh(key_for(&q), &fresh, later);
        assert!(cache.lookup(&key_for(&q), &q, later).is_none());
    }
    // A failure (SERVFAIL, REFUSED) keeps the expired copy for its window.
    for rcode in [2, 5] {
        let cache = Cache::default();
        cache.put(key_for(&q), &old, now);
        cache.refresh(key_for(&q), &negative(&q, rcode, 300, 300), later);
        assert!(cache.lookup(&key_for(&q), &q, later).unwrap().stale);
    }
    // A usable answer replaces it.
    let cache = Cache::default();
    cache.put(key_for(&q), &old, now);
    cache.refresh(
        key_for(&q),
        &response(&q, Ipv4Addr::new(93, 184, 216, 36)),
        later,
    );
    let hit = cache.lookup(&key_for(&q), &q, later).unwrap();
    assert!(!hit.stale);
    assert!(hit.wire.ends_with(&[93, 184, 216, 36]));
}

#[test]
fn background_refreshes_are_capped_and_a_skipped_one_is_not_left_claimed() {
    let dns = ManagedDns::new(fake_ip_policy(false)).unwrap();
    let resolver = &dns.resolver;
    let keys: Vec<_> = (0..=super::MAX_REFRESHES)
        .map(|index| key_for(&query(&format!("r{index}.example"))))
        .collect();
    for key in &keys[..super::MAX_REFRESHES] {
        assert!(resolver.claim_refresh(key));
    }
    // Already being refreshed: not claimed twice, not counted as skipped.
    assert!(!resolver.claim_refresh(&keys[0]));
    assert_eq!(resolver.stats.refresh_skips.load(Ordering::Relaxed), 0);
    // At the cap: skipped and counted, and not marked as running.
    let extra = &keys[super::MAX_REFRESHES];
    assert!(!resolver.claim_refresh(extra));
    assert_eq!(resolver.stats.refresh_skips.load(Ordering::Relaxed), 1);
    assert!(!resolver.refreshing.lock().unwrap().contains(extra));
    // Once one finishes, the next query may start its refresh.
    resolver.refreshing.lock().unwrap().remove(&keys[0]);
    assert!(resolver.claim_refresh(extra));
}

fn fake_ip_policy(fake_ip: bool) -> Arc<crate::policy::Policy> {
    policy_via("127.0.0.1:19", fake_ip)
}

pub(super) fn policy_via(first_hop: &str, fake_ip: bool) -> Arc<crate::policy::Policy> {
    let config: crate::policy::Config = serde_json::from_value(serde_json::json!({
        "first_hop": first_hop,
        "credential": "fixture",
        "dns_upstream": "8.8.8.8:443",
        "dns_tls_name": "dns.google",
        "direct_ips": [],
        "direct_domains": ["allowed.example"],
        "direct_suffixes": [],
        "allow_loopback_residential": true,
        "fake_ip": fake_ip
    }))
    .unwrap();
    Arc::new(
        crate::policy::Policy::assemble_for_store(
            crate::policy::Validated::new(config).unwrap(),
            crate::credential::fixture(std::net::SocketAddrV4::new(Ipv4Addr::LOCALHOST, 9)),
        )
        .unwrap(),
    )
}

fn typed(host: &str, kind: u16) -> Vec<u8> {
    let mut wire = query(host);
    let at = wire.len() - 4;
    wire[at..at + 2].copy_from_slice(&kind.to_be_bytes());
    wire
}

#[test]
fn fake_ip_answers_a_with_a_stand_in_and_aaaa_https_with_no_data() {
    let dns = ManagedDns::new(fake_ip_policy(true)).unwrap();
    assert_eq!(dns.fake_pool_unavailable(), None);
    // The alias ledger stays in the lower half while fake-ip may be used.
    assert_eq!(
        dns.resolver.aliases.lock().unwrap().ledger.limit,
        Some(fake::LEDGER_FLOOR)
    );
    dns.set_fake_ip(true).unwrap();
    assert!(dns.fake_ip_active());

    let wire = query("media.example.com");
    let answer = dns.answer(&wire).unwrap();
    let parsed = Message::parse(&answer).unwrap();
    assert_eq!(&answer[..2], &wire[..2]);
    assert_eq!(parsed.answers.len(), 1);
    let address = a_address(&answer, &parsed.answers[0]).unwrap();
    assert!(reserved(address) && dns.is_fake(address));
    assert_eq!(parsed.answers[0].ttl, 1);
    assert_eq!(dns.fake_name(address).as_deref(), Some("media.example.com"));
    // A fake address is chained by name, never treated as a direct alias.
    assert_eq!(dns.direct_alias(address).unwrap(), None);
    // Same name, same address, over TCP too.
    let again = dns.answer_tcp(&wire).unwrap();
    let parsed = Message::parse(&again).unwrap();
    assert_eq!(a_address(&again, &parsed.answers[0]).unwrap(), address);

    // Letter case does not make another name.
    let upper = dns.answer(&query("Media.Example.COM")).unwrap();
    let parsed = Message::parse(&upper).unwrap();
    assert_eq!(a_address(&upper, &parsed.answers[0]).unwrap(), address);
    for name in ["NAS.Local", "Printer.LAN"] {
        assert!(fake::excluded(
            &Message::query(&query(name)).unwrap().question.name,
            &[]
        ));
    }

    for kind in [28, 64, 65] {
        let wire = typed("media.example.com", kind);
        let empty = dns.answer(&wire).unwrap();
        let parsed = Message::response(&empty, &Message::query(&wire).unwrap()).unwrap();
        assert!(parsed.answers.is_empty(), "type {kind}");
        assert_eq!(parsed.flags & 0x000f, 0);
    }
    {
        let (name, lease) = dns.fake_lease(address).unwrap();
        assert_eq!(name, "media.example.com");
        drop(lease);
    }
    let report = dns.report();
    assert_eq!(report["fake_ip"]["active"], true);
    assert_eq!(report["fake_ip"]["answers"], 3);
    assert_eq!(report["fake_ip"]["empty_answers"], 3);
}

#[test]
fn fake_ip_off_in_policy_keeps_the_whole_alias_range() {
    let dns = ManagedDns::new(fake_ip_policy(false)).unwrap();
    assert_eq!(
        dns.fake_pool_unavailable().as_deref(),
        Some("fake_ip_off_in_policy")
    );
    assert!(dns.set_fake_ip(true).is_err());
    assert!(!dns.fake_ip_active());
    assert_eq!(dns.resolver.aliases.lock().unwrap().ledger.limit, None);
    assert!(!dns.is_fake(Ipv4Addr::new(198, 19, 255, 254)));
}

#[test]
fn a_capped_alias_ledger_stops_at_its_limit() {
    let owner = AliasLedger::default();
    let path = owner.path.as_ref().unwrap().clone();
    write_highwater(&path, 64);
    let mut ledger = AliasLedger::at(path.clone());
    ledger.limit = Some(64);
    assert!(ledger.allocate(1).is_err());
    assert_eq!(read_alias_highwater(&path).unwrap(), 64);
    let mut ledger = AliasLedger::at(path.clone());
    ledger.limit = Some(65);
    assert_eq!(
        ledger.allocate(1).unwrap(),
        vec![Ipv4Addr::from(ALIAS_START + 64)]
    );
    assert_eq!(read_alias_highwater(&path).unwrap(), 65);
}

/// The error answer `wire` got, checked to echo its ID and question as sent.
fn error_reply(dns: &ManagedDns, wire: &[u8], question_end: usize) -> Vec<u8> {
    let reply = dns
        .answer(wire)
        .unwrap_err()
        .reply
        .expect("a readable query gets an error answer");
    assert_eq!(&reply[..2], &wire[..2]);
    assert_eq!(&reply[4..12], &[0, 1, 0, 0, 0, 0, 0, 0]);
    assert_eq!(&reply[12..], &wire[12..question_end]);
    reply
}

#[test]
fn turned_down_queries_get_refused_or_formerr_with_their_question_as_sent() {
    let dns = ManagedDns::new(fake_ip_policy(false)).unwrap();
    // Malformed but readable: FORMERR, keeping the question's letter case.
    let mut trailing = query("Media.Example.com");
    trailing.push(0);
    let reply = error_reply(&dns, &trailing, trailing.len() - 1);
    assert_eq!(word(&reply, 2).unwrap(), 0x8180 | FORMERR);

    // Declined on purpose: REFUSED.
    let mut truncated = query("a.example");
    truncated[2] |= 0x02;
    let mut spaced = vec![0, 7, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0];
    spaced.extend_from_slice(b"\x05a bcd\x07example\x00\x00\x01\x00\x01");
    let mut new_edns = query("a.example");
    new_edns[11] = 1;
    new_edns.extend_from_slice(&[0, 0, 41, 16, 0, 0, 1, 0, 0, 0, 0]);
    let opt_end = new_edns.len() - 11;
    for (wire, end) in [
        (truncated.clone(), truncated.len()),
        (spaced.clone(), spaced.len()),
        (typed("a.example", 252), typed("a.example", 252).len()),
        (new_edns.clone(), opt_end),
    ] {
        let reply = error_reply(&dns, &wire, end);
        assert_eq!(word(&reply, 2).unwrap() & 0x800f, 0x8000 | REFUSED);
    }

    // Unreadable, or a response rather than a query: no answer at all.
    assert!(dns.answer(&[0; 5]).unwrap_err().reply.is_none());
    let mut response = query("a.example");
    response[2] |= 0x80;
    assert!(dns.answer(&response).unwrap_err().reply.is_none());
}

#[test]
fn an_upstream_failure_gets_servfail_every_time_and_is_never_cached() {
    // A first hop that hangs up on every connection.
    let first_hop = crate::loopback::Server::start(drop);
    let dns = ManagedDns::new(policy_via(&first_hop.address().to_string(), false)).unwrap();
    let wire = query("Media.Example.com");
    // Asked twice: an error answer cached would turn the second into Ok.
    for _ in 0..2 {
        let reply = error_reply(&dns, &wire, wire.len());
        assert_eq!(word(&reply, 2).unwrap(), 0x8180 | SERVFAIL);
    }
}

#[test]
fn vm_residential_dns_has_no_direct_fallback_or_stale_answers() {
    let first_hop = crate::loopback::Server::start(drop);
    let policy = policy_via(&first_hop.address().to_string(), false);
    let dns = ManagedDns::for_vm(policy, &std::env::temp_dir()).unwrap();
    let wire = query("ordinary.example");
    dns.resolver.answers.put(
        key_for(&wire),
        &response(&wire, Ipv4Addr::new(93, 184, 216, 34)),
        Instant::now() - Duration::from_secs(65),
    );
    for tcp in [false, true] {
        assert!(dns.answer_now(&wire).is_none());
        let reply = if tcp {
            dns.answer_tcp(&wire)
        } else {
            dns.answer(&wire)
        }
        .unwrap_err()
        .reply
        .unwrap();
        assert_eq!(word(&reply, 2).unwrap(), 0x8180 | SERVFAIL);
    }
    let stats = dns.vm_isolation().unwrap();
    assert_eq!(stats["chain"], 2);
    assert_eq!(stats["failed"], 2);
    assert_eq!(stats["allowlist"], 0);
    assert_eq!(dns.report()["stale_served"], 0);
}

#[test]
fn vm_closed_dialer_and_recheck_block_cache_fake_and_pooled_queries() {
    let policy = fake_ip_policy(true);
    let dns = ManagedDns::for_vm(policy.clone(), &std::env::temp_dir()).unwrap();
    let wire = query("ordinary.example");
    dns.resolver.answers.put(
        key_for(&wire),
        &response(&wire, Ipv4Addr::new(93, 184, 216, 34)),
        Instant::now(),
    );
    assert!(dns.answer_now(&wire).is_some());
    dns.vm_rechecking(true);
    assert!(dns.answer_now(&wire).is_none());
    assert!(dns.answer_tcp(&wire).is_err());
    assert!(
        dns.resolver
            .guarded_exchange(Route::Chain, &wire, || panic!("pooled query"))
            .is_err()
    );
    dns.arm_probe("check.example").unwrap();
    assert!(
        dns.resolver
            .guarded_exchange(Route::Chain, &query("check.example"), || Ok(response(
                &query("check.example"),
                Ipv4Addr::new(93, 184, 216, 34)
            )))
            .is_ok()
    );
    dns.vm_rechecking(false);
    assert!(dns.answer_now(&wire).is_some());
    dns.set_fake_ip(true).unwrap();
    policy.stop_dialing();
    assert!(dns.answer_now(&wire).is_none());
    assert_eq!(
        word(&error_reply(&dns, &wire, wire.len()), 2).unwrap(),
        0x8180 | SERVFAIL
    );
    assert!(
        dns.resolver
            .guarded_exchange(Route::Chain, &wire, || panic!("closed"))
            .is_err()
    );
    let stats = dns.vm_isolation().unwrap();
    assert_eq!(stats["chain"], 1);
    assert_eq!(stats["chain_ok"], 1);
    assert_eq!(stats["closed"], 4);
    assert!(
        ManagedDns::new(fake_ip_policy(false))
            .unwrap()
            .vm_isolation()
            .is_none()
    );
}

#[test]
fn vm_dns_checks_the_actual_wire_question_before_direct_doh() {
    let policy = fake_ip_policy(false);
    let dns = ManagedDns::for_vm(policy.clone(), &std::env::temp_dir()).unwrap();
    let (endpoint, tls) = policy.direct_dns().unwrap();
    let direct = Route::Direct(endpoint, tls);
    let white = query("allowed.example");
    assert!(dns.arm_probe("allowed.example").is_err());
    assert!(
        dns.resolver
            .guarded_exchange(direct, &white, || Ok(response(
                &white,
                Ipv4Addr::new(93, 184, 216, 34)
            )))
            .is_ok()
    );
    for kind in [1, 28, 65] {
        let wire = typed("allowed.example.invalid", kind);
        assert!(
            dns.resolver
                .guarded_exchange(direct, &wire, || panic!("unapproved"))
                .is_err()
        );
    }
    assert!(
        dns.resolver
            .guarded_exchange(Route::Direct(endpoint, "wrong.example"), &white, || panic!(
                "wrong upstream"
            ))
            .is_err()
    );
    let stats = dns.vm_isolation().unwrap();
    assert_eq!(stats["allowlist"], 1);
    assert_eq!(stats["allowlist_ok"], 1);
    assert_eq!(stats["denied_direct"], 4);
    assert_eq!(stats["chain"], 0);
}

#[test]
fn only_fake_ip_and_fresh_cached_answers_are_given_without_a_worker() {
    let dns = ManagedDns::new(fake_ip_policy(true)).unwrap();
    dns.set_fake_ip(true).unwrap();
    let fake = dns.answer_now(&query("media.example.com")).unwrap();
    let parsed = Message::parse(&fake).unwrap();
    assert!(dns.is_fake(a_address(&fake, &parsed.answers[0]).unwrap()));
    // The same name then keeps its address on the worker path too.
    assert_eq!(dns.answer(&query("media.example.com")).unwrap(), fake);

    // A fresh cached answer is given at once; an expired one is the worker's,
    // which serves it stale and refreshes it.
    dns.set_fake_ip(false).unwrap();
    let cached = query("cached.example");
    let now = Instant::now();
    dns.resolver.answers.put(
        key_for(&cached),
        &response(&cached, Ipv4Addr::new(93, 184, 216, 34)),
        now,
    );
    let hit = dns.answer_now(&typed("cached.example", 1)).unwrap();
    assert_eq!(dns.report()["cache_hit_rate"], 1.0);
    assert!(hit.ends_with(&[93, 184, 216, 34]));
    let old = query("old.example");
    dns.resolver.answers.put(
        key_for(&old),
        &response(&old, Ipv4Addr::new(93, 184, 216, 35)),
        now - Duration::from_secs(61),
    );
    assert_eq!(dns.answer_now(&old), None);

    // Allowlisted names need aliases, the probe must reach the upstream, and
    // a malformed query gets its error answer from the worker.
    assert_eq!(dns.answer_now(&query("allowed.example")), None);
    dns.arm_probe("probe.example").unwrap();
    assert_eq!(dns.answer_now(&query("probe.example")), None);
    let mut trailing = query("media.example.com");
    trailing.push(0);
    assert_eq!(dns.answer_now(&trailing), None);
}

#[test]
fn a_saturated_chain_returns_servfail_without_an_extra_connection() {
    let dns = ManagedDns::new(fake_ip_policy(false)).unwrap();
    let slots = &dns.resolver.chain_slots;
    assert!(dns.report()["cache_hit_rate"].is_null());
    let _held: Vec<_> = (0..flights::MAX_ACTIVE)
        .map(|_| slots.acquire().unwrap())
        .collect();
    let wire = query("busy.example.com");
    let failure = dns.answer(&wire).unwrap_err();
    assert_eq!(word(&failure.reply.unwrap(), 2).unwrap(), 0x8180 | SERVFAIL);
    assert_eq!(slots.busy(), flights::MAX_ACTIVE);
    assert!(dns.resolver.direct_slots.acquire().is_some());
    let report = dns.report();
    assert_eq!(report["cache_misses"], 1);
    assert_eq!(report["cache_hit_rate"], 0.0);
    assert_eq!(report["active_chain"], flights::MAX_ACTIVE);
    assert_eq!(report["active_direct"], 0);
    assert_eq!(report["limit_per_route"], flights::MAX_ACTIVE);
    assert_eq!(report["slot_timeouts"], 1);
    drop(_held);
    assert_eq!(dns.report()["active_chain"], 0);
    assert_eq!(dns.report()["fresh_connections"], 0);
}
