// Query bridge protocol tests.
use super::*;
use std::io::Cursor;

fn fixture_plan() -> Plan {
    serde_json::from_value(serde_json::json!({
        "target": {
            "id": "{01234567-89ab-cdef-0123-456789abcdef}",
            "name": "WSLProxyLab-Target",
            "base_path": "D:\\WSL\\ProxyLab\\Target",
            "version": 2
        },
        "cgroup_ns": "cgroup:[4026534269]",
        "cgroup_root": "25:386884",
        "boot_id": "01234567-89ab-cdef-0123-456789abcdef",
        "guest": "172.28.83.138",
        "ingress": "172.28.80.1:43771",
        "origins": ["172.28.80.1:43772"],
        "cookie": 305419896
    }))
    .unwrap()
}

#[test]
fn original_destination_bounds_remain_explicit_in_both_modes() {
    let mut plan = fixture_plan();
    assert!(origin_allowed(&plan, "172.28.80.1:43772".parse().unwrap()));
    assert!(!origin_allowed(&plan, "93.184.216.34:443".parse().unwrap()));
    plan.system_dns = Some("10.255.255.254".parse().unwrap());
    assert!(!origin_allowed(&plan, "93.184.216.34:443".parse().unwrap()));
    plan.origins.clear();
    assert!(origin_allowed(&plan, "93.184.216.34:443".parse().unwrap()));
    plan.ipv6 = Some(crate::plan::Ipv6Plan {
        guest: "2001:db8:1::2".parse().unwrap(),
        ingress: "[fe80::1%2]:43771".parse().unwrap(),
    });
    assert!(origin_allowed(
        &plan,
        "[2001:db8:2::9]:443".parse().unwrap()
    ));
    assert!(!origin_allowed(&plan, "[fe80::1%2]:443".parse().unwrap()));
    assert!(!origin_allowed(
        &plan,
        "[::ffff:192.0.2.1]:443".parse().unwrap()
    ));
    for endpoint in [
        "127.0.0.1:443",
        "0.0.0.0:443",
        "169.254.1.1:443",
        "224.0.0.1:443",
        "93.184.216.34:0",
        "172.28.80.1:43771",
    ] {
        assert!(
            !origin_allowed(&plan, endpoint.parse().unwrap()),
            "{endpoint}"
        );
    }
}

#[test]
fn response_is_one_ordered_bounded_frame() {
    let mut reader = Cursor::new(b"{\"kind\":\"ready\"}\n{\"kind\":\"origins\",\"id\":7,\"origins\":[null,\"172.20.0.1:8080\"],\"kernel_read_us\":123,\"decode_lookup_us\":45}\n");
    let mut buffer = Vec::new();
    assert_eq!(
        read_response(&mut reader, &mut buffer).unwrap(),
        Response::Ready {}
    );
    assert_eq!(
        read_response(&mut reader, &mut buffer).unwrap(),
        Response::Origins {
            id: 7,
            origins: vec![None, Some("172.20.0.1:8080".parse().unwrap())],
            kernel_read_us: 123,
            decode_lookup_us: 45,
        }
    );
    assert!(
        read_response(&mut reader, &mut buffer)
            .unwrap_err()
            .contains("incomplete_response")
    );
}

#[test]
fn response_rejects_overflow_truncation_and_unknown_fields() {
    let mut buffer = Vec::new();
    let large = vec![b' '; RESPONSE_LIMIT + 20];
    let mut reader = Cursor::new(large);
    assert!(
        read_response(&mut reader, &mut buffer)
            .unwrap_err()
            .contains("response_limit")
    );
    assert_eq!(reader.position(), (RESPONSE_LIMIT + 1) as u64);
    for frame in [
        "{\"kind\":\"ready\"}",
        "{\"kind\":\"ready\",\"operation\":\"install\"}\n",
        "{\"kind\":\"origin\",\"id\":1}\n",
        "{\"kind\":\"origins\",\"id\":1}\n",
        "{\"kind\":\"fatal\",\"error\":\"bad\\nerror\"}\n",
    ] {
        assert!(
            read_response(&mut Cursor::new(frame), &mut buffer).is_err(),
            "{frame}"
        );
    }
}

#[test]
fn response_rejects_malformed_or_unbounded_guest_timings() {
    let mut buffer = Vec::new();
    for metadata in [
        "",
        ",\"kernel_read_us\":1",
        ",\"kernel_read_us\":-1,\"decode_lookup_us\":0",
        ",\"kernel_read_us\":1.5,\"decode_lookup_us\":0",
        ",\"kernel_read_us\":\"1\",\"decode_lookup_us\":0",
        ",\"kernel_read_us\":null,\"decode_lookup_us\":0",
        ",\"kernel_read_us\":0,\"decode_lookup_us\":12000001",
        ",\"kernel_read_us\":12000000,\"decode_lookup_us\":1",
        ",\"kernel_read_us\":18446744073709551615,\"decode_lookup_us\":1",
        ",\"kernel_read_us\":18446744073709551616,\"decode_lookup_us\":0",
        ",\"kernel_read_us\":0,\"decode_lookup_us\":0,\"kernel_read_us\":1",
        ",\"kernel_read_us\":0,\"decode_lookup_us\":0,\"other_us\":1",
    ] {
        let frame = format!("{{\"kind\":\"origins\",\"id\":1,\"origins\":[null]{metadata}}}\n");
        assert!(
            read_response(&mut Cursor::new(frame), &mut buffer).is_err(),
            "{metadata}"
        );
    }
    for (kernel_read_us, decode_lookup_us) in [(0, 0), (12_000_000, 0), (0, 12_000_000)] {
        let frame = format!(
            "{{\"kind\":\"origins\",\"id\":1,\"origins\":[null],\"kernel_read_us\":{kernel_read_us},\"decode_lookup_us\":{decode_lookup_us}}}\n"
        );
        assert!(read_response(&mut Cursor::new(frame), &mut buffer).is_ok());
    }
}

#[test]
fn lookup_failure_remains_distinct_from_transport_failure() {
    let mut buffer = Vec::new();
    let frame = b"{\"kind\":\"lookup_error\",\"id\":9,\"error\":\"mapping_missing_ambiguous_or_unowned\"}\n";
    assert_eq!(
        read_response(&mut Cursor::new(frame), &mut buffer).unwrap(),
        Response::LookupError {
            id: 9,
            error: "mapping_missing_ambiguous_or_unowned".into()
        }
    );
}

#[test]
fn requests_have_only_fixed_readonly_fields_and_fit_the_bound() {
    for protocol in ["tcp", "udp"] {
        let bytes = serde_json::to_vec(&Query {
            id: u64::MAX,
            lookups: LookupBatch::Group(vec![
                Lookup {
                    protocol,
                    peer: "255.255.255.255:65535".parse().unwrap()
                };
                MAX_LOOKUPS
            ]),
        })
        .unwrap();
        assert!(bytes.len() < REQUEST_LIMIT);
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(value.as_object().unwrap().len(), 2);
        assert!(value.get("operation").is_none());
        assert_eq!(value["lookups"][0]["protocol"], protocol);
    }
}

#[test]
fn requests_preserve_ipv6_scope_in_the_wire_endpoint() {
    let query = Query {
        id: 1,
        lookups: LookupBatch::One([Lookup {
            protocol: "tcp",
            peer: "[2001:db8:1::2]:45000".parse().unwrap(),
        }]),
    };
    let value: serde_json::Value = serde_json::to_value(query).unwrap();
    assert_eq!(value["lookups"][0]["peer"], "[2001:db8:1::2]:45000");
}

#[test]
fn the_embedded_guest_helper_fits_the_bootstrap_limit_with_room_for_a_plan() {
    // The query bridge sends kernel.py JSON-encoded together with the plan.
    let kernel = serde_json::to_vec(include_str!("../guest/kernel.py")).unwrap();
    assert!(
        kernel.len() + 8 * 1024 < BOOTSTRAP_LIMIT,
        "kernel.py encodes to {} bytes",
        kernel.len()
    );
}

#[test]
fn inline_coalesced_and_empty_requests_keep_the_same_wire_format() {
    let key = Lookup {
        protocol: "udp",
        peer: "192.0.2.2:53000".parse().unwrap(),
    };
    let mut request = Query {
        id: 1,
        lookups: LookupBatch::One([key]),
    };
    for n in 1..=MAX_LOOKUPS {
        if n > 1 {
            request.lookups.push(key);
        }
        let value = serde_json::to_value(&request).unwrap();
        assert_eq!(value, serde_json::json!({"id": 1, "lookups": vec![key; n]}));
    }
    let empty = Query {
        id: 2,
        lookups: LookupBatch::Group(Vec::new()),
    };
    assert_eq!(
        serde_json::to_string(&empty).unwrap(),
        r#"{"id":2,"lookups":[]}"#
    );
}

#[test]
fn restart_count_is_shared_by_watch_clones_but_local_to_one_helper() {
    let tcp = HelperWatch::default();
    let observer = tcp.clone();
    let udp = HelperWatch::default();
    assert_eq!(observer.restarts(), 0);
    tcp.restarted();
    tcp.restarted();
    assert_eq!(observer.restarts(), 2);
    assert_eq!(udp.restarts(), 0);
}

#[cfg(windows)]
#[test]
fn child_loss_reopens_only_for_a_fresh_query() {
    use std::io::{BufReader, Write};
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    const ROLE: &str = "WSL_PROXY_TEST_QUERY_CHILD";
    const MARK: &str = "query fixture starting";
    // The child is another copy of this one test. Only the libtest banner is
    // consumed here. All JSON, EOF, cleanup and retry logic uses the real pipe.
    if let Ok(role) = std::env::var(ROLE) {
        println!("\n{MARK}");
        let mut lines = std::io::stdin().lock().lines();
        assert_eq!(lines.next().unwrap().unwrap(), "init");
        println!("{}", serde_json::json!({"kind":"ready"}));
        std::io::stdout().flush().unwrap();
        // Only protocol messages belong on this child pipe. Returning to
        // libtest would write a test report after the parent closes it.
        if role == "idle" {
            std::process::exit(0);
        }
        for line in lines {
            let request: serde_json::Value = serde_json::from_str(&line.unwrap()).unwrap();
            if role == "crash" {
                std::process::exit(3);
            }
            let reply = serde_json::json!({"kind":"origins","id":request["id"],
                "origins":vec![Some("172.28.80.1:43772");request["lookups"].as_array().unwrap().len()],
                "kernel_read_us":1, "decode_lookup_us":0});
            println!("{reply}");
            std::io::stdout().flush().unwrap();
        }
        std::process::exit(0);
    }

    let open = |role, watch: &HelperWatch| {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "query_bridge::tests::child_loss_reopens_only_for_a_fresh_query",
                "--nocapture",
            ])
            .env(ROLE, role)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut lines = BufReader::new(child.stdout.as_mut().unwrap()).lines();
        assert!(lines.any(|line| line.unwrap() == MARK));
        windows::Transport::from_child(child, b"init\n".to_vec(), watch)
    };
    let watch = HelperWatch::default();
    let plan = fixture_plan();
    let query = || {
        LookupBatch::One([Lookup {
            protocol: "tcp",
            peer: std::net::SocketAddrV4::new(plan.guest, 33333).into(),
        }])
    };
    let mut bridge = QueryBridge {
        watch: watch.clone(),
        plan: plan.clone(),
        transport: Some(open("idle", &watch).unwrap()),
        reopen_after: None,
    };
    let until = Instant::now() + Duration::from_secs(5);
    while !watch.exited() {
        assert!(Instant::now() < until);
        std::thread::yield_now();
    }
    assert!(!bridge.keepalive().unwrap());
    assert!(watch.process.lock().unwrap().upgrade().is_none());
    assert_eq!(watch.restarts(), 0);
    let failed = bridge
        .query_batch_with(query(), |_, w| open("crash", w))
        .unwrap_err();
    assert!(failed.starts_with("query_transport_"), "{failed}");
    assert_eq!(watch.restarts(), 1);
    assert!(watch.exited());
    assert!(bridge.transport.is_none());
    assert_eq!(
        bridge
            .query_batch_with(query(), |_, _| panic!("replayed during cooldown"))
            .unwrap_err(),
        "query_transport_reopen_cooldown"
    );
    bridge.reopen_after = Some(Instant::now());
    let resumed = bridge
        .query_batch_with(query(), |_, w| open("answer", w))
        .unwrap();
    assert_eq!(resumed.origins, [Some(plan.origins[0].into())]);
    assert_eq!(watch.restarts(), 2);
    assert!(bridge.keepalive().unwrap());
    assert!(!watch.exited());
    bridge.close().unwrap();
    assert!(watch.process.lock().unwrap().upgrade().is_none());
}
