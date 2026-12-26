//! Foreground owner for the first enrolled Hyper-V Linux VM. A separate
//! process lets an existing WSL desktop and its recovery worker stay running.
#[cfg(windows)]
mod batch;
mod create;
mod delete;
#[cfg(windows)]
mod file_stream;
#[cfg(windows)]
mod gpu;
#[cfg(test)]
#[path = "../../hyperv-guest/src/firewall.rs"]
mod guest_firewall;
mod login;
#[cfg(windows)]
mod maintenance;
mod media;
mod metrics;
#[cfg(windows)]
mod native;
#[cfg(windows)]
mod network;
#[cfg(windows)]
mod provision;
#[cfg(windows)]
mod residence;
#[cfg(windows)]
mod schedule;
#[cfg(windows)]
mod snapshot;
mod status;
#[cfg(windows)]
mod supervisor;
#[cfg(windows)]
mod terminal;
#[cfg(windows)]
mod tools;
mod transport;
#[cfg(windows)]
mod ubuntu;
mod wire;
#[cfg(not(windows))]
mod provision {
    pub(super) fn launch(_: &std::path::Path, _: &super::create::Pending) -> Result<(), String> {
        Err("windows_required".into())
    }
}
use self::transport::Link;
use crate::{
    credential::{self, Protocol},
    desktop_store,
    environment::timezone,
    ingress::{Ingress, Plan},
    managed::{Probe, Runtime, UdpReadiness},
    policy::{Policy, Validated},
};
use clap::Subcommand;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    fs::{self, File},
    io::Write,
    net::{Ipv4Addr, SocketAddrV4},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    },
    time::{Duration, Instant},
};
use wsl_proxyctl::hyperv_desktop::{
    self as desktop, Target,
    catalog::{MachineRecord, Network},
};

const DNS: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 53);
const PORT: u16 = 46739;
const REG: &str = "hyperv.json";
const STATE: &str = desktop::JOURNAL;

#[derive(clap::Args)]
pub(crate) struct Args {
    /// Existing isolated VM directory, including the pairing material.
    #[arg(long)]
    root: PathBuf,
    /// Guard asynchronous desktop actions against a replaced registration.
    #[arg(long)]
    expected_vm: Option<uuid::Uuid>,
    /// Never apply a stale confirmation to another session.
    #[arg(long)]
    expected_run: Option<String>,
    #[command(subcommand)]
    action: Action,
}

#[derive(Subcommand)]
enum Action {
    /// Probe a single residential profile from stdin, without a machine or session.
    #[cfg(windows)]
    CheckResidence,
    /// Run the per-user background scheduler without a desktop window.
    #[cfg(windows)]
    Manager {
        #[arg(long, hide = true)]
        resume: Option<String>,
    },
    /// Store the selected machine's schedule without changing its guest profile.
    #[cfg(windows)]
    Schedule,
    /// Evaluate enrolled plans using the Windows local clock.
    #[cfg(windows)]
    Scheduled {
        #[arg(long)]
        launch: String,
    },
    /// Process one explicitly selected set from stdin, one machine at a time.
    #[cfg(windows)]
    Batch,
    /// Provision a new isolated machine from verified local installation media.
    Create,
    /// Apply CPU, RAM and expansion-only disk changes while powered off.
    Resize,
    /// Save a verified offline disk and account configuration to a fresh directory.
    Backup,
    /// Copy an offline machine with new Hyper-V, network and SSH identities.
    Clone,
    /// Restore a backup as a new, independently enrolled machine.
    Restore,
    /// Transfer a regular file or a directory through this session's private SSH channel.
    #[cfg(windows)]
    Transfer,
    /// Check the selected VM without starting it or taking over an offline VM.
    #[cfg(windows)]
    Diagnose,
    /// Refresh managed DNS and forwarding only inside this active VM.
    #[cfg(windows)]
    Repair,
    /// Queue Ubuntu guest setup on this active, verified session only.
    #[cfg(windows)]
    OptimizeUbuntu,
    #[cfg(windows)]
    #[command(hide = true)]
    MaintenanceHost {
        owner: u32,
        #[arg(long)]
        resize: bool,
    },
    /// Permanently remove an enrolled, powered-off VM, its disk and private data.
    Delete,
    /// Internal UAC companion. Only the initiating controller unlinks files.
    #[cfg(windows)]
    #[command(hide = true)]
    DeleteHost {
        owner: u32,
        slot: u8,
        name: String,
    },
    #[cfg(windows)]
    #[command(hide = true)]
    ProvisionHost {
        owner: u32,
        slot: u8,
    },
    #[cfg(windows)]
    #[command(hide = true)]
    Supervise {
        owner: u32,
        #[arg(long)]
        local: bool,
        #[arg(long)]
        recover: Option<String>,
    },
    #[cfg(windows)]
    #[command(hide = true)]
    TerminalProxy,
    /// Store a VM ID and references only. No passwords are copied.
    Register {
        #[arg(long)]
        vm_id: uuid::Uuid,
        #[arg(long)]
        profile: PathBuf,
        // Accept the old CLI option without reading or running its contents.
        #[arg(long, hide = true)]
        scripts: Option<PathBuf>,
    },
    /// Offline configuration and bind check, without starting the guest.
    Preflight,
    /// Save the desktop's settings from stdin under the VM owner lock.
    Configure,
    /// Validate or replace only this machine's residential settings.
    SetProxy {
        #[arg(long)]
        check: bool,
    },
    /// Make this enrolled VM visible in the current user's desktop.
    LinkDesktop,
    /// Run until a stop request or loss of protection.
    Start,
    /// Run a login-only session without ever connecting a network adapter.
    Local,
    /// Replace the paired guest service on a disconnected maintenance boot.
    #[cfg(windows)]
    UpgradeGuest,
    /// Exercise the production path, inject VM-only faults, then shut down.
    Verify,
    Status,
    /// Request a fresh, guest-originated exit check in the current session.
    Probe,
    Stop,
    /// Reconcile an interrupted session after its owner has exited.
    Recover,
}

#[derive(Serialize, Deserialize)]
struct Registration {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    machine: Option<MachineRecord>,
    vm_id: String,
    profile: PathBuf,
    #[serde(default)]
    proxy_ready: bool,
    #[serde(default)]
    database: bool,
    #[serde(default)]
    protocol: Protocol,
}

impl Registration {
    fn network(&self) -> Result<Network, String> {
        Network::for_slot(self.machine.as_ref().map_or(0, |m| m.slot))
    }
    fn with_proxy(&self, settings: &desktop_store::ResidentialSettings) -> Result<Policy, String> {
        let installed = create::installed_policy()?;
        Self::residential_policy(installed.as_deref().unwrap_or(&self.profile), settings)
    }

    fn residential_policy(
        path: &Path,
        settings: &desktop_store::ResidentialSettings,
    ) -> Result<Policy, String> {
        let mut profile = desktop_store::read_only_policy(path)?;
        profile.set_credential("hyperv-residence".into());
        let checked = Validated::new(profile).map_err(|_| "vm_policy_invalid")?;
        let secret = credential::from_settings(settings).map_err(|_| "vm_proxy_invalid")?;
        Policy::assemble_for_store(checked, secret).map_err(|_| "vm_policy_conflict".into())
    }

    fn check(&self, root: &Path) -> Result<(), String> {
        if uuid::Uuid::parse_str(&self.vm_id).is_err()
            || !root.join("lab.vhdx").is_file()
            || (self.machine.is_none() && !root.join("managed.iso").is_file())
            || fs::metadata(root.join("pairing.key"))
                .map(|m| m.len())
                .unwrap_or(0)
                != 32
        {
            return Err("vm_material_missing".into());
        }
        if let Some(record) = &self.machine
            && (record.vm_id != self.vm_id || record.target()?.root != root)
        {
            return Err("vm_identity_changed".into());
        }
        Ok(())
    }
}

fn event(step: &str, result: Value) {
    // An observer can close or restart without taking down the VM owner.
    let _ = writeln!(
        std::io::stdout(),
        "{}",
        json!({"step":step,"result":result})
    );
}

fn save(root: &Path, name: &str, value: impl Serialize) -> Result<(), String> {
    let temp = root.join(format!("{}.tmp", uuid::Uuid::new_v4()));
    let mut file = File::create_new(&temp).map_err(|_| "vm_record_create")?;
    serde_json::to_writer(&mut file, &value).map_err(|_| "vm_record_encode")?;
    file.flush()
        .and_then(|_| file.sync_all())
        .map_err(|_| "vm_record_sync")?;
    drop(file);
    fs::rename(temp, root.join(name)).map_err(|_| "vm_record_replace".into())
}

fn state(root: &Path) -> Result<Value, String> {
    match fs::read(root.join(STATE)) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|_| "vm_invalid_journal".into()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(json!({"phase":"idle"})),
        Err(_) => Err("vm_state_unavailable".into()),
    }
}

fn marker(root: &Path, run: &str) -> PathBuf {
    root.join(format!("{run}.stop"))
}

fn channel_lost(why: &str) -> bool {
    matches!(why, "vm_channel_lost" | "vm_channel_closed")
}

fn record_phase(target: &Target, run: &str, phase: &str) -> Result<(), String> {
    save(
        &target.root,
        STATE,
        json!({"vm_id":target.vm_id,"run":run,"phase":phase}),
    )
}

fn finish_session(
    target: &Target,
    run: &str,
    ready: bool,
    mut result: Result<(), String>,
    close: impl FnOnce(bool) -> Result<bool, String>,
) -> Result<(), String> {
    // Never turn a failed startup, guard check, or verification into success.
    let lost = ready && result.as_ref().is_err_and(|why| channel_lost(why));
    let stopping = lost.then(|| record_phase(target, run, "stopping"));
    let independent = close(lost).inspect_err(|_| {
        if let Err(reason) = &result {
            event("failed_before_cleanup", json!({"reason":reason}));
        }
    })?;
    if lost && independent {
        // The scheduler uses the same run-specific marker for a desktop
        // stop. Publish it before idle so retries cannot restart this VM.
        let stop = marker(&target.root, run);
        match File::create_new(&stop) {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && stop.is_file() => {}
            Err(_) => return Err("vm_stop_signal_failed".into()),
        }
        result = Ok(());
        #[cfg(windows)]
        schedule::notice(
            target,
            run,
            "会话",
            "信息",
            "已确认虚拟机关机，网络和管理通道已清理",
        );
    }
    record_phase(target, run, "idle")?;
    stopping.transpose()?;
    event(
        "offline",
        json!({"run":run,"vm_disconnected":true,"success":result.is_ok()}),
    );
    result
}

pub(crate) fn execute(args: Args) -> Result<u8, String> {
    #[cfg(windows)]
    if let Action::Manager { ref resume } = args.action {
        if args.expected_vm.is_some()
            || args.expected_run.is_some()
            || args.root != desktop::catalog::pool()?
        {
            return Err("vm_identity_changed".into());
        }
        return desktop::manager::run(resume.as_deref()).map(|_| 0);
    }
    #[cfg(windows)]
    if let Action::DeleteHost { owner, slot, name } = args.action {
        let target = Target {
            root: args.root,
            vm_id: args.expected_vm.ok_or("vm_identity_changed")?.to_string(),
        };
        return Ok(delete::elevated(
            target,
            args.expected_run.as_deref(),
            owner,
            slot,
            &name,
        ));
    }
    #[cfg(windows)]
    match args.action {
        Action::MaintenanceHost { owner, resize } => {
            let target = Target {
                root: args.root,
                vm_id: args.expected_vm.ok_or("vm_identity_changed")?.to_string(),
            };
            return Ok(maintenance::elevated(
                target,
                args.expected_run.as_deref(),
                owner,
                resize,
            ));
        }
        Action::TerminalProxy => {
            let id = args.expected_vm.ok_or("vm_identity_changed")?;
            let run = args
                .expected_run
                .as_deref()
                .filter(|r| desktop::run_id(r))
                .ok_or("vm_missing_run")?;
            return Ok(if terminal::proxy(id, run).is_ok() {
                0
            } else {
                1
            });
        }
        Action::ProvisionHost { owner, slot } => {
            return Ok(provision::elevated(
                &args.root,
                slot,
                owner,
                args.expected_run.as_deref(),
            ));
        }
        Action::Supervise {
            owner,
            local,
            ref recover,
        } => {
            let target = Target {
                root: args.root,
                vm_id: args.expected_vm.ok_or("vm_identity_changed")?.to_string(),
            };
            let run = args
                .expected_run
                .as_deref()
                .filter(|s| desktop::run_id(s))
                .ok_or("vm_missing_run")?;
            return Ok(supervisor::elevated(
                target,
                owner,
                run,
                local,
                recover.as_deref(),
            ));
        }
        _ => {}
    }
    // An owner lives until shutdown. Pin its journal to the new run before
    // starting it, even if another run has replaced the state file on exit.
    let run = uuid::Uuid::new_v4().simple().to_string()[..12].to_string();
    #[cfg(windows)]
    let audit = schedule::Audit::begin(&args, &run);
    let result = command(args, run);
    #[cfg(windows)]
    if let Some(audit) = audit {
        audit.finish(&result)
    }
    result.map(|()| 0)
}

fn command(args: Args, run: String) -> Result<(), String> {
    if !cfg!(windows) {
        return Err("windows_required".into());
    }
    let root = std::path::absolute(args.root).map_err(|_| "vm_root_invalid")?;
    #[cfg(windows)]
    if matches!(args.action, Action::Batch | Action::CheckResidence) {
        if args.expected_vm.is_some()
            || args.expected_run.is_some()
            || root != desktop::catalog::pool()?
        {
            return Err("vm_identity_changed".into());
        }
        return if matches!(args.action, Action::CheckResidence) {
            residence::execute()
        } else {
            batch::execute()
        };
    }
    #[cfg(windows)]
    if let Action::Scheduled { launch } = &args.action {
        if root != desktop::catalog::pool()?
            || args.expected_vm.is_some() != args.expected_run.is_some()
        {
            return Err("vm_identity_changed".into());
        }
        return schedule::tick(launch, args.expected_vm, args.expected_run.as_deref());
    }
    #[cfg(windows)]
    if matches!(args.action, Action::Schedule) {
        let t = Target {
            root,
            vm_id: args.expected_vm.ok_or("vm_identity_changed")?.to_string(),
        };
        return schedule::save(t, args.expected_run.as_deref().ok_or("vm_missing_run")?);
    }
    #[cfg(windows)]
    if matches!(args.action, Action::Restore) {
        if args.expected_vm.is_some() || args.expected_run.is_some() {
            return Err("vm_identity_changed".into());
        }
        return snapshot::restore(root);
    }
    if matches!(args.action, Action::Create) {
        if args.expected_vm.is_some() || args.expected_run.is_some() {
            return Err("vm_identity_changed".into());
        }
        return create::execute(root);
    }
    desktop::catalog::check_location(&root)?;
    #[cfg(windows)]
    if matches!(
        args.action,
        Action::Transfer | Action::Diagnose | Action::Repair | Action::OptimizeUbuntu
    ) {
        let t = Target {
            root,
            vm_id: args.expected_vm.ok_or("vm_identity_changed")?.to_string(),
        };
        return tools::execute(t, args.expected_run.as_deref(), args.action);
    }
    let deleting = matches!(args.action, Action::Delete);
    let maintenance = matches!(args.action, Action::Backup | Action::Clone | Action::Resize);
    if maintenance && (args.expected_vm.is_none() || args.expected_run.is_none()) {
        return Err("vm_session_changed".into());
    }
    if deleting && args.expected_vm.is_none() {
        return Err("vm_identity_changed".into());
    }
    let lock = File::options()
        .read(true)
        .write(true)
        .create(!deleting && !maintenance)
        .truncate(false)
        .open(root.join("hyperv.lock"))
        .map_err(|_| "vm_root_unavailable")?;
    // Two status readers must not mistake one another for a running owner.
    let reservation = if matches!(args.action, Action::Status) {
        lock.try_lock_shared()
    } else {
        lock.try_lock()
    };
    let busy = match reservation {
        Ok(()) => false,
        Err(fs::TryLockError::WouldBlock) => true,
        Err(_) => return Err("vm_lock_error".into()),
    };
    let previous = state(&root)?;
    let idle = previous["phase"] == "idle";
    let prior = previous["run"].as_str().filter(|s| desktop::run_id(s));
    if let Some(vm) = args.expected_vm {
        let target = Target {
            root: root.clone(),
            vm_id: vm.to_string(),
        };
        #[cfg(windows)]
        if !busy
            && idle
            && matches!(args.action, Action::Resize)
            && previous["vm_id"] == target.vm_id
            && prior == args.expected_run.as_deref()
            && !root
                .join(desktop::DELETING)
                .try_exists()
                .map_err(|_| "vm_state_unavailable")?
        {
            maintenance::resume(&target, prior.ok_or("vm_missing_run")?)?;
        }
        if previous["vm_id"] != target.vm_id || target.registered().is_err() {
            return Err("vm_identity_changed".into());
        }
        if matches!(args.action, Action::Stop | Action::Recover | Action::Probe)
            && args.expected_run.is_none()
        {
            return Err("vm_missing_run".into());
        }
    }
    if args
        .expected_run
        .as_deref()
        .is_some_and(|expected| Some(expected) != prior)
    {
        return Err("vm_session_changed".into());
    }
    if matches!(args.action, Action::Status) {
        let phase = status::phase(&root, &previous, busy)?;
        event(
            "status",
            json!({"phase":phase,
                               "owner_running":busy,"run":prior,"vm_id":previous["vm_id"]}),
        );
        return Ok(());
    }
    if matches!(args.action, Action::Probe) {
        if status::phase(&root, &previous, busy)? != "active" {
            return Err("vm_not_active".into());
        }
        let run = prior.ok_or("vm_missing_run")?;
        fs::write(root.join(format!("{run}.probe")), b"probe")
            .map_err(|_| "vm_probe_request_failed")?;
        event("probe_requested", json!(true));
        return Ok(());
    }
    if matches!(args.action, Action::Stop) {
        if args.expected_vm.is_some()
            && (!busy || !matches!(previous["phase"].as_str(), Some("active" | "local")))
        {
            return Err("vm_session_changed".into());
        }
        if !busy {
            if !idle {
                return Err("vm_recovery_required".into());
            }
            event("stopped", json!(true));
            return Ok(());
        }
        fs::write(
            marker(&root, prior.ok_or("vm_owner_initializing")?),
            b"stop",
        )
        .map_err(|_| "vm_stop_request_failed")?;
        for _ in 0..360 {
            if lock.try_lock().is_ok() {
                if state(&root)?["phase"] != "idle" {
                    return Err("vm_shutdown_unconfirmed".into());
                }
                event("stopped", json!(true));
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(500));
        }
        return Err("vm_stop_timeout".into());
    }
    if busy {
        return Err("vm_busy".into());
    }
    if !idle && !matches!(args.action, Action::Recover) {
        return Err("vm_recovery_required".into());
    }
    if !deleting
        && root
            .join(desktop::DELETING)
            .try_exists()
            .map_err(|_| "vm_state_unavailable")?
    {
        return Err("vm_delete_incomplete".into());
    }
    if let Action::Register {
        vm_id,
        profile,
        scripts: _,
    } = args.action
    {
        let absolute = |p| std::path::absolute(p).map_err(|_| "vm_path_invalid");
        let reg = Registration {
            machine: None,
            vm_id: vm_id.to_string(),
            profile: absolute(profile)?,
            proxy_ready: false,
            database: false,
            protocol: Protocol::default(),
        };
        reg.check(&root)?;
        if root
            .join("hyperv.sqlite")
            .try_exists()
            .map_err(|_| "vm_database_error")?
        {
            return Err("vm_settings_stale".into());
        }
        save(&root, REG, &reg)?;
        save(&root, STATE, json!({"phase":"idle","vm_id":reg.vm_id}))?;
        event(
            "registered",
            json!({"vm_id":reg.vm_id,"protocol":reg.protocol,"port":PORT}),
        );
        return Ok(());
    }
    let reg: Registration =
        serde_json::from_slice(&fs::read(root.join(REG)).map_err(|_| "vm_not_registered")?)
            .map_err(|_| "vm_registration_invalid")?;
    if args
        .expected_vm
        .is_some_and(|vm| vm.to_string() != reg.vm_id)
    {
        return Err("vm_identity_changed".into());
    }
    let target = Target {
        root: root.clone(),
        vm_id: reg.vm_id.clone(),
    };
    if deleting {
        return delete::execute(target, &reg, args.expected_run.as_deref(), lock);
    }
    if !matches!(args.action, Action::Resize | Action::Recover)
        && (root
            .join("hardware.pending.json")
            .try_exists()
            .map_err(|_| "vm_state_unavailable")?
            || root
                .join("hardware.applied.json")
                .try_exists()
                .map_err(|_| "vm_state_unavailable")?)
    {
        return Err("vm_hardware_pending".into());
    }
    #[cfg(windows)]
    if maintenance {
        let pool = desktop::catalog::pool()?;
        let _allocation = create::lock_pool(&pool)?;
        let current = prior.ok_or("vm_missing_run")?;
        return maintenance::execute(target, reg, current, args.action);
    }
    reg.check(&root)?;
    if reg.machine.is_some() {
        let entry = target.registered()?;
        if !reg
            .machine
            .as_ref()
            .is_some_and(|r| r.spec == entry.spec && r.slot == entry.slot)
        {
            return Err("vm_identity_changed".into());
        }
    }
    if matches!(args.action, Action::Configure | Action::SetProxy { .. }) {
        if args.expected_vm.is_none() || previous["vm_id"] != reg.vm_id {
            return Err("vm_identity_changed".into());
        }
        if let Action::SetProxy { check } = args.action {
            if prior.is_none() || args.expected_run.is_none() {
                return Err("vm_missing_run".into());
            }
            return login::set_proxy(&target, reg, check);
        }
        return login::configure(&target, reg, login::input()?);
    }
    if matches!(args.action, Action::LinkDesktop) {
        if previous["vm_id"] != reg.vm_id {
            return Err("vm_identity_changed".into());
        }
        let dir = desktop::directory()?;
        let target = Target {
            root,
            vm_id: reg.vm_id,
        };
        if Target::load()?.is_some_and(|existing| existing != target) {
            return Err("vm_desktop_already_linked".into());
        }
        fs::create_dir_all(&dir).map_err(|_| "vm_pointer_unavailable")?;
        save(&dir, desktop::POINTER, &target)?;
        event(
            "desktop_linked",
            json!({"vm_id":target.vm_id,"name":desktop::NAME}),
        );
        return Ok(());
    }
    let record = |phase: &str| record_phase(&target, &run, phase);
    if matches!(args.action, Action::Recover) {
        if !idle {
            if previous["vm_id"] != reg.vm_id {
                return Err("vm_recovery_mismatch".into());
            }
            Link::open(
                &root,
                &reg,
                &run,
                Some(prior.ok_or("vm_missing_run")?),
                false,
            )?;
            record("idle")?;
        }
        event("recovered", json!(true));
        return Ok(());
    }
    let mut profile = target
        .profile()?
        .filter(|_| reg.database)
        .ok_or("vm_settings_required")?;
    #[cfg(windows)]
    if matches!(args.action, Action::UpgradeGuest) {
        if args.expected_vm.is_none()
            || prior.is_none()
            || args.expected_run.is_none()
            || profile.host_key.is_none()
        {
            return Err("vm_identity_changed".into());
        }
        let machine = reg.machine.as_ref().ok_or("vm_identity_changed")?;
        desktop::resources::preflight(&root, machine.spec.memory_gb)?;
        record("starting")?;
        // The supervisor enforces a detached NIC throughout. An old agent's
        // isolated command cannot enumerate interfaces once Docker starts.
        // The uploaded maintenance binary checks the NIC and both routes
        // itself before replacing anything. Never publish a login session.
        let link = Link::open(&root, &reg, &run, None, true).inspect_err(|why| {
            if why == "uac_cancelled" {
                let _ = record("idle");
            }
        })?;
        let result = login::prepare(&target, &mut profile, &link, &run)
            .and_then(|()| snapshot::upgrade_guest(&target, &profile));
        link.close()?;
        record("idle")?;
        result?;
        event("guest_upgraded", json!({"run":run,"vm_disconnected":true}));
        return Ok(());
    }
    let settings: desktop_store::ResidentialSettings =
        serde_json::from_value(profile.residential.clone()).map_err(|_| "vm_database_error")?;
    if settings.protocol != reg.protocol || settings.is_blank() == reg.proxy_ready {
        return Err("vm_settings_stale".into());
    }
    let local = matches!(args.action, Action::Local);
    #[cfg(windows)]
    let component = wsl_proxyctl::paths::program_dir()
        .and_then(|dir| wsl_proxyctl::installer::components::label(&dir))
        .ok();
    #[cfg(not(windows))]
    let component = Option::<String>::None;
    if !local && settings.is_blank() && !matches!(args.action, Action::Preflight) {
        return Err("vm_proxy_missing".into());
    }
    #[cfg(windows)]
    desktop::resources::preflight(&root, reg.machine.as_ref().map_or(4, |r| r.spec.memory_gb))?;
    #[cfg(windows)]
    if !matches!(args.action, Action::Preflight) && target.gpu_p()? {
        gpu::prepare(&target, &reg, &mut profile, &run)?;
    }
    if local || settings.is_blank() {
        if !local {
            event("offline_preflight", json!({"local":true,"passed":true}));
            return Ok(());
        }
        record("starting")?;
        let link = match Link::open(&root, &reg, &run, None, true) {
            Ok(link) => link,
            Err(e) => {
                if e == "uac_cancelled" {
                    record("idle")?;
                }
                return Err(e);
            }
        };
        let mut published = false;
        let result = (|| -> Result<(), String> {
            link.expect(json!(["isolated"]))?;
            login::prepare(&target, &mut profile, &link, &run)?;
            let mut monitor = metrics::Monitor::default();
            while !marker(&root, &run).exists() {
                link.expect(json!(["isolated"]))?;
                save(
                    &root,
                    STATE,
                    json!({"vm_id":reg.vm_id,"run":run,"phase":"local","live":{"component":component,"login":true,"isolated":true,"system":link.system(),"resources":monitor.read(&target,&run)}}),
                )?;
                if !published {
                    #[cfg(windows)]
                    schedule::notice(&target, &run, "会话", "信息", "本地启动就绪，网卡已断开");
                    event(
                        "local",
                        json!({"vm_id":reg.vm_id,"run":run,"network":false}),
                    );
                    published = true;
                }
                std::thread::sleep(Duration::from_secs(2));
            }
            record("stopping")
        })();
        return finish_session(&target, &run, published, result, |lost| {
            link.close_session(lost)
        });
    }
    let mut policy = reg.with_proxy(&settings)?;
    let net = reg.network()?;
    if !crate::ports::check(
        net.host,
        std::num::NonZeroU16::new(net.ingress.port()).unwrap(),
    )
    .available()
    {
        return Err("vm_ingress_unavailable".into());
    }
    if matches!(args.action, Action::Preflight) {
        event(
            "offline_preflight",
            json!({"port":net.ingress.port(),"protocol":reg.protocol,"passed":true}),
        );
        return Ok(());
    }
    let verify = matches!(args.action, Action::Verify);
    let dir = root.join("dns").join(&reg.vm_id);
    fs::create_dir_all(&dir).map_err(|_| "vm_dns_store_unavailable")?;
    // Same selection and limits as the desktop. No WSL row is imported.
    if reg.machine.is_some() {
        policy.enable_vm_udp_recovery();
    }
    policy.prefer_direct_residential();
    let runtime = Runtime::for_vm(policy, &dir)?;
    event(
        "policy",
        json!({"path":runtime.policy.residential_path(),"protocol":reg.protocol,"run":run}),
    );
    let exit = timezone::exit_info(&runtime).map_err(|_| "vm_exit_timezone_unavailable")?;
    let ip = exit.ip.ok_or("vm_exit_ip_missing")?;
    // The server accepting SOCKS connections and its public egress may
    // differ. Compare the guest's independent observation to this baseline.
    event(
        "residential_baseline",
        json!({"known":true,"matches_endpoint":runtime.policy.matches_residence(ip)}),
    );
    record("starting")?;
    let link = match Link::open(&root, &reg, &run, None, false) {
        Ok(link) => link,
        Err(e) => {
            if e == "uac_cancelled" {
                record("idle")?;
            }
            return Err(e);
        }
    };
    let mut published = false;
    let mut ingress = None;
    let result = (|| {
        // The same resolver and ingress serve the VM, dockerd and its
        // containers. Disable *all* direct exceptions before binding them.
        if link.system()["docker"] == true {
            runtime.policy.restrict_vm_to_residential(ip)?;
            event("docker", json!({"residential_only":true}));
            #[cfg(windows)]
            schedule::notice(
                &target,
                &run,
                "网络",
                "信息",
                "已识别 Docker，本次虚拟机接管仅使用住宅代理，停用直连白名单",
            );
        }
        // Verify the guest's zoneinfo target while the startup guard is still
        // closed. Never use the host clock, the proxy server's address or a
        // previous session's saved timezone as a substitute.
        let sync_zone = || {
            link.expect(json!(["timezone", exit.timezone]))
                .map_err(|why| {
                    if channel_lost(&why) {
                        why
                    } else {
                        "vm_timezone_unconfirmed".into()
                    }
                })
        };
        sync_zone()?;
        login::prepare(&target, &mut profile, &link, &run)?;
        let cookie = uuid::Uuid::new_v4().as_u128() as u32 | 1;
        let plan = Plan {
            target: format!("hyperv:{}", reg.vm_id),
            guest: net.guest,
            ingress: net.ingress,
            origins: vec![],
            cookie,
            system_dns: Some(DNS),
            ipv6: None,
            isolated_vm: true,
        };
        let channel = Arc::clone(&link);
        let mark = Arc::new(AtomicU32::new(cookie));
        let lookup_mark = Arc::clone(&mark);
        let entry = ingress.insert(Ingress::bind_vm(
            &plan,
            Arc::clone(&runtime),
            Arc::new(move |batch| channel.lookup(lookup_mark.load(Ordering::Acquire), batch)),
        )?);
        link.apply("prepare", cookie, &runtime)?;
        event(
            "probing",
            json!({"rules_installed":true,"timezone_verified":true}),
        );
        let mut attempts = Vec::new();
        let udp = if reg.machine.is_some() {
            UdpReadiness::ProvisionedVm(&mut attempts)
        } else {
            UdpReadiness::Once
        };
        let mut https_attempt = 0;
        let mut probe_failures = Vec::new();
        let ready = runtime.verify_over(DNS, cookie, udp, |probe| {
            let (kind, name) = match probe {
                Probe::Dns { name, tcp } => (if tcp { "dns_tcp" } else { "dns_udp" }, name),
                Probe::Https(name) => {
                    https_attempt += 1;
                    ("https", name)
                }
            };
            let mut intact = || {
                entry.health().map_err(|_| "vm_ingress_failed")?;
                if marker(&root, &run).exists() {
                    return Err("vm_stop_requested".into());
                }
                if entry.vm_isolation(&runtime)["enforced"] != true {
                    return Err("vm_isolation_blocked".into());
                }
                link.expect(json!(["healthy", cookie]))
            };
            intact()?;
            let started = Instant::now();
            let before = entry.vm_failed_connects();
            let dns_before = runtime.dns.vm_failures();
            let result = link.probe_while(kind, name, &mut intact);
            if result.is_err() {
                let failure = json!({"probe":kind,"attempt":https_attempt.max(1),
                    "elapsed_ms":started.elapsed().as_millis(),
                    "tcp_connect_failures":entry.vm_failed_connects().saturating_sub(before),
                    "dns_failures":runtime.dns.vm_failures().saturating_sub(dns_before),
                    "isolation":entry.vm_isolation(&runtime)});
                event("startup_probe_failed", failure.clone());
                probe_failures.push(failure);
            }
            result
        });
        if !probe_failures.is_empty() {
            let report = json!({"run":run,"path":runtime.policy.residential_path(),"failures":probe_failures});
            if save(&root, &format!("{run}.probes.json"), &report).is_err() {
                event("probe_report_unavailable", json!({"run":run}));
            }
        }
        if !attempts.is_empty() {
            // A GUI launch drains stdout. Retain the bounded, redacted report
            // even if a subsequent HTTPS check fails or the VM shuts down.
            let report = json!({"run":run,"path":runtime.policy.residential_path(),"attempts":attempts,
                "residential_only":runtime.policy.residential_only(),
                "udp_supported":ready.as_ref().ok().map(|r| r.udp_supported)});
            if save(&root, &format!("{run}.udp.json"), &report).is_err() {
                event("udp_report_unavailable", json!({"run":run}));
            }
            event("udp_probe", report);
        }
        let ready = ready?;
        event(
            "ready",
            json!({"dns_tcp":ready.fresh_tcp_dns,"dns_udp":ready.fresh_udp_dns,
            "https":ready.https_status,"fake_ip":ready.fake_ip,"udp_supported":ready.udp_supported}),
        );
        let started = Instant::now();
        let (peer, _) = check_exit(&link, &runtime, ip)?;
        // Ordinary guest processes stay fenced until both DNS transports
        // and the guest's authenticated public exit have been verified.
        allow_after_checks(&link, &runtime, entry, &mark)?;
        let exit_ms = started.elapsed().as_millis() as u64;
        // Only publish a verified pair after the guest reported the same
        // public exit. This file is advisory and never drives a later boot.
        if save(
            &root,
            desktop::LAST_ZONE,
            json!({"vm_id":reg.vm_id,"run":run,"timezone":exit.timezone}),
        )
        .is_err()
        {
            event("zone_history_unavailable", json!({"run":run}));
        }
        if verify {
            record("verifying")?;
            verify_faults(&link, &runtime, entry, &mark, peer, ip, ready.udp_supported)?;
        } else {
            let probe = root.join(format!("{run}.probe"));
            let stop = marker(&root, &run);
            let mut next_sample = Instant::now();
            let mut checks = ExitChecks::new(Instant::now());
            let mut pressure = Failures::new(entry.vm_failed_connects(), runtime.dns.vm_failures());
            checks.latency = Some(exit_ms);
            let mut monitor = metrics::Monitor::default();
            #[cfg(windows)]
            let mut ubuntu = ubuntu::Job::new(&target);
            // Guest TLS and DNS probes can take longer than the desktop's
            // freshness limit. Keep validating the guard during the wait.
            let mut pulse = |checks: &ExitChecks, force: bool| -> Result<(), String> {
                entry.health().map_err(|_| "vm_ingress_failed")?;
                link.expect(json!(["healthy", mark.load(Ordering::Acquire)]))?;
                if force || Instant::now() >= next_sample {
                    let isolation = entry.vm_isolation(&runtime);
                    if isolation["enforced"] != true {
                        #[cfg(windows)]
                        schedule::notice(
                            &target,
                            &run,
                            "网络",
                            "错误",
                            "住宅代理隔离检查失败，已拒绝违规直连并停止接管",
                        );
                        event("isolation_blocked", isolation);
                        return Err("vm_isolation_blocked".into());
                    }
                    // Publish active before the first SSH connection via terminal-proxy.
                    #[cfg(windows)]
                    let setup = ubuntu.sample(&target, &run, checks.retry == 0 && !stop.exists());
                    #[cfg(not(windows))]
                    let setup = Value::Null;
                    // Only the verified public exit and aggregate metrics. No queries or credentials.
                    let info = entry.diagnostics();
                    let mut counters = info["counters"].clone();
                    if let Some(recovery) = runtime.policy.vm_udp_recovery() {
                        counters["udp_association"] = recovery;
                    }
                    save(
                        &root,
                        STATE,
                        json!({
                            "vm_id":reg.vm_id,"run":run,"phase":"active",
                            "live":{"healthy":info["healthy"], "login":true, "traffic":info["traffic"],
                                "resources":monitor.read(&target,&run),"component":component,"ubuntu_setup":setup,
                                "exit_ip":ip,"country":exit.country,"exit_ms":checks.latency,
                                "timezone":exit.timezone,"system":link.system(),"residential_path":runtime.policy.residential_path(),
                                "counters":counters,"active_tcp":info["active_tcp"],"isolation":isolation,
                                "network_tools":true,"udp":runtime.udp_chain_refusal().is_none(), "dns_ms":ready.dns_latency_ms,
                                "https":ready.https_status,"exit_checks":checks.confirmed,
                                "exit_retry":checks.retry,"exit_recoveries":checks.recoveries,
                                "exit_issue":checks.issue,"exit_retry_secs":checks.retry_secs(Instant::now())}
                        }),
                    )?;
                    next_sample = Instant::now() + Duration::from_secs(2);
                }
                Ok(())
            };
            pulse(&checks, true)?;
            #[cfg(windows)]
            schedule::notice(
                &target,
                &run,
                "网络",
                "信息",
                if ready.udp_supported {
                    "接管就绪，DNS、HTTPS、出口和 UDP 通过"
                } else {
                    "接管就绪，DNS、HTTPS 和出口通过，普通 UDP 阻断"
                },
            );
            event("active", json!({"run":run,"vm_id":reg.vm_id}));
            published = true;
            let mut warmup = runtime.dns.vm_warmup();
            while !stop.exists() {
                pulse(&checks, false)?;
                #[cfg(windows)]
                // Repeated diagnostics must not starve a scheduled recovery.
                if (checks.retry == 0 || !checks.due(Instant::now(), false))
                    && let Some(job) = network::take(&root, &run, &target.vm_id)
                {
                    let mut keep_alive = || {
                        if stop.exists() {
                            return Err("vm_stop_requested".into());
                        }
                        pulse(&checks, false)
                    };
                    // A repair must never activate a quarantined guest.
                    if checks.retry != 0 {
                        let _ = job.reply(
                            &root,
                            json!({"phase":"active","guard":true,"repair":job.repair,
                            "isolation":entry.vm_isolation(&runtime),"exit":false,"rechecking":true,
                            "exit_retry":checks.retry,"exit_issue":checks.issue}),
                        );
                        continue;
                    }
                    let report = network::probe(
                        &job,
                        &link,
                        &runtime,
                        mark.load(Ordering::Acquire),
                        ip,
                        &mut keep_alive,
                    );
                    if stop.exists() {
                        break;
                    }
                    let mut report = report?;
                    checks.latency = report["exit_ms"].as_u64();
                    if let Some(reason) = network::outage(&report) {
                        hold_for_checks(&link, &runtime, entry, &mark)?;
                        checks.record(Instant::now(), Err(reason.into()))?;
                        checks.notify(&target, &run);
                    } else {
                        checks.record(Instant::now(), Ok(()))?;
                        sync_zone()?;
                    }
                    report["isolation"] = entry.vm_isolation(&runtime);
                    pulse(&checks, true)?;
                    // A vanished viewer must not interrupt a running owner.
                    let _ = job.reply(&root, report);
                }
                let requested = probe.is_file();
                let early = pressure.trigger(
                    Instant::now(),
                    entry.vm_failed_connects(),
                    runtime.dns.vm_failures(),
                );
                if checks.due(Instant::now(), requested || early) {
                    if requested {
                        fs::remove_file(&probe).map_err(|_| "vm_probe_request_failed")?;
                    }
                    let started = Instant::now();
                    let mut keep_alive = || {
                        if stop.exists() {
                            return Err("vm_stop_requested".into());
                        }
                        pulse(&checks, false)
                    };
                    let result = recheck_dns(&link, &runtime, &mut keep_alive)
                        .and_then(|()| check_exit_while(&link, &runtime, ip, &mut keep_alive));
                    if matches!(&result, Err(e) if e == "vm_stop_requested")
                        || (result.is_ok() && stop.exists())
                    {
                        break;
                    }
                    let recovering = checks.retry != 0;
                    checks.latency = result
                        .as_ref()
                        .ok()
                        .map(|_| started.elapsed().as_millis() as u64);
                    checks.record(Instant::now(), result.map(|_| ()))?;
                    if !recovering && checks.retry != 0 {
                        hold_for_checks(&link, &runtime, entry, &mark)?;
                    }
                    if checks.retry == 0 {
                        sync_zone()?;
                        if recovering {
                            if stop.exists() {
                                break;
                            }
                            allow_after_checks(&link, &runtime, entry, &mark)?;
                            #[cfg(windows)]
                            schedule::notice(&target, &run, "网络", "信息", "住宅出口重新核验通过");
                            event("exit_recovered", json!({"recoveries":checks.recoveries}));
                        }
                    } else {
                        checks.notify(&target, &run);
                    }
                    pulse(&checks, true)?;
                }
                if checks.retry == 0 && !stop.exists() {
                    warmup.tick();
                }
                std::thread::sleep(Duration::from_secs(1));
            }
        }
        record("stopping")?;
        link.expect(json!(["guard"]))
    })();
    if result.is_err() {
        let _ = link.call(json!(["guard"]));
    }
    // Do not depend on Drop or conceal an ingress cleanup failure behind
    // what may otherwise be an orderly power-off.
    let stopped = ingress
        .as_mut()
        .map(Ingress::stop)
        .transpose()
        .map_err(|_| "vm_ingress_stop_failed".to_owned());
    finish_session(&target, &run, published, stopped.and(result), |lost| {
        link.close_session(lost)
    })
}

// A destination rejection alone does not establish a proxy outage. Bring
// the actual exit check forward on repeated CONNECT failures or DoH loss.
struct Failures {
    tcp: u64,
    dns: u64,
    next: Instant,
}

impl Failures {
    fn new(tcp: u64, dns: u64) -> Self {
        Self {
            tcp,
            dns,
            next: Instant::now(),
        }
    }
    fn trigger(&mut self, now: Instant, tcp: u64, dns: u64) -> bool {
        if now < self.next || (tcp.saturating_sub(self.tcp) < 3 && dns <= self.dns) {
            return false;
        }
        self.tcp = tcp;
        self.dns = dns;
        self.next = now + Duration::from_secs(30);
        true
    }
}

fn hold_for_checks(
    link: &Link,
    runtime: &Runtime,
    entry: &Ingress,
    mark: &AtomicU32,
) -> Result<(), String> {
    // A new conntrack mark prevents an old DNAT flow from surviving a
    // return to the probe-only rules. Do not rebind or open another port.
    runtime.dns.vm_rechecking(true);
    link.expect(json!(["guard"]))?;
    entry.reset_vm_flows();
    let old = mark.load(Ordering::Acquire);
    let next = (old.wrapping_add(2)) | 1;
    mark.store(next, Ordering::Release);
    link.apply("prepare", next, runtime)?;
    link.expect(json!(["healthy", next]))?;
    event(
        "business_paused",
        json!({"probe_only":true,"previous_flows_retired":true}),
    );
    Ok(())
}

fn allow_after_checks(
    link: &Link,
    runtime: &Runtime,
    entry: &Ingress,
    mark: &AtomicU32,
) -> Result<(), String> {
    let isolation = entry.vm_isolation(runtime);
    if isolation["enforced"] != true || isolation["dns"]["chain_ok"].as_u64().unwrap_or(0) < 2 {
        return Err("vm_isolation_unverified".into());
    }
    let cookie = mark.load(Ordering::Acquire);
    link.expect(json!(["healthy", cookie]))?;
    link.apply("activate", cookie, runtime)?;
    runtime.dns.vm_rechecking(false);
    Ok(())
}

fn recheck_dns(
    link: &Link,
    runtime: &Runtime,
    mut pulse: impl FnMut() -> Result<(), String>,
) -> Result<(), String> {
    for transport in ["udp", "tcp"] {
        pulse()?;
        let name = format!(
            "wpl-{:08x}-{transport}.example.com",
            uuid::Uuid::new_v4().as_u128() as u32
        );
        runtime.dns.arm_probe(&name)?;
        let action = format!("dns_{transport}");
        match link.probe_while(&action, &name, &mut pulse) {
            Ok(answer) if answer.trim() == "ok" && runtime.dns.probe_seen() => {}
            Err(e) if e != format!("guest_{action}_failed") => return Err(e),
            _ => {
                return Err(if transport == "udp" {
                    DNS_UDP_DOWN
                } else {
                    DNS_TCP_DOWN
                }
                .into());
            }
        }
    }
    Ok(())
}

const DNS_UDP_DOWN: &str = "vm_guest_dns_udp_unavailable";
const DNS_TCP_DOWN: &str = "vm_guest_dns_tcp_unavailable";
const EXIT_DOWN: &str = "vm_guest_exit_unavailable";
const EXIT_CHANGED: &str = "vm_guest_exit_changed";

struct ExitChecks {
    latency: Option<u64>,
    next: Instant,
    confirmed: u64,
    retry: u64,
    issue: Option<&'static str>,
    recoveries: u64,
}

impl ExitChecks {
    const INTERVAL: Duration = Duration::from_secs(300);

    fn new(now: Instant) -> Self {
        Self {
            next: now + Self::INTERVAL,
            latency: None,
            confirmed: 1,
            retry: 0,
            issue: None,
            recoveries: 0,
        }
    }

    fn due(&self, now: Instant, requested: bool) -> bool {
        now >= self.next || (requested && self.retry == 0)
    }

    fn retry_secs(&self, now: Instant) -> Option<u64> {
        (self.retry != 0).then(|| self.next.saturating_duration_since(now).as_secs())
    }

    fn notify(&self, _target: &Target, _run: &str) {
        // Keep the operation history usable even during a multi-day outage.
        #[cfg(windows)]
        if matches!(self.retry, 1 | 4) || self.retry.is_multiple_of(120) {
            let reason = match self.issue {
                Some(DNS_UDP_DOWN) => "住宅 UDP DNS 核验失败",
                Some(DNS_TCP_DOWN) => "住宅 TCP DNS 核验失败",
                Some(EXIT_CHANGED) => "公网出口与本次接管不符",
                _ => "住宅 HTTPS 出口暂不可达",
            };
            schedule::notice(
                _target,
                _run,
                "网络",
                "警告",
                &format!(
                    "{reason}，已隔离业务网络，虚拟机保持运行，等待第 {} 次自动重试",
                    self.retry
                ),
            );
        }
        event(
            "exit_retry",
            json!({"attempt":self.retry,"reason":self.issue}),
        );
    }

    fn record(&mut self, now: Instant, result: Result<(), String>) -> Result<(), String> {
        match result {
            Ok(()) => {
                self.confirmed = self.confirmed.saturating_add(1);
                self.recoveries = self.recoveries.saturating_add(u64::from(self.retry != 0));
                self.retry = 0;
                self.issue = None;
                self.next = now + Self::INTERVAL;
            }
            Err(e) => {
                // Only completed negative network probes are recoverable.
                // An unresponsive agent, lost guard or unsafe route still
                // requires supervised disconnection.
                let issue = [DNS_UDP_DOWN, DNS_TCP_DOWN, EXIT_DOWN, EXIT_CHANGED]
                    .into_iter()
                    .find(|&reason| reason == e)
                    .ok_or(e)?;
                self.issue = Some(issue);
                self.latency = None;
                let delay = match self.retry {
                    0 => 5,
                    1 => 10,
                    2 => 20,
                    _ => 30,
                };
                self.retry = self.retry.saturating_add(1);
                self.next = now + Duration::from_secs(delay);
            }
        }
        Ok(())
    }
}

fn check_exit(
    link: &Link,
    runtime: &Runtime,
    ip: Ipv4Addr,
) -> Result<(Ipv4Addr, &'static str), String> {
    check_exit_while(link, runtime, ip, || Ok(()))
}

fn check_exit_while(
    link: &Link,
    runtime: &Runtime,
    ip: Ipv4Addr,
    mut pulse: impl FnMut() -> Result<(), String>,
) -> Result<(Ipv4Addr, &'static str), String> {
    for host in ["my.ippure.com", "api.ipify.org"] {
        if runtime.policy.allows_domain(host) {
            continue;
        }
        let reply = match link.probe_while("exit", host, &mut pulse) {
            Ok(reply) => reply,
            Err(e) if e == "guest_exit_failed" => continue,
            Err(e) => return Err(e),
        };
        let (remote, seen) = reply.split_once(' ').ok_or("vm_bad_exit_probe")?;
        let peer = remote
            .parse::<Ipv4Addr>()
            .map_err(|_| "vm_bad_exit_probe")?;
        if runtime.policy.allows_ip(peer) || runtime.dns.direct_alias(peer)?.is_some() {
            return Err("vm_residential_exit_mismatch".into());
        }
        // Never adopt a changed egress as the new baseline. Only a later
        // authenticated response with the original IP may reopen the guest.
        if seen.parse::<Ipv4Addr>().map_err(|_| "vm_bad_exit_probe")? != ip {
            return Err(EXIT_CHANGED.into());
        }
        event("guest_exit", json!({"tls":true,"matches_baseline":true}));
        return Ok((peer, host));
    }
    Err(EXIT_DOWN.into())
}

fn blocked(link: &Link, kind: &str, peer: Ipv4Addr) -> Result<(), String> {
    if link.probe(kind, &peer.to_string())? != "blocked" {
        return Err(format!("vm_unexpected_reachability_{kind}"));
    }
    Ok(())
}

fn verify_faults(
    link: &Link,
    runtime: &Runtime,
    entry: &mut Ingress,
    mark: &AtomicU32,
    peer: Ipv4Addr,
    ip: Ipv4Addr,
    udp: bool,
) -> Result<(), String> {
    let cookie = mark.load(Ordering::Acquire);
    let mut stun = link.probe("stun", "");
    if udp && stun.is_err() {
        stun = link.probe("stun", "");
    }
    // Keep the actual STUN destination so negative tests can send a valid
    // binding request to the same address even with DNS completely offline.
    let stun_peer = match stun {
        Ok(answer) if udp => {
            let (remote, seen) = answer.split_once(' ').ok_or("vm_bad_stun_reply")?;
            if seen.parse::<Ipv4Addr>().ok() != Some(ip) {
                return Err("vm_udp_exit_mismatch".into());
            }
            Some(remote.parse::<Ipv4Addr>().map_err(|_| "vm_bad_stun_peer")?)
        }
        Err(e) if !udp && e == "guest_stun_failed" => None,
        _ => return Err("vm_unexpected_udp_capability".into()),
    };
    let diag = entry.diagnostics();
    let counters = &diag["counters"];
    event(
        "traffic",
        json!({"chain_tcp":counters["chain_tcp"],"chain_udp":counters["chain_udp"],
        "direct_tcp":counters["direct_tcp"],"direct_udp":counters["direct_udp"],
        "dns_tcp":counters["dns_tcp"],"dns_udp":counters["dns_udp"],
        "udp_associate":udp,"stun_exit_matches":stun_peer.map(|_| true),
        "isolation":entry.vm_isolation(runtime)}),
    );
    if counters["chain_tcp"].as_u64().unwrap_or(0) < 2
        || (udp && counters["chain_udp"].as_u64().unwrap_or(0) == 0)
        || counters["direct_udp"] != 0
        || entry.vm_isolation(runtime)["enforced"] != true
    {
        return Err("vm_unexpected_path".into());
    }
    blocked(link, "alt_dns", peer)?;
    // Keep a real receiver alive on the control port. A UDP timeout alone
    // would not distinguish isolation from a missing reply.
    let witness = SocketAddrV4::new(link.1.host, link.1.witness);
    let tcp = crate::ports::bind_exclusive(witness, socket2::Type::STREAM, socket2::Protocol::TCP)
        .map_err(|_| "vm_witness_tcp_bind")?;
    tcp.listen(2).map_err(|_| "vm_witness_listen")?;
    let tcp = std::net::TcpListener::from(tcp);
    let udp_socket =
        crate::ports::bind_exclusive(witness, socket2::Type::DGRAM, socket2::Protocol::UDP)
            .map_err(|_| "vm_witness_udp_bind")?;
    let udp_socket = std::net::UdpSocket::from(udp_socket);
    tcp.set_nonblocking(true)
        .and_then(|_| udp_socket.set_nonblocking(true))
        .map_err(|_| "vm_witness_config")?;
    link.expect(json!(["remove_test_rules"]))?;
    if link.call(json!(["healthy", cookie]))? != false {
        return Err("vm_lost_rules_not_detected".into());
    }
    for kind in ["raw_tcp", "witness_tcp", "witness_udp"] {
        blocked(link, kind, peer)?;
    }
    if let Some(remote) = stun_peer {
        blocked(link, "raw_udp", remote)?;
    }
    if !matches!(tcp.accept(), Err(e) if e.kind()==std::io::ErrorKind::WouldBlock)
        || !matches!(udp_socket.recv_from(&mut [0;64]),Err(e) if e.kind()==std::io::ErrorKind::WouldBlock)
    {
        return Err("vm_witness_traffic_leaked".into());
    }
    event(
        "guest_rules_removed",
        json!({"detected":true,"tcp_blocked":true,"witness_blocked":true,
               "stun_blocked":stun_peer.map(|_| true)}),
    );
    hold_for_checks(link, runtime, entry, mark)?;
    verify_dns_closed(link, runtime, entry)?;
    recheck_dns(link, runtime, || Ok(()))?;
    let (restored, host) = check_exit(link, runtime, ip)?;
    allow_after_checks(link, runtime, entry, mark)?;
    event("isolation_restored", entry.vm_isolation(runtime));
    // Simulate loss of the residential transport without changing Windows
    // routes, blocking a real server, or interrupting the WSL process.
    let before = entry.diagnostics()["counters"].clone();
    runtime.policy.stop_dialing();
    // A successful TCP handshake here reaches only the transparent listener.
    // Check the subsequent proxy CONNECT failure and the guest TLS result.
    let failed = entry.vm_failed_connects();
    let _ = link.probe("raw_tcp", &restored.to_string())?;
    let refusal = link.probe("exit", host);
    verify_dns_closed(link, runtime, entry)?;
    if let Some(remote) = stun_peer {
        blocked(link, "raw_udp", remote)?;
    }
    let after = entry.diagnostics()["counters"].clone();
    let increased =
        |field: &str| after[field].as_u64().unwrap_or(0) > before[field].as_u64().unwrap_or(0);
    if !matches!(refusal, Err(e) if e == "guest_exit_failed")
        || entry.vm_failed_connects() <= failed
        || !increased("chain_tcp")
        || !increased("tcp_failures")
        || (udp && !increased("rejected_udp"))
        || entry.health().is_err()
        || after["direct_tcp"] != before["direct_tcp"]
        || after["direct_udp"] != 0
    {
        return Err("vm_dial_failure_not_verified".into());
    }
    event(
        "residential_dialer_closed",
        json!({"ingress_alive":true,"new_stun_rejected":stun_peer.map(|_| true),
            "new_tcp_rejected":true,"new_https_rejected":true,"dns_tcp_rejected":true,"dns_udp_rejected":true,
            "direct_tcp_delta":0,"direct_udp":0,"isolation":entry.vm_isolation(runtime)}),
    );
    entry.stop().map_err(|_| "vm_test_ingress_stop")?;
    blocked(link, "raw_tcp", restored)?;
    if let Some(remote) = stun_peer {
        blocked(link, "raw_udp", remote)?;
    }
    for protocol in ["tcp", "udp"] {
        let action = format!("dns_{protocol}");
        let qname = format!("wpl-{cookie:08x}-{protocol}.example.com");
        if !matches!(link.probe(&action, &qname), Err(e) if e == format!("guest_{action}_failed")) {
            return Err("vm_dns_after_stop_not_blocked".into());
        }
    }
    event(
        "ingress_offline",
        json!({"tcp_blocked":true,"udp_blocked":stun_peer.map(|_| true),
               "dns_tcp_blocked":true,"dns_udp_blocked":true}),
    );
    Ok(())
}

fn verify_dns_closed(link: &Link, runtime: &Runtime, entry: &Ingress) -> Result<(), String> {
    for transport in ["tcp", "udp"] {
        let action = format!("dns_{transport}");
        let name = format!(
            "wpl-{:08x}-{transport}.example.com",
            uuid::Uuid::new_v4().as_u128() as u32
        );
        let before = entry.vm_isolation(runtime);
        let reply = link.probe(&action, &name);
        let after = entry.vm_isolation(runtime);
        if !matches!(reply,Err(e) if e==format!("guest_{action}_failed"))
            || after["dns"]["closed"].as_u64().unwrap_or(0)
                <= before["dns"]["closed"].as_u64().unwrap_or(0)
            || after["dns"]["allowlist"] != before["dns"]["allowlist"]
            || after["dns"]["chain"] != before["dns"]["chain"]
        {
            return Err("vm_dns_isolation_not_confirmed".into());
        }
    }
    Ok(())
}

#[cfg(test)]
mod shutdown_tests {
    use super::*;

    const RUN: &str = "abcdef012345";

    fn target() -> Target {
        let id = uuid::Uuid::new_v4().to_string();
        let root = std::env::temp_dir().join(format!("vm-finish-{id}"));
        fs::create_dir(&root).unwrap();
        Target { root, vm_id: id }
    }

    #[test]
    fn established_sessions_stop_and_cancel_retries_only_after_power_confirmation() {
        for (phase, why) in [
            ("active", "vm_channel_closed"),
            ("local", "vm_channel_lost"),
        ] {
            let t = target();
            record_phase(&t, RUN, phase).unwrap();
            finish_session(&t, RUN, true, Err(why.into()), |lost| {
                assert!(lost);
                assert_eq!(state(&t.root)?["phase"], "stopping");
                assert!(!marker(&t.root, RUN).exists());
                Ok(true)
            })
            .unwrap();
            let journal = state(&t.root).unwrap();
            assert_eq!(journal["phase"], "idle");
            assert_eq!(journal["run"], RUN);
            assert!(marker(&t.root, RUN).is_file());
            assert!(!marker(&t.root, "abcdef012346").exists());
            fs::remove_dir_all(t.root).unwrap();
        }
    }

    #[test]
    fn successful_cleanup_alone_does_not_hide_a_failure() {
        for (ready, reason, lost) in [
            (true, "vm_channel_lost", true),
            (true, "vm_channel_closed", true),
            (false, "vm_channel_lost", false),
            (true, "vm_channel_bind", false),
            (true, "vm_guard_unconfirmed", false),
            (true, "vm_ingress_stop_failed", false),
            (true, "vm_guest_exit_unavailable", false),
        ] {
            let t = target();
            let result = finish_session(&t, RUN, ready, Err(reason.into()), |check| {
                assert_eq!(check, lost);
                Ok(false)
            });
            assert_eq!(result.unwrap_err(), reason);
            assert_eq!(state(&t.root).unwrap()["phase"], "idle");
            assert!(!marker(&t.root, RUN).exists());
            fs::remove_dir_all(t.root).unwrap();
        }
    }

    #[test]
    fn unconfirmed_cleanup_cannot_publish_idle_or_prevent_recovery() {
        let t = target();
        let result = finish_session(&t, RUN, true, Err("vm_channel_closed".into()), |lost| {
            assert!(lost);
            Err("vm_shutdown_unconfirmed".into())
        });
        assert_eq!(result.unwrap_err(), "vm_shutdown_unconfirmed");
        assert_eq!(state(&t.root).unwrap()["phase"], "stopping");
        assert!(!marker(&t.root, RUN).exists());
        fs::remove_dir_all(t.root).unwrap();
    }
}

#[cfg(test)]
mod exit_tests {
    use super::{
        DNS_TCP_DOWN, DNS_UDP_DOWN, Duration, EXIT_CHANGED, EXIT_DOWN, ExitChecks, Failures,
        Instant,
    };

    #[test]
    fn dns_loss_and_repeated_tcp_failures_advance_checks_with_a_cooldown() {
        let mut monitor = Failures::new(3, 1);
        let now = Instant::now();
        assert!(!monitor.trigger(now, 5, 1));
        assert!(monitor.trigger(now, 6, 1));
        assert!(!monitor.trigger(now, 7, 2));
        assert!(monitor.trigger(now + Duration::from_secs(30), 7, 2));
        assert!(!monitor.trigger(now + Duration::from_secs(60), 7, 2));
    }

    #[test]
    fn transient_outage_never_counts_as_a_verified_exit() {
        let now = Instant::now();
        let mut checks = ExitChecks::new(now);
        assert!(!checks.due(now, false));
        assert!(checks.due(now, true));
        checks
            .record(now, Err("vm_guest_exit_unavailable".into()))
            .unwrap();
        assert!(!checks.due(now, true));
        assert_eq!(checks.confirmed, 1);
        assert_eq!(checks.recoveries, 0);
        let recovered = now + Duration::from_secs(5);
        assert!(checks.due(recovered, false));
        checks.record(recovered, Ok(())).unwrap();
        assert_eq!(
            (checks.confirmed, checks.retry, checks.recoveries),
            (2, 0, 1)
        );
        assert!(!checks.due(recovered + Duration::from_secs(299), false));
        assert!(checks.due(recovered + Duration::from_secs(300), false));
    }

    #[test]
    fn guard_and_identity_failures_bypass_retries_even_while_offline() {
        let mut now = Instant::now();
        let mut checks = ExitChecks::new(now);
        let unavailable = || Err("vm_guest_exit_unavailable".to_owned());
        for seconds in [5, 10, 20, 30, 30] {
            checks.record(now, unavailable()).unwrap();
            for reason in [
                "vm_residential_exit_mismatch",
                "vm_bad_exit_probe",
                "vm_probe_timeout",
                "vm_guard_unconfirmed",
                "vm_channel_lost",
                "vm_channel_closed",
                "vm_ingress_failed",
                "vm_isolation_blocked",
                "vm_stop_requested",
            ] {
                assert_eq!(checks.record(now, Err(reason.into())).unwrap_err(), reason);
            }
            now += Duration::from_secs(seconds);
            assert!(!checks.due(now - Duration::from_millis(1), true));
            assert!(checks.due(now, false));
        }
        assert_eq!(checks.retry, 5);
        assert_eq!(checks.confirmed, 1);
    }

    #[test]
    fn long_outages_stay_isolated_until_a_complete_recheck() {
        let mut now = Instant::now();
        let mut checks = ExitChecks::new(now);
        checks.latency = Some(10);
        let outages = [DNS_UDP_DOWN, DNS_TCP_DOWN, EXIT_DOWN, EXIT_CHANGED];
        for (i, issue) in outages.into_iter().cycle().take(3000).enumerate() {
            checks.record(now, Err(issue.into())).unwrap();
            let seconds = [5, 10, 20].get(i).copied().unwrap_or(30);
            assert_eq!(checks.retry_secs(now), Some(seconds));
            assert_eq!(checks.issue, Some(issue));
            assert_eq!(checks.latency, None);
            assert_eq!((checks.confirmed, checks.recoveries), (1, 0));
            now += Duration::from_secs(seconds);
            assert!(!checks.due(now - Duration::from_millis(1), true));
            assert!(checks.due(now, false));
        }
        checks.retry = u64::MAX;
        checks.record(now, Err(EXIT_DOWN.into())).unwrap();
        assert_eq!(checks.retry, u64::MAX);
        assert_eq!(checks.retry_secs(now), Some(30));
        now += Duration::from_secs(30);
        checks.record(now, Ok(())).unwrap();
        assert_eq!(
            (checks.confirmed, checks.retry, checks.recoveries),
            (2, 0, 1)
        );
        assert_eq!(checks.issue, None);
        assert_eq!(checks.retry_secs(now), None);
        checks.record(now, Err(DNS_TCP_DOWN.into())).unwrap();
        assert_eq!(checks.retry_secs(now), Some(5));
    }
}
