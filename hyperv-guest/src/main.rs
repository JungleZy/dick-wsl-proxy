//! The only Linux executable shipped with a new Hyper-V environment.
mod conntrack;
mod firewall;
use firewall::{DNS, Network};
#[path = "../../src/controller/hyperv/file_stream.rs"]
mod file_stream;
mod install;
mod login;
mod probe;
#[path = "../../src/controller/hyperv/wire.rs"]
mod wire;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{self, Write},
    net::Ipv4Addr,
    os::{fd::FromRawFd, unix::process::CommandExt},
    path::Path,
    process::{Child, Command, Stdio},
    thread::sleep,
    time::Duration,
};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
fn check(ok: bool) -> Result<()> {
    if ok {
        Ok(())
    } else {
        Err("guest invariant".into())
    }
}
const PATH: &str = "/usr/sbin:/usr/bin:/sbin:/bin";

fn timeout_command() -> Command {
    // Ubuntu 26.04's uutils 0.8.0 polls every 100 ms, even for a short nft
    // check. Each origin lookup runs one and a health check runs five commands
    // on the same channel. Prefer the packaged GNU implementation when present.
    let gnu = Path::new("/usr/bin/gnutimeout");
    Command::new(if gnu.is_file() {
        gnu
    } else {
        Path::new("/usr/bin/timeout")
    })
}

fn run(args: &[&str], input: Option<&str>) -> Result<String> {
    let mut child = timeout_command()
        .args(["-k", "1", "8"])
        .args(args)
        .env_clear()
        .env("PATH", PATH)
        .env("LC_ALL", "C")
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    if let Some(s) = input {
        child.stdin.take().unwrap().write_all(s.as_bytes())?;
    }
    let out = child.wait_with_output()?;
    check(out.status.success())?;
    Ok(String::from_utf8(out.stdout)?.trim().into())
}
fn command(args: &[&str]) -> Result<String> {
    run(args, None)
}
fn interface() -> Result<String> {
    let mut devices = vec![];
    for e in fs::read_dir("/sys/class/net")? {
        let entry = e?;
        let device = entry.path().join("device");
        // Virtual bridges, loopback and veth endpoints have no bus device.
        // A second hardware NIC or an unbound driver still fails closed.
        if device.try_exists()? {
            let driver = fs::read_link(device.join("driver"))?;
            check(!entry.path().join("master").try_exists()?)?;
            devices.push((
                entry.file_name().into_string().map_err(|_| "interface")?,
                driver
                    .file_name()
                    .ok_or("driver")?
                    .to_str()
                    .ok_or("driver")?
                    .to_owned(),
            ));
        }
    }
    Ok(
        firewall::uplink(devices.iter().map(|(n, d)| (n.as_str(), d.as_str())))
            .ok_or("uplink")?
            .to_owned(),
    )
}

fn docker_installed() -> bool {
    [
        "/usr/bin/dockerd",
        "/usr/sbin/dockerd",
        "/usr/local/bin/dockerd",
        "/var/lib/docker",
        "/snap/bin/docker",
        "/sys/class/net/docker0",
    ]
    .iter()
    .any(|p| Path::new(p).exists())
}
impl Network {
    fn load(slot: u8) -> Result<Self> {
        check(slot <= 63)?;
        Ok(Self {
            slot,
            host: Ipv4Addr::new(10, 203, 254, slot * 4 + 1),
            guest: Ipv4Addr::new(10, 203, 254, slot * 4 + 2),
            port: 46739 + 2 * slot as u16,
        })
    }
    fn safe(&self) -> Result<bool> {
        let dev = interface()?;
        Ok(
            fs::read_to_string(format!("/sys/class/net/{dev}/carrier"))?.trim() == "1"
                && command(&["ip", "-4", "-o", "addr", "show", "dev", &dev])?
                    .contains(&format!("inet {}/30 ", self.guest))
                && command(&["ip", "-4", "route", "show", "default"])?
                    == format!("default via {} dev {dev}", self.host)
                && command(&["ip", "-6", "route", "show", "default"])?.is_empty()
                && command(&["resolvectl", "dns", &dev])?
                    .split_once(": ")
                    .is_some_and(|(_, v)| v == DNS),
        )
    }
    fn up(&self) -> Result<()> {
        let dev = interface()?;
        command(&["ip", "link", "set", &dev, "up"])?;
        for _ in 0..50 {
            if fs::read_to_string(format!("/sys/class/net/{dev}/carrier"))?.trim() == "1" {
                break;
            }
            sleep(Duration::from_millis(80));
        }
        command(&[
            "ip",
            "-4",
            "address",
            "replace",
            &format!("{}/30", self.guest),
            "dev",
            &dev,
        ])?;
        check(
            command(&["ip", "-4", "route", "show", "default"])?.is_empty()
                && command(&["ip", "-6", "route", "show", "default"])?.is_empty(),
        )?;
        command(&[
            "ip",
            "-4",
            "route",
            "add",
            "default",
            "via",
            &self.host.to_string(),
            "dev",
            &dev,
        ])?;
        command(&["resolvectl", "dns", &dev, DNS])?;
        command(&["resolvectl", "domain", &dev, "~."])?;
        command(&["resolvectl", "default-route", &dev, "yes"])?;
        command(&["resolvectl", "flush-caches"])?;
        command(&["modprobe", "nf_conntrack_netlink"])?;
        check(self.safe()?)
    }
}

fn table() -> Result<String> {
    command(&["nft", "-s", "list", "table", "inet", "hv0_lab"])
}
fn fingerprint() -> Result<[u8; 32]> {
    Ok(Sha256::digest(table()?.as_bytes()).into())
}
fn isolate() -> Result<()> {
    run(&["nft","-f","-"],Some("add table inet hv0_lab\ndelete table inet hv0_lab
table inet hv0_lab {
 chain vm_guard { type filter hook output priority filter; policy drop; oifname \"lo\" accept; counter drop; }
 chain forward_guard { type filter hook forward priority filter; policy drop; }
}\n"))?;
    check(table()?.contains("policy drop"))
}

fn timezone(zone: &str) -> Result<()> {
    check(
        !zone.is_empty()
            && zone.len() <= 100
            && zone
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_+/-".contains(&b))
            && !zone.split('/').any(str::is_empty)
            && !matches!(zone, "localtime" | "posixrules"),
    )?;
    let target = fs::canonicalize(Path::new("/usr/share/zoneinfo").join(zone))?;
    check(target.is_file() && target.starts_with("/usr/share/zoneinfo"))?;
    if !fs::canonicalize("/etc/localtime").is_ok_and(|z| z == target) {
        command(&["timedatectl", "set-timezone", zone])?;
    }
    check(fs::canonicalize("/etc/localtime")? == target)?;
    let legacy = Path::new("/etc/timezone");
    if legacy.is_file() && !legacy.is_symlink() && fs::read_to_string(legacy)?.trim() != zone {
        let tmp = legacy.with_extension("hv0-tmp");
        let mut f = File::create_new(&tmp)?;
        writeln!(f, "{zone}")?;
        fs::rename(tmp, legacy)?;
    }
    Ok(())
}

struct Session<'a> {
    net: &'a Network,
    docker: bool,
    mark: Option<u32>,
    signature: Option<[u8; 32]>,
    active: bool,
    paired: bool,
    job: Option<Child>,
}
impl Drop for Session<'_> {
    fn drop(&mut self) {
        if let Some(child) = &mut self.job {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}
impl Session<'_> {
    fn intact(&self, mark: u32) -> bool {
        self.mark == Some(mark) && fingerprint().is_ok_and(|s| Some(s) == self.signature)
    }
    fn apply(&mut self, mark: u32, activate: bool) -> Result<()> {
        check(mark != 0 && self.net.safe()? && (!activate || self.intact(mark)))?;
        let dns_uid = command(&["id", "-u", "systemd-resolve"])?.parse::<u32>()?;
        let policy = self
            .net
            .rules(&interface()?, mark, dns_uid, activate, self.docker);
        run(&["nft", "-f", "-"], Some(&policy))?;
        self.mark = Some(mark);
        self.active = activate;
        self.signature = Some(fingerprint()?);
        Ok(())
    }
    fn handle(&mut self, q: Value) -> Result<Value> {
        let arg = |i: usize| q[i].as_str().ok_or("argument");
        let mark = || u32::try_from(q[1].as_u64().unwrap_or(0));
        let op = arg(0)?;
        check(self.paired || op == "hello")?;
        match op {
            "hello" if !self.paired => {
                let ifname = interface()?;
                let down = fs::read_to_string(format!("/sys/class/net/{ifname}/operstate"))?.trim()
                    != "up";
                let release = fs::read_to_string("/etc/os-release")?;
                let zone = fs::canonicalize("/etc/localtime").ok();
                self.paired = true;
                return Ok(
                    json!({"version":3,"native":true,"docker":self.docker,"boot":fs::read_to_string("/proc/sys/kernel/random/boot_id")?.trim(),
                    "down":down,"protected":table()?.contains("policy drop"),"architecture":std::env::consts::ARCH,
                    "kernel":fs::read_to_string("/proc/sys/kernel/osrelease")?.trim(),
                    "distribution":release.lines().find_map(|s|s.strip_prefix("PRETTY_NAME=")).map(|s|s.trim_matches('"')),
                    "local_zone":zone.as_ref().and_then(|p|p.strip_prefix("/usr/share/zoneinfo").ok())}),
                );
            }
            "heartbeat" => {}
            "isolated" => {
                check(
                    self.mark.is_none()
                        && fs::read_to_string(format!(
                            "/sys/class/net/{}/operstate",
                            interface()?
                        ))?
                        .trim()
                            != "up"
                        && command(&["ip", "route", "show", "default"])?.is_empty()
                        && table()?.contains("policy drop"),
                )?;
            }
            "network" if self.mark.is_none() => self.net.up()?,
            "timezone" => timezone(arg(1)?)?,
            "login" if self.mark.is_none() => {
                return Ok(json!(login::configure(arg(1)?, arg(2)?, arg(3)?)?));
            }
            "prepare" | "activate" => {
                check(!self.docker || q[2] == "residential_only")?;
                self.apply(mark()?, op == "activate")?
            }
            "healthy" => return Ok(json!(self.intact(mark()?) && self.net.safe()?)),
            "origins" => {
                check(self.intact(mark()?))?;
                return conntrack::lookup(self.net, mark()?, &q[2], self.active && self.docker);
            }
            "guard" => {
                isolate()?;
                self.mark = None;
                self.active = false;
                self.signature = None;
            }
            "remove_test_rules" if self.active => {
                command(&["nft", "delete", "table", "inet", "hv0_lab"])?;
                self.active = false;
                self.mark = None;
                check(table().is_err())?
            }
            "probe" if self.job.is_none() => {
                check(arg(1)?.len() <= 24 && arg(2)?.len() <= 253)?;
                self.job = Some(
                    timeout_command()
                        .args([
                            "-k",
                            "1",
                            "23",
                            "/opt/hv0/agent",
                            "probe",
                            &self.net.slot.to_string(),
                            arg(1)?,
                            arg(2)?,
                        ])
                        .env_clear()
                        .env("PATH", PATH)
                        .env("LC_ALL", "C")
                        .current_dir("/")
                        .uid(61077)
                        .gid(61077)
                        .stdout(Stdio::piped())
                        .stderr(Stdio::null())
                        .stdin(Stdio::null())
                        .spawn()?,
                );
            }
            "poll" if self.job.is_some() => {
                if self.job.as_mut().unwrap().try_wait()?.is_none() {
                    return Ok(Value::Null);
                }
                let out = self.job.take().unwrap().wait_with_output()?;
                return Ok(
                    json!({"ok":out.status.success()&&out.stdout.len()<=512,"value":String::from_utf8(out.stdout)?.trim()}),
                );
            }
            _ => return Err("request".into()),
        }
        Ok(json!(true))
    }
}

fn channel(net: &Network, key: [u8; 32]) -> Result<wire::Channel<File>> {
    // SAFETY: sockaddr_vm has its reserved fields zeroed. File owns the
    // connected stream and closes it on every error or timeout.
    let file = unsafe {
        let fd = libc::socket(libc::AF_VSOCK, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0);
        if fd < 0 {
            return Err(io::Error::last_os_error().into());
        }
        let file = File::from_raw_fd(fd);
        let mut addr: libc::sockaddr_vm = std::mem::zeroed();
        addr.svm_family = libc::AF_VSOCK as _;
        addr.svm_cid = libc::VMADDR_CID_HOST;
        addr.svm_port = 0xb694 + 16 * u32::from(net.slot);
        let t = libc::timeval {
            tv_sec: 15,
            tv_usec: 0,
        };
        for opt in [libc::SO_RCVTIMEO, libc::SO_SNDTIMEO] {
            check(
                libc::setsockopt(
                    fd,
                    libc::SOL_SOCKET,
                    opt,
                    (&raw const t).cast(),
                    size_of_val(&t) as u32,
                ) == 0,
            )?;
        }
        check(libc::connect(fd, (&raw const addr).cast(), size_of_val(&addr) as u32) == 0)?;
        file
    };
    Ok(wire::Channel::pair(file, key, false)?)
}

fn serve(net: &Network, key: [u8; 32]) -> Result<()> {
    let mut ch = channel(net, key)?;
    let mut session = Session {
        net,
        docker: docker_installed(),
        mark: None,
        signature: None,
        active: false,
        paired: false,
        job: None,
    };
    loop {
        let request = ch.receive()?;
        let reply = match session.handle(request) {
            Ok(v) => json!({"result":v}),
            Err(_) => json!({"error":"guest_rejected"}),
        };
        ch.send(&reply)?;
    }
}
fn main() -> Result<()> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    match args.as_slice() {
        [op, slot] if op == "install" => install::install(slot.parse()?),
        [op] if op == "upgrade" => install::upgrade(),
        [op] if op == "files" => file_stream::guest().map_err(Into::into),
        [op, slot] if op == "rebind" => install::rebind(slot.parse()?),
        [op, size] if op == "grow" => install::grow(size.parse()?),
        [op, slot, action, arg] if op == "probe" => {
            println!(
                "{}",
                probe::probe(&Network::load(slot.parse()?)?, action, arg)?
            );
            Ok(())
        }
        [op] if op == "serve" => {
            let net = Network::load(fs::read_to_string("/opt/hv0/slot")?.trim().parse()?)?;
            let key = fs::read("/opt/hv0/key")?
                .try_into()
                .map_err(|_| "invalid key")?;
            isolate()?;
            loop {
                let _ = serve(&net, key);
                isolate()?;
                sleep(Duration::from_secs(2));
            }
        }
        _ => Err("operation".into()),
    }
}
