//! The elevated half of a session has no proxy credentials or forwarding
//! state. Loss of the owner handle closes the private link and requests a
//! normal guest shutdown. A failed cleanup remains recoverable by run ID.
use super::{
    REG, Registration, Target,
    delete::{self, elevation},
    desktop,
    native::*,
    state, terminal,
};
use desktop::catalog::Entry;
use std::{
    fs::{self, File},
    io::Write,
    os::windows::io::OwnedHandle,
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use uuid::Uuid;
use wmi::IWbemClassWrapper as Object;

#[derive(Debug, PartialEq, Eq)]
enum Shutdown {
    Detach,
    Request,
    Wait,
    Confirm,
}

// Ubuntu may spend a full systemd stop interval (90 s) shutting down.
// Keep the parent alive until the supervisor can confirm power and cleanup.
pub(super) const SHUTDOWN_SECS: u32 = 150;

// The guest's service stops before the rest of systemd and the VM worker.
// Observe the power transition only after fencing the NIC. An eventual
// shutdown caused by our own request is not evidence of a guest power-off.
const POWER_OFF_GRACE: Duration = Duration::from_secs(30);
pub(super) const POWERED_OFF: &str = "powered-off";
pub(super) const CHANNEL_LOST: &str = "channel-lost";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Power {
    Off,
    Running,
    Monitoring,
}

impl Power {
    fn accepts(self, state: u16) -> bool {
        match self {
            Self::Off => state == 3,
            Self::Running => state == 2,
            // A periodic check can race the channel loss notification.
            // Only offline() may confirm shutdown, and only in state 3.
            Self::Monitoring => matches!(state, 2 | 3 | 4 | 32774),
        }
    }
}

#[derive(Default)]
struct ShutdownPlan {
    channel_lost: bool,
    attempted: bool,
    requested: bool,
}

impl ShutdownPlan {
    fn step(&mut self, linked: bool, state: u16, elapsed: Duration) -> Shutdown {
        match (linked, state) {
            (true, _) => Shutdown::Detach,
            (false, 3) => Shutdown::Confirm,
            (false, 2) if !self.requested && (!self.channel_lost || elapsed >= POWER_OFF_GRACE) => {
                // Count even an inconclusive WMI call as an attempt.
                self.attempted = true;
                Shutdown::Request
            }
            _ => Shutdown::Wait,
        }
    }

    fn independent(&self) -> bool {
        self.channel_lost && !self.attempted
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Signal {
    Normal,
    ChannelLost,
}

struct Session<'a> {
    entry: Entry,
    owner: OwnedHandle,
    run: &'a str,
    h: HyperV,
    switch: Uuid,
    name: String,
}

impl Session<'_> {
    fn flag(&self, suffix: &str) -> std::path::PathBuf {
        self.entry
            .target
            .root
            .join(format!("{}.{suffix}", self.run))
    }
    fn mark(&self, suffix: &str, text: &str) -> R<()> {
        let dest = self.flag(suffix);
        let tmp = dest.with_extension(format!("{suffix}.tmp"));
        let mut file = File::create_new(&tmp)?;
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        drop(file);
        fs::rename(tmp, dest)?;
        Ok(())
    }
    fn machine(&self) -> R<(Object, Object, Object)> {
        let e = &self.entry;
        let vm = self
            .h
            .find(VM, Uuid::parse_str(&e.target.vm_id)?, &e.spec.name)?;
        let cfg = self.h.assert_machine(&vm, &e.target.root, &e.spec.name)?;
        let port = self.h.port(&cfg)?;
        Ok((vm, cfg, port))
    }
    fn network(&self, idx: u32, connected: bool, power: Power) -> R<Object> {
        let (vm, cfg, port) = self.machine()?;
        ensure(power.accepts(vm.state()?), "unexpected power state")?;
        let switch = self.h.find(SWITCH, self.switch, &self.name)?;
        ensure(
            self.h.linked(&port, self.switch)? == connected,
            "adapter changed",
        )?;
        self.h.assert_rules(&port, self.entry.network())?;
        let nic = one(self.h.parts(&cfg, NIC)?)?;
        self.h.verify_network(
            &switch,
            idx,
            self.entry.network(),
            connected.then_some(&nic),
        )?;
        Ok(switch)
    }
    fn wait(&self, flag: &str, monitor: Option<(&JoinHandle<()>, u32, bool)>) -> R<Signal> {
        let until = Instant::now() + Duration::from_secs(240);
        let mut next = Instant::now() + Duration::from_secs(5);
        loop {
            ensure(!self.flag("abort").try_exists()?, "controller aborted")?;
            if self.flag(flag).try_exists()? {
                return Ok(Signal::Normal);
            }
            if let Some((relay, idx, connected)) = monitor {
                if self.flag(CHANNEL_LOST).try_exists()? {
                    return Ok(Signal::ChannelLost);
                }
                ensure(!relay.is_finished(), "terminal relay stopped")?;
                if Instant::now() >= next {
                    self.network(idx, connected, Power::Monitoring)?;
                    next = Instant::now() + Duration::from_secs(10);
                }
            } else {
                ensure(Instant::now() < until, "pairing timeout")?
            }
            ensure(
                elevation::exit_code(&self.owner, 400)?.is_none(),
                "owner exited",
            )?;
        }
    }
    fn offline(&self, signal: Signal, run: &str) -> R<bool> {
        let started = Instant::now();
        let deadline = started + Duration::from_secs(SHUTDOWN_SECS.into());
        let mut plan = ShutdownPlan {
            channel_lost: signal == Signal::ChannelLost,
            ..Default::default()
        };
        loop {
            let (vm, _, port) = self.machine()?;
            let linked = self.h.linked(&port, self.switch)?;
            let state = vm.state()?;
            let step = plan.step(linked, state, started.elapsed());
            if step == Shutdown::Confirm {
                self.h.assert_rules(&port, self.entry.network())?;
                super::gpu::host::restore(&self.h, &vm, &self.entry.target, run)?;
                return Ok(plan.independent());
            }
            ensure(Instant::now() < deadline, "shutdown timeout")?;
            // Revalidate after every VMMS transition. A rejected detach
            // never authorizes a shutdown while the adapter is connected.
            match step {
                Shutdown::Detach => {
                    let _ = self.h.detach(port);
                }
                Shutdown::Request => plan.requested = self.h.shutdown(&vm).is_ok(),
                Shutdown::Wait | Shutdown::Confirm => {}
            }
            thread::sleep(Duration::from_millis(400));
        }
    }
    fn dvd(&self, cfg: &Object) -> R<()> {
        let e = &self.entry;
        let drive = one(self.h.subtype(cfg, RES, DVD_DRIVE)?)?;
        let mut media = self.h.subtype(cfg, STORAGE, DVD)?;
        if e.slot != 0 {
            return ensure(media.is_empty(), "unexpected installation DVD");
        }
        let path = e.target.root.join("managed.iso");
        let image = path.to_str().ok_or("invalid image")?;
        if let Some(old) = media.pop() {
            ensure(media.is_empty(), "multiple images")?;
            let locations = old.list("HostResource")?;
            ensure(locations.len() == 1, "missing legacy DVD")?;
            let current = std::path::Path::new(&locations[0]);
            if current == path && vm_read_grant(&path, Uuid::parse_str(&e.target.vm_id)?)? {
                return Ok(());
            }
            ensure(
                current == path || current == e.target.root.join("seed.iso"),
                "unexpected DVD",
            )?;
            self.h.resources("RemoveResourceSettings", None, &[old])?;
        }
        let dvd = self.h.template(DVD)?;
        dvd.put_property("Parent", drive.path()?)?;
        dvd.put_property("HostResource", vec![image.to_owned()])?;
        self.h.add(cfg, dvd)?;
        ensure(
            one(self.h.subtype(cfg, STORAGE, DVD)?)?.list("HostResource")? == [image]
                && vm_read_grant(&path, Uuid::parse_str(&e.target.vm_id)?)?,
            "unconfirmed DVD",
        )
    }

    fn supervise(&self, local: bool, recover: Option<&str>, log: &mut File) -> R<bool> {
        let e = &self.entry;
        let net = e.network();
        let mut service = Service::new(net, &e.spec.name);
        let mut fw = Firewall::new(&e.spec.name, recover.unwrap_or(self.run))?;
        let id = Uuid::parse_str(&e.target.vm_id)?;
        let evidence = format!("VM {id} gen=2");
        if let Some(old) = recover {
            let previous = e.target.root.join(format!("{old}.admin.log"));
            let (vm, _, port) = self.machine()?;
            if !fs::read_to_string(previous).is_ok_and(|s| s.contains(&evidence)) {
                ensure(
                    vm.state()? == 3
                        && !self.h.linked(&port, self.switch)?
                        && !service.exists()?
                        && fw.empty()?,
                    "missing recovery evidence",
                )?;
                self.h.assert_rules(&port, net)?;
                return Ok(false);
            }
            writeln!(log, "{evidence} recovery")?;
            let power = self.offline(Signal::Normal, old);
            let firewall = fw.remove(true);
            let channel = service.remove(true);
            return power.and(firewall).and(channel).map(|()| false);
        }
        for flag in [
            "id",
            "paired",
            "connected",
            "isolated",
            "done",
            CHANNEL_LOST,
            "abort",
            "finished",
            "failed",
        ] {
            ensure(!self.flag(flag).try_exists()?, "reused session")?;
        }
        let alias = format!("vEthernet ({})", self.name);
        let idx = self
            .h
            .adapter(&alias)?
            .ok_or("internal interface missing")?;
        self.network(idx, false, Power::Off)?;
        let (vm, cfg, port) = self.machine()?;
        let disk = delete::verify_disk(&e.target.root)?;
        let proof = e.target.root.join("created.resources.json");
        if proof.try_exists()? {
            let resources: serde_json::Value = serde_json::from_slice(&fs::read(proof)?)?;
            ensure(
                resources["diskId"] == disk.to_string()
                    && resources["vmId"] == id.to_string()
                    && resources["switchId"] == self.switch.to_string(),
                "VM resource identity changed",
            )?;
            ensure(
                vm.state()? == 3 && !self.h.linked(&port, self.switch)?,
                "VM not offline",
            )?;
            if self.h.prepare_stateless_rules(&port, net)? {
                writeln!(
                    log,
                    "corrected generated stateless ACL timeouts while offline"
                )?;
            }
        }
        self.dvd(&cfg)?;
        ensure(
            !service.exists()? && fw.empty()?,
            "previous session present",
        )?;
        writeln!(log, "{evidence} interface {idx}")?;
        log.sync_all()?;
        service.register()?;
        if !local {
            fw.open(&alias, net)?
        }
        self.network(idx, false, Power::Off)?;
        ensure(
            elevation::exit_code(&self.owner, 0)?.is_none(),
            "owner exited",
        )?;
        let result = (|| -> R<Signal> {
            super::gpu::host::start(&self.h, &vm, &e.target, self.run)?;
            self.network(idx, false, Power::Off)?;
            self.h.power_on(&vm)?;
            self.mark("id", &id.to_string())?;
            self.wait("paired", None)?;
            let relay = terminal::relay(id, self.run, &self.owner)?;
            let switch = self.network(idx, false, Power::Running)?;
            if !local {
                self.h.attach(self.machine()?.2, &switch)?;
                thread::sleep(Duration::from_secs(2));
                self.network(idx, true, Power::Running)?;
            }
            self.mark(if local { "isolated" } else { "connected" }, "1")?;
            self.wait("done", Some((&relay, idx, !local)))
        })();
        if let Err(e) = &result {
            let _ = writeln!(log, "operation failed before cleanup: {e}");
        }
        let power = self.offline(result.as_ref().copied().unwrap_or(Signal::Normal), self.run);
        let firewall = fw.remove(false);
        let channel = service.remove(false);
        let independent = power?;
        firewall?;
        channel?;
        result?;
        Ok(independent)
    }
}

fn open<'a>(
    target: Target,
    owner: u32,
    run: &'a str,
    local: bool,
    recover: Option<&str>,
) -> R<Session<'a>> {
    ensure(crate::host::elevated(), "not elevated")?;
    let process = elevation::initiator(owner).map_err(|_| "wrong owner")?;
    desktop::catalog::check_location(&target.root)?;
    let current = state(&target.root)?;
    ensure(
        elevation::locked(&target.root.join("hyperv.lock"))
            && current["vm_id"] == target.vm_id
            && !target.root.join(desktop::DELETING).try_exists()?,
        "wrong registration",
    )?;
    if let Some(old) = recover {
        ensure(
            !local && desktop::run_id(old) && current["run"] == old && current["phase"] != "idle",
            "wrong recovery session",
        )?;
    } else {
        ensure(
            current["run"] == run && current["phase"] == "starting",
            "stale start",
        )?;
    }
    for file in [
        REG,
        "lab.vhdx",
        "managed.iso",
        "created.resources.json",
        "pairing.key",
    ] {
        desktop::catalog::check_location(&target.root.join(file))?;
    }
    let reg: Registration = serde_json::from_slice(&fs::read(target.root.join(REG))?)?;
    reg.check(&target.root)?;
    let entry = target.registered()?;
    ensure(
        reg.vm_id == target.vm_id && reg.network()? == entry.network(),
        "registration mismatch",
    )?;
    let name = format!("{}-Internal", entry.spec.name);
    let switch = delete::switch_id(&entry)?;
    Ok(Session {
        entry,
        owner: process,
        run,
        h: HyperV::connect()?,
        switch,
        name,
    })
}

pub(super) fn elevated(
    target: Target,
    owner: u32,
    run: &str,
    local: bool,
    recover: Option<&str>,
) -> u8 {
    let Ok(session) = open(target, owner, run, local, recover) else {
        return 40;
    };

    let Ok(mut log) = File::create_new(session.flag("admin.log")) else {
        return 40;
    };
    let result = session.supervise(local, recover, &mut log);
    if let Err(e) = &result {
        let _ = writeln!(log, "host operation failed: {e}");
    }
    let success = result.is_ok();
    let confirmation = if matches!(result, Ok(true)) {
        POWERED_OFF
    } else {
        ""
    };
    if !confirmation.is_empty() {
        let _ = writeln!(log, "power off confirmed before host shutdown request");
    }
    let _ = writeln!(log, "finished success={success}");
    if session
        .mark(if success { "finished" } else { "failed" }, confirmation)
        .is_ok()
        && success
    {
        0
    } else {
        41
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn transient_disconnect_and_power_transitions_cannot_confirm_early() {
        use Shutdown::*;
        let mut plan = ShutdownPlan::default();
        assert_eq!(plan.step(true, 2, Duration::ZERO), Detach);
        assert_eq!(plan.step(true, 3, Duration::ZERO), Detach);
        assert_eq!(plan.step(false, 2, Duration::ZERO), Request);
        plan.requested = true;
        for state in [2, 4, 32774, 32769] {
            assert_eq!(plan.step(false, state, POWER_OFF_GRACE), Wait);
        }
        assert_eq!(plan.step(false, 3, POWER_OFF_GRACE), Confirm);
        assert!(!plan.independent());
    }

    #[test]
    fn powered_off_while_monitoring_does_not_relax_boot_preconditions() {
        for state in [3, 4, 32774] {
            assert!(Power::Monitoring.accepts(state));
            assert!(!Power::Running.accepts(state));
            assert_eq!(Power::Off.accepts(state), state == 3);
        }
        for state in [0, 32768, 32769] {
            assert!(!Power::Monitoring.accepts(state));
        }
    }

    #[test]
    fn guest_shutdown_detaches_immediately_then_waits_for_power_off() {
        use Shutdown::*;
        let mut plan = ShutdownPlan {
            channel_lost: true,
            ..Default::default()
        };
        assert_eq!(plan.step(true, 2, Duration::ZERO), Detach);
        assert_eq!(plan.step(false, 2, Duration::from_secs(12)), Wait);
        assert_eq!(plan.step(false, 4, POWER_OFF_GRACE), Wait);
        assert_eq!(plan.step(true, 3, POWER_OFF_GRACE), Detach);
        assert_eq!(plan.step(false, 3, POWER_OFF_GRACE), Confirm);
        assert!(plan.independent());
    }

    #[test]
    fn even_an_inconclusive_host_request_cannot_mask_a_channel_fault() {
        for accepted in [true, false] {
            let mut plan = ShutdownPlan {
                channel_lost: true,
                ..Default::default()
            };
            assert_eq!(plan.step(false, 2, POWER_OFF_GRACE), Shutdown::Request);
            plan.requested = accepted;
            assert_eq!(plan.step(false, 3, POWER_OFF_GRACE), Shutdown::Confirm);
            assert!(!plan.independent());
        }
    }
}
