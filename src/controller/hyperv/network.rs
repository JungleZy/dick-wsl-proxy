//! Live checks run in the session owner so a separate probe cannot bypass
//! the selected VM's forwarding path or mistake another exit for its own.
use super::{
    DNS_TCP_DOWN, DNS_UDP_DOWN, EXIT_CHANGED, EXIT_DOWN, Link, REG, Registration, Runtime, Target,
    UdpReadiness, check_exit_while,
    desktop::{
        Observation, Phase,
        catalog::{self, Entry},
    },
    desktop_store, event, json, save, tools,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    fs,
    io::Write,
    net::Ipv4Addr,
    path::Path,
    thread,
    time::{Duration, Instant},
};
use uuid::Uuid;

const STALE: &str = "vm_session_changed";
const BUSY: &str = "vm_network_busy";
const IO: &str = "vm_network_unavailable";

pub(super) fn inspect(e: &Entry, seen: &Observation) -> Result<(), String> {
    let t = &e.target;
    let result = match seen.phase {
        Phase::Local => {
            json!({"phase":"local","isolated":seen.live["isolated"]==true,"login":seen.live["login"]==true})
        }
        Phase::Recover => json!({"phase":"recover"}),
        Phase::Unconfirmed => json!({"phase":"unconfirmed"}),
        Phase::Idle => {
            let lock = fs::File::open(t.root.join("hyperv.lock")).map_err(|_| IO)?;
            lock.try_lock_shared().map_err(|_| BUSY)?;
            if t.observe()? != *seen {
                return Err(STALE.into());
            }
            let r: Registration =
                serde_json::from_slice(&fs::read(t.root.join(REG)).map_err(|_| IO)?)
                    .map_err(|_| IO)?;
            let material = r.check(&t.root).is_ok();
            let profile = t.profile().ok().flatten();
            let settings = profile.as_ref().and_then(|p| {
                serde_json::from_value::<desktop_store::ResidentialSettings>(p.residential.clone())
                    .ok()
            });
            let proxy = settings.as_ref().is_some_and(|s| {
                !s.is_blank()
                    && r.proxy_ready
                    && s.protocol == r.protocol
                    && r.with_proxy(s).is_ok()
            });
            let net = e.network();
            let ingress = crate::ports::check(
                net.host,
                std::num::NonZeroU16::new(net.ingress.port()).unwrap(),
            )
            .available();
            json!({"phase":"idle","material":material,"account":r.database && profile.is_some(),"proxy":proxy,"ingress":ingress})
        }
        _ => return Err(BUSY.into()),
    };
    event(
        "diagnosed",
        json!({"vm_id":t.vm_id,"run":seen.run,"report":result}),
    );
    Ok(())
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Job {
    id: String,
    vm_id: String,
    run: String,
    pub(super) repair: bool,
}

fn live(t: &Target, run: &str) -> Result<(), String> {
    let current = t.observe()?;
    if current.phase != Phase::Active || current.run.as_deref() != Some(run) {
        return Err(STALE.into());
    }
    if current.live["network_tools"] != true {
        return Err("vm_owner_upgrade".into());
    }
    Ok(())
}

// The agent also checks carrier, IP, gateway, DNS server and guard rules.
// Use the paired login to check the resolver routing settings on older VMs.
fn resolver(t: &Target, run: &str, repair: bool) -> Result<bool, String> {
    let fix = if repair {
        r#"resolvectl domain "$dev" "~."
resolvectl default-route "$dev" yes
resolvectl flush-caches"#
    } else {
        ""
    };
    let sudo = if repair {
        r#"sudo -k -S -p "" -- "#
    } else {
        ""
    };
    let command = format!(
        r#"{sudo}/usr/bin/timeout 15 /bin/sh -ec '
export LC_ALL=C PATH=/usr/sbin:/usr/bin:/sbin:/bin
set -- /sys/class/net/e*
[ "$#" = 1 ] && [ -d "$1" ] || exit 2
dev=$(basename "$1")
{fix}
resolvectl domain "$dev" | grep -Eq ": ~\.$"
resolvectl default-route "$dev" | grep -Eq ": yes$"
echo verified
'"#
    );
    let password = if repair {
        Some(t.profile()?.ok_or("vm_settings_required")?.password)
    } else {
        None
    };
    let mut child = tools::ssh(t, run)?.arg(command).spawn().map_err(|_| IO)?;
    let mut stdin = child.stdin.take().ok_or(IO)?;
    if let Some(p) = password {
        let _ = writeln!(stdin, "{p}");
    }
    let output = child.wait_with_output().map_err(|_| IO)?;
    drop(stdin);
    Ok(output.status.success() && output.stdout == b"verified\n")
}

pub(super) fn request(t: &Target, run: &str, repair: bool) -> Result<(), String> {
    live(t, run)?;
    let dir = &t.root;
    let name = |suffix: &str| format!("{run}.network-{suffix}");
    for part in ["lock", "request", "reply"] {
        catalog::check_location(&dir.join(name(part)))?
    }
    let lock = fs::File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .read(true)
        .open(dir.join(name("lock")))
        .map_err(|_| IO)?;
    lock.try_lock().map_err(|_| BUSY)?;
    live(t, run)?;
    let before = resolver(t, run, false)?;
    let route = if repair {
        live(t, run)?;
        resolver(t, run, true)?
    } else {
        before
    };
    live(t, run)?;
    let job = Job {
        id: Uuid::new_v4().to_string(),
        run: run.to_owned(),
        vm_id: t.vm_id.clone(),
        repair,
    };
    let _waiting = job.queue(dir)?;
    event("diagnosing", json!({"repair":repair}));
    let started = Instant::now();
    loop {
        live(t, run)?;
        if let Ok(data) = fs::read(dir.join(name("reply")))
            && let Ok(v) = serde_json::from_slice::<Value>(&data)
            && matches_reply(&v, &job)
        {
            let mut report = v["report"].clone();
            report["resolver_before"] = json!(before);
            report["resolver"] = json!(route);
            report["passed"] = json!(passed(&report));
            let flag = |key: &str| {
                if report[key] == true {
                    "通过"
                } else {
                    "失败"
                }
            };
            super::schedule::notice(
                t,
                run,
                "网络",
                if report["passed"] == true {
                    "信息"
                } else {
                    "错误"
                },
                &format!(
                    "隔离{} · 解析器{} · UDP DNS{} · TCP DNS{} · HTTPS {} · 出口{} · 普通 UDP {}",
                    flag("guard"),
                    flag("resolver"),
                    flag("dns_udp"),
                    flag("dns_tcp"),
                    report["https"].as_u64().unwrap_or_default(),
                    flag("exit"),
                    if report["udp"] == true {
                        "支持"
                    } else {
                        "阻断"
                    }
                ),
            );
            event(
                if repair {
                    "repair_checked"
                } else {
                    "diagnosed"
                },
                json!({"vm_id":t.vm_id,"run":run,"report":report}),
            );
            return Ok(());
        }
        if started.elapsed() >= Duration::from_secs(215) {
            return Err("vm_network_timeout".into());
        }
        thread::sleep(Duration::from_millis(300));
    }
}

fn matches_reply(v: &Value, job: &Job) -> bool {
    v["id"] == job.id
        && v["vm_id"] == job.vm_id
        && v["run"] == job.run
        && v["report"]["phase"] == "active"
        && v["report"]["repair"] == job.repair
}
fn passed(report: &Value) -> bool {
    let isolation = &report["isolation"];
    isolation["enforced"] == true
        && isolation["dns"]["rechecking"] == false
        && isolation["dns"]["chain_ok"]
            .as_u64()
            .is_some_and(|n| n >= 2)
        && ["guard", "resolver", "dns_udp", "dns_tcp", "exit"]
            .iter()
            .all(|&k| report[k] == true)
        && report["https"]
            .as_u64()
            .is_some_and(|n| (200..400).contains(&n))
}

pub(super) fn take(root: &Path, run: &str, vm_id: &str) -> Option<Job> {
    let path = root.join(format!("{run}.network-request"));
    if !path.is_file() || catalog::check_location(&path).is_err() {
        return None;
    }
    let mut pending = fs::File::open(&path).ok()?;
    let info = pending.metadata().ok()?;
    let age = info.modified().ok()?.elapsed().ok()?;
    if info.len() > 1024 || age > Duration::from_secs(80) {
        return None;
    }
    // Only a reader keeping this exact request open may authorize it. A
    // subsequent caller also holds the per-run lock but owns a different file.
    if !matches!(pending.try_lock(), Err(fs::TryLockError::WouldBlock)) {
        return None;
    }
    let job: Job = serde_json::from_reader(&mut pending).ok()?;
    if job.run != run
        || job.vm_id != vm_id
        || !super::delete::elevation::locked(&root.join(format!("{run}.network-lock")))
    {
        return None;
    }
    fs::remove_file(path).ok()?;
    Some(job)
}

impl Job {
    fn queue(&self, root: &Path) -> Result<fs::File, String> {
        let path = root.join(format!("{}.network-request", self.run));
        let tmp = root.join(format!("{}.tmp", Uuid::new_v4()));
        let mut queued = fs::File::create_new(&tmp).map_err(|_| IO)?;
        let result = (|| -> std::io::Result<()> {
            queued.write_all(&serde_json::to_vec(self)?)?;
            queued.sync_all()?;
            queued.try_lock_shared().map_err(std::io::Error::other)?;
            fs::rename(&tmp, path)
        })();
        if result.is_err() {
            drop(queued);
            let _ = fs::remove_file(tmp);
            return Err(IO.into());
        }
        Ok(queued)
    }
    pub(super) fn reply(&self, root: &Path, report: Value) -> Result<(), String> {
        save(
            root,
            &format!("{}.network-reply", self.run),
            json!({"vm_id":self.vm_id,"run":self.run,"id":self.id,"report":report}),
        )
    }
}

// While the SOCKS handshake waits, keep the regular guard checks running.
// No second inbound listener or fallback path is created.
fn refresh_udp(
    runtime: &Runtime,
    pulse: &mut impl FnMut() -> Result<(), String>,
) -> Result<(), String> {
    thread::scope(|s| {
        let worker = s.spawn(|| runtime.startup_udp(UdpReadiness::ProvisionedVm(&mut vec![])));
        while !worker.is_finished() {
            pulse()?;
            thread::sleep(Duration::from_millis(300));
        }
        worker.join().map_err(|_| IO)?;
        Ok(())
    })
}

pub(super) fn outage(report: &Value) -> Option<&'static str> {
    if report["exit_changed"] == true {
        Some(EXIT_CHANGED)
    } else if report["dns_udp"] != true {
        Some(DNS_UDP_DOWN)
    } else if report["dns_tcp"] != true {
        Some(DNS_TCP_DOWN)
    } else if report["exit"] != true {
        Some(EXIT_DOWN)
    } else {
        None
    }
}

pub(super) fn probe(
    job: &Job,
    link: &Link,
    runtime: &Runtime,
    cookie: u32,
    ip: Ipv4Addr,
    mut pulse: impl FnMut() -> Result<(), String>,
) -> Result<Value, String> {
    pulse()?;
    if job.repair {
        // Reinstall the same atomic DNAT/drop table only after proving the
        // current one is intact. Never remove a guard to diagnose a fault.
        link.apply("activate", cookie, runtime)?;
        pulse()?;
        refresh_udp(runtime, &mut pulse)?;
    }
    let mut report = json!({"phase":"active","guard":true,"repair":job.repair,"udp":runtime.udp_chain_refusal().is_none()});
    for (label, transport) in [("dns_udp", "udp"), ("dns_tcp", "tcp")] {
        pulse()?;
        let id = Uuid::new_v4().as_u128() as u32;
        let name = format!("wpl-{id:08x}-{transport}.example.com");
        runtime.dns.arm_probe(&name)?;
        let started = Instant::now();
        let ok = match link.probe_while(label, &name, &mut pulse) {
            Ok(v) => v.trim() == "ok" && runtime.dns.probe_seen(),
            Err(e) if e == format!("guest_{label}_failed") => false,
            Err(e) => return Err(e),
        };
        report[label] = json!(ok);
        report[format!("{label}_ms")] = json!(started.elapsed().as_millis());
    }
    pulse()?;
    let host = runtime.policy.health_domain();
    let status = if runtime.policy.allows_domain(host) {
        None
    } else {
        match link.probe_while("https", host, &mut pulse) {
            Ok(raw) => runtime.verified_https_status(&raw).ok(),
            Err(e) if e == "guest_https_failed" => None,
            Err(e) => return Err(e),
        }
    };
    report["https"] = json!(status);
    let started = Instant::now();
    let verified = match check_exit_while(link, runtime, ip, &mut pulse) {
        Ok(_) => true,
        Err(e) if e == EXIT_DOWN => false,
        Err(e) if e == EXIT_CHANGED => {
            report["exit_changed"] = json!(true);
            false
        }
        Err(e) => return Err(e),
    };
    report["exit"] = json!(verified);
    if verified {
        report["exit_ms"] = json!(started.elapsed().as_millis());
    }
    pulse()?;
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn incomplete_diagnostics_cannot_clear_an_outage() {
        let mut report = json!({"exit":true});
        assert_eq!(outage(&report), Some(DNS_UDP_DOWN));
        report["dns_udp"] = json!(true);
        assert_eq!(outage(&report), Some(DNS_TCP_DOWN));
        report["dns_tcp"] = json!(true);
        assert_eq!(outage(&report), None);
        report["exit"] = json!(false);
        assert_eq!(outage(&report), Some(EXIT_DOWN));
        report["exit_changed"] = json!(true);
        assert_eq!(outage(&report), Some(EXIT_CHANGED));
    }

    #[test]
    fn a_later_diagnosis_cannot_authorize_an_abandoned_repair() {
        let root = std::env::temp_dir().join(Uuid::new_v4().to_string());
        fs::create_dir(&root).unwrap();
        let mut job = Job {
            id: Uuid::new_v4().to_string(),
            vm_id: Uuid::new_v4().to_string(),
            run: "123456789abc".into(),
            repair: true,
        };
        let serial = fs::File::create_new(root.join(format!("{}.network-lock", job.run))).unwrap();
        serial.try_lock().unwrap();
        drop(job.queue(&root).unwrap());
        assert!(take(&root, &job.run, &job.vm_id).is_none());
        job.id = Uuid::new_v4().to_string();
        job.repair = false;
        let live = job.queue(&root).unwrap();
        assert!(take(&root, &job.run, "other").is_none());
        let read = take(&root, &job.run, &job.vm_id).unwrap();
        assert_eq!(read.id, job.id);
        assert!(!read.repair);
        assert!(take(&root, &job.run, &job.vm_id).is_none());
        drop(live);
        drop(serial);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn expected_udp_block_is_not_a_dns_failure() {
        let report = json!({"guard":true,"exit":true,"resolver":true,"dns_tcp":true,"dns_udp":true,"udp":false,"https":200,
            "isolation":{"enforced":true,"allowlist_tcp":2,"dns":{"chain_ok":2,"allowlist":4,"rechecking":false}}});
        assert!(passed(&report));
        for part in [
            "guard",
            "exit",
            "resolver",
            "dns_tcp",
            "dns_udp",
            "https",
            "isolation",
        ] {
            let mut bad = report.clone();
            bad[part] = Value::Null;
            assert!(!passed(&bad));
        }
    }

    #[test]
    fn responses_never_cross_machines_runs_or_requests() {
        let job = Job {
            id: Uuid::new_v4().to_string(),
            vm_id: Uuid::new_v4().to_string(),
            run: "012345abcdef".into(),
            repair: true,
        };
        let v = json!({"vm_id":job.vm_id,"run":job.run,"id":job.id,"report":{"phase":"active","repair":true}});
        assert!(matches_reply(&v, &job));
        for field in ["id", "vm_id", "run", "report"] {
            let mut wrong = v.clone();
            wrong[field] = json!("stale");
            assert!(!matches_reply(&wrong, &job));
        }
    }
}
