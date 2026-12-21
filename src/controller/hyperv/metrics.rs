//! A single non-interactive SSH stream works with existing enrolled guests.
//! No network interface, package, root privileges or guest update is required.
#[cfg(windows)]
use super::{Duration, Instant, tools};
use super::{Target, Value, json};
#[cfg(windows)]
use std::{
    io::{BufRead, BufReader, Read},
    process::{Child, Stdio},
    sync::{Arc, Mutex},
};
#[cfg(windows)]
use wsl_proxyctl::hyperv_desktop::resources::Cpu;

#[cfg(windows)]
const COMMAND: &str = r#"export LC_ALL=C; while :; do awk '/^cpu / {for(i=2;i<=9;i++) t+=$i; printf "%.0f %.0f ",t,$5+$6;exit}' /proc/stat; awk '/^MemTotal:/ {t=$2} /^MemAvailable:/ {printf "%.0f %.0f ",t*1024,$2*1024;exit}' /proc/meminfo; df -B1 --output=size,avail / | tail -1; sleep 3; done"#;

#[cfg(windows)]
fn parse(line: &str, previous: &mut Option<Cpu>) -> Option<Value> {
    let mut fields = line.split_ascii_whitespace();
    let mut n = || fields.next()?.parse::<u64>().ok();
    let cpu = Cpu {
        total: n()?,
        idle: n()?,
    };
    let (total, free, size, avail) = (n()?, n()?, n()?, n()?);
    if fields.next().is_some()
        || cpu.total < cpu.idle
        || total == 0
        || size == 0
        || total < free
        || size < avail
    {
        return None;
    }
    let percent = previous.replace(cpu).and_then(|old| cpu.percent(old));
    Some(
        json!({"cpu":percent,"memory_used":total-free,"memory_total":total,"disk_free":avail,"disk_total":size}),
    )
}

#[cfg(windows)]
#[derive(Default)]
pub(super) struct Monitor {
    child: Option<Child>,
    sample: Arc<Mutex<Option<(Instant, Value)>>>,
    next: Option<Instant>,
}
#[cfg(windows)]
impl Monitor {
    fn stop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        // A late read from an old stream must never update the new sample.
        self.sample = Arc::default();
    }
    fn start(&mut self, target: &Target, run: &str) -> Option<()> {
        let mut child = tools::ssh(target, run)
            .ok()?
            .arg(COMMAND)
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let pipe = child.stdout.take().expect("piped SSH output");
        self.child = Some(child);
        let sample = self.sample.clone();
        std::thread::Builder::new()
            .name("vm-metrics".into())
            .spawn(move || {
                let mut prev = None;
                let mut reader = BufReader::new(pipe);
                let mut line = String::new();
                loop {
                    line.clear();
                    if reader.by_ref().take(256).read_line(&mut line).is_err()
                        || !line.ends_with('\n')
                    {
                        break;
                    }
                    if let Some(v) = parse(&line, &mut prev)
                        && let Ok(mut dest) = sample.lock()
                    {
                        *dest = Some((Instant::now(), v));
                    }
                }
            })
            .ok()?;
        Some(())
    }
    pub(super) fn read(&mut self, target: &Target, run: &str) -> Value {
        let now = Instant::now();
        if let Some(c) = &mut self.child {
            if !matches!(c.try_wait(), Ok(None)) {
                self.stop();
            } else if let Ok(v) = self.sample.try_lock()
                && let Some((at, data)) = &*v
                && at.elapsed() < Duration::from_secs(10)
            {
                self.next = Some(now + Duration::from_secs(15));
                return data.clone();
            }
        }
        if self.next.is_none_or(|at| now >= at) {
            self.stop();
            self.next = Some(now + Duration::from_secs(20));
            let _ = self.start(target, run);
        }
        Value::Null
    }
}
#[cfg(windows)]
impl Drop for Monitor {
    fn drop(&mut self) {
        self.stop()
    }
}
#[cfg(not(windows))]
#[derive(Default)]
pub(super) struct Monitor;
#[cfg(not(windows))]
impl Monitor {
    pub(super) fn read(&mut self, _: &Target, _: &str) -> Value {
        Value::Null
    }
}

#[cfg(all(windows, test))]
#[test]
fn samples_use_guest_available_memory_and_cpu_deltas() {
    let mut prev = None;
    let first = parse("100 70 1000 150 3200 2000", &mut prev).unwrap();
    assert!(first["cpu"].is_null());
    assert_eq!(first["memory_used"], 850);
    for bad in [
        "101 99 1 2 4 2",
        "1 2 3 4 5",
        "1 0 5 2 1 2",
        "1 1 2 1 8 4 3",
    ] {
        assert!(parse(bad, &mut prev).is_none());
    }
    let next = parse("200 150 1024 512 3199 1770", &mut prev).unwrap();
    assert_eq!(next["cpu"], 20);
    assert_eq!(next["disk_free"], 1770);
}
