//! Gen-2 provisioning. Only IDs returned by DefineSystem in this call
//! authorize rollback. The installer never gets a connected network adapter.
use super::{
    Network,
    create::{PENDING, Pending},
    delete::{self, elevation},
    desktop::catalog,
    native::*,
    terminal,
    wire::Channel,
};
use serde_json::json;
use std::{
    fs::{self, File},
    io::Write,
    net::Ipv4Addr,
    num::NonZeroU16,
    os::windows::{
        ffi::OsStrExt,
        io::{FromRawHandle, OwnedHandle},
    },
    path::Path,
    ptr,
    thread::sleep,
    time::{Duration, Instant},
};
use uuid::Uuid;
use windows_sys::Win32::{
    Storage::Vhd::*,
    System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX},
};
use wmi::IWbemClassWrapper as Object;
const CA: &str = "272e7447-90a4-4563-a4b9-8e4ab00526ce";
const SCSI: &str = "Microsoft:Hyper-V:Synthetic SCSI Controller";
const ENHANCED_TRANSPORT: &str = "EnhancedSessionTransportType";
const HV_SOCKET: u16 = 1;

// The installer and controller are shipped together. Only the authenticated
// completion report for this slot can request a VM-local transport change.
fn installed_gnome(report: serde_json::Value, slot: u8) -> R<bool> {
    let (tag, actual, gnome): (String, u8, bool) = serde_json::from_value(report)?;
    ensure(
        tag == "installed" && actual == slot,
        "unexpected installer response",
    )?;
    Ok(gnome)
}

// Copies use the final policy immediately. The live installer needs fixed
// RAM for scratch space, even if the requested runtime ceiling is lower.
fn boot_budget(spec: &catalog::Spec, copy: bool) -> (Memory, u64) {
    if copy {
        (
            Memory::configured(spec),
            wsl_proxyctl::hyperv_desktop::resources::boot_memory(spec.memory_gb),
        )
    } else {
        let gb = spec.memory_gb.max(6);
        (Memory::fixed(gb), (u64::from(gb) + 3) << 30)
    }
}

// Ubuntu can eject the boot DVD before reporting Off. Both media must be
// present at first boot. After authenticated completion, any remaining
// image must still belong to its original drive and this installation.
fn check_media(root: &Path, mounted: &[(usize, String)], before_boot: bool) -> R<()> {
    let mut seen = [false; 2];
    for (index, path) in mounted {
        let name = match index {
            0 => "install.iso",
            1 => "answers.iso",
            _ => return Err("unexpected installation drive".into()),
        };
        ensure(
            !seen[*index] && Path::new(path) == root.join(name),
            "installation media changed",
        )?;
        seen[*index] = true;
    }
    ensure(
        !before_boot || seen == [true, true],
        "missing installation media",
    )
}

pub(super) fn launch(root: &Path, plan: &Pending) -> Result<(), String> {
    let root = argument(root)?;
    let args = format!(
        "hyperv --root \"{root}\" --expected-run {} provision-host {} {}",
        plan.run, plan.owner, plan.slot
    );
    let code = elevation::launch(&args).map_err(|e| {
        if e == "uac_cancelled" {
            e
        } else {
            "vm_provision_failed".into()
        }
    })?;
    match code {
        0 => Ok(()),
        23 => Err("vm_duplicate_name".into()),
        24 => Err("vm_network_occupied".into()),
        26 => Err("vm_insufficient_memory".into()),
        27 => Err("vm_install_failed".into()),
        _ => Err("vm_provision_failed".into()),
    }
}

fn create_disk(path: &Path, capacity: u64) -> R<()> {
    let wide: Vec<_> = path.as_os_str().encode_wide().chain([0]).collect();
    let storage = VIRTUAL_STORAGE_TYPE {
        DeviceId: VIRTUAL_STORAGE_TYPE_DEVICE_VHDX,
        VendorId: VIRTUAL_STORAGE_TYPE_VENDOR_MICROSOFT,
    };
    let args = CREATE_VIRTUAL_DISK_PARAMETERS {
        Version: CREATE_VIRTUAL_DISK_VERSION_2,
        Anonymous: CREATE_VIRTUAL_DISK_PARAMETERS_0 {
            Version2: CREATE_VIRTUAL_DISK_PARAMETERS_0_1 {
                MaximumSize: capacity,
                ..Default::default()
            },
        },
    };
    let mut raw = ptr::null_mut();
    // SAFETY: terminated path, synchronous create, owned handle on success.
    unsafe {
        let code = CreateVirtualDisk(
            &storage,
            wide.as_ptr(),
            VIRTUAL_DISK_ACCESS_NONE,
            ptr::null_mut(),
            CREATE_VIRTUAL_DISK_FLAG_NONE,
            0,
            &args,
            ptr::null_mut(),
            &mut raw,
        );
        if code != 0 {
            return Err(std::io::Error::from_raw_os_error(code as i32).into());
        }
        let _disk = OwnedHandle::from_raw_handle(raw);
        let mut info = GET_VIRTUAL_DISK_INFO {
            Version: GET_VIRTUAL_DISK_INFO_SIZE,
            ..Default::default()
        };
        let mut n = size_of_val(&info) as u32;
        ensure(
            GetVirtualDiskInformation(raw, &mut n, &mut info, ptr::null_mut()) == 0
                && info.Anonymous.Size.VirtualSize == capacity,
            "disk size",
        )?;
    }
    Ok(())
}

fn write_new(path: &Path, data: &[u8]) -> R<()> {
    let mut f = File::create_new(path)?;
    f.write_all(data)?;
    f.sync_all()?;
    Ok(())
}

struct Install<'a> {
    root: &'a Path,
    plan: Pending,
    owner: OwnedHandle,
    h: HyperV,
    net: Network,
    vm: Option<Uuid>,
    switch: Option<Uuid>,
    disk: Option<Uuid>,
    log: File,
}
impl Install<'_> {
    fn owner(&self) -> R<()> {
        ensure(
            elevation::exit_code(&self.owner, 0)?.is_none()
                && elevation::locked(&catalog::pool()?.join("create.lock")),
            "creation owner lost",
        )
    }
    fn vm(&self) -> R<Object> {
        self.h
            .find(VM, self.vm.ok_or("no VM")?, &self.plan.spec.name)
    }
    fn switch_name(&self) -> String {
        format!("{}-Internal", self.plan.spec.name)
    }
    fn alias(&self) -> String {
        format!("vEthernet ({})", self.switch_name())
    }
    fn memory(&self, cfg: &Object, memory: Memory) -> R<()> {
        let mem = one(self.h.parts(cfg, "Msvm_MemorySettingData")?)?;
        memory.write(&mem)?;
        self.h.modify(mem)
    }
    fn define(&mut self) -> R<()> {
        let spec = &self.plan.spec;
        let settings = self.h.db.get_object(SETTINGS)?.spawn_instance()?;
        settings.put_property("ElementName", spec.name.clone())?;
        settings.put_property(
            "ConfigurationDataRoot",
            self.root
                .join(&spec.name)
                .to_str()
                .ok_or("VM root")?
                .to_owned(),
        )?;
        settings.put_property("VirtualSystemSubType", GEN2.to_owned())?;
        settings.put_property("AutomaticStartupAction", 2u16)?;
        settings.put_property("AutomaticShutdownAction", 4u16)?;
        settings.put_property("AutomaticSnapshotsEnabled", false)?;
        settings.put_property("UserSnapshotType", 2u16)?;
        settings.put_property("SecureBootEnabled", true)?;
        settings.put_property("SecureBootTemplateId", CA.to_owned())?;
        let vm = self.h.define(&settings, vec![], false)?;
        let id = vm.id()?;
        self.vm = Some(id);
        writeln!(self.log, "created new VM {id}")?;
        let cfg = self.h.settings(&vm)?;
        let copy = self.plan.copy_slot.is_some();
        self.memory(&cfg, boot_budget(spec, copy).0)?;
        let cpu = one(self.h.parts(&cfg, "Msvm_ProcessorSettingData")?)?;
        cpu.put_property("VirtualQuantity", u64::from(spec.cpus))?;
        self.h.modify(cpu)?;
        if self.h.subtype(&cfg, RES, SCSI)?.is_empty() {
            let scsi = self.h.template(SCSI)?;
            scsi.put_property(
                "VirtualSystemIdentifiers",
                vec![Uuid::new_v4().braced().to_string()],
            )?;
            self.h.add(&cfg, scsi)?;
        }
        let controller = one(self.h.subtype(&cfg, RES, SCSI)?)?.path()?;
        // Attach the boot DVD first. The only hard drive is blank, and
        // neither DVD contains a bootable OS after the installation.
        for (address, name, kind, image) in [
            ("0", "install.iso", DVD_DRIVE, DVD),
            ("1", "answers.iso", DVD_DRIVE, DVD),
            ("2", "lab.vhdx", DISK_DRIVE, DISK),
        ] {
            if copy && address == "1" {
                continue;
            }
            let drive = self.h.template(kind)?;
            drive.put_property("Parent", controller.clone())?;
            drive.put_property("AddressOnParent", address.to_owned())?;
            self.h.add(&cfg, drive)?;
            if copy && address == "0" {
                continue;
            }
            let attached = one(self
                .h
                .subtype(&cfg, RES, kind)?
                .into_iter()
                .filter(|o| o.string("AddressOnParent").as_deref().ok() == Some(address))
                .collect())?;
            let media = self.h.template(image)?;
            media.put_property("Parent", attached.path()?)?;
            media.put_property(
                "HostResource",
                vec![
                    self.root
                        .join(name)
                        .to_str()
                        .ok_or("image path")?
                        .to_owned(),
                ],
            )?;
            self.h.add(&cfg, media)?;
            ensure(
                vm_read_grant(&self.root.join(name), id)?,
                "missing per-VM media access",
            )?;
        }
        let adapter = self
            .h
            .template("Microsoft:Hyper-V:Synthetic Ethernet Port")?;
        adapter.put_property("ElementName", "Network Adapter".to_owned())?;
        adapter.put_property(
            "VirtualSystemIdentifiers",
            vec![Uuid::new_v4().braced().to_string()],
        )?;
        adapter.put_property("StaticMacAddress", false)?;
        self.h.add(&cfg, adapter)?;
        let nic = one(self.h.parts(&cfg, NIC)?)?;
        let port = self.h.template(PORT)?;
        port.put_property("Parent", nic.path()?)?;
        port.put_property("EnabledState", 3u16)?;
        self.h.add(&cfg, port)?;
        let port = self.h.port(&cfg)?;
        let existing = self
            .h
            .related(&port, "Msvm_EthernetPortSettingDataComponent", SECURITY)?;
        let new = existing.is_empty();
        let security = if new {
            self.h.feature(SECURITY)?
        } else {
            one(existing)?
        };
        security.put_property("EnableDhcpGuard", true)?;
        security.put_property("EnableRouterGuard", true)?;
        security.put_property("AllowMacSpoofing", false)?;
        let mut features = Vec::new();
        if new {
            features.push(security);
        } else {
            self.h
                .resources("ModifyFeatureSettings", None, &[security])?;
        }
        for r in acl_rules(self.net) {
            features.push(r.feature(&self.h)?)
        }
        self.h
            .resources("AddFeatureSettings", Some(&port), &features)?;
        let port = self.h.port(&cfg)?;
        self.h.assert_rules(&port, self.net)?;
        self.h.check_stateless_timeouts(&port)?;
        Ok(())
    }
    fn internal_switch(&mut self) -> R<()> {
        let settings = self
            .h
            .db
            .get_object("Msvm_VirtualEthernetSwitchSettingData")?
            .spawn_instance()?;
        settings.put_property("ElementName", self.switch_name())?;
        let port = self.h.template(PORT)?;
        port.put_property("HostResource", vec![self.h.host.path()?])?;
        port.put_property("ElementName", self.switch_name())?;
        let switch = self.h.define(&settings, vec![self.h.xml(&port)?], true)?;
        self.switch = Some(switch.id()?);
        writeln!(self.log, "created new internal switch {}", switch.id()?)?;
        let until = Instant::now() + Duration::from_secs(20);
        let idx = loop {
            if let Some(index) = self.h.adapter(&self.alias())? {
                break index;
            }
            ensure(Instant::now() < until, "adapter not ready")?;
            sleep(Duration::from_millis(400));
        };
        self.h.configure_network(idx, self.net)?;
        sleep(Duration::from_secs(3));
        self.h.verify_network(&switch, idx, self.net, None)
    }
    fn check_vm(&self) -> R<(Object, Object)> {
        let vm = self.vm()?;
        let cfg = self
            .h
            .assert_machine(&vm, self.root, &self.plan.spec.name)?;
        let port = self.h.port(&cfg)?;
        ensure(
            !self.h.linked(&port, self.switch.ok_or("switch")?)?,
            "installer network attached",
        )?;
        self.h.assert_rules(&port, self.net)?;
        ensure(
            cfg.value::<bool>("SecureBootEnabled")?
                && Uuid::parse_str(&cfg.string("SecureBootTemplateId")?)? == Uuid::parse_str(CA)?,
            "secure boot",
        )?;
        Ok((vm, cfg))
    }
    fn installation_media(&self, cfg: &Object, before_boot: bool) -> R<(Vec<Object>, Object)> {
        let mut drives = self.h.subtype(cfg, RES, DVD_DRIVE)?;
        ensure(drives.len() == 2, "missing installation drive")?;
        if drives[0].string("AddressOnParent")? == "1" {
            drives.swap(0, 1);
        }
        let paths = [drives[0].path()?, drives[1].path()?];
        ensure(
            drives[0].string("AddressOnParent")? == "0"
                && drives[1].string("AddressOnParent")? == "1",
            "installation drives changed",
        )?;
        let media = self.h.subtype(cfg, STORAGE, DVD)?;
        let mut mounted = Vec::new();
        for image in &media {
            let parent = self.h.db.get_object(image.string("Parent")?)?.path()?;
            let index = paths
                .iter()
                .position(|p| p.eq_ignore_ascii_case(&parent))
                .ok_or("unexpected installation media parent")?;
            let locations = image.list("HostResource")?;
            ensure(locations.len() == 1, "invalid installation image")?;
            mounted.push((index, locations[0].clone()));
        }
        check_media(self.root, &mounted, before_boot)?;
        writeln!(
            &self.log,
            "installation media before_boot={before_boot} boot={} answers={}",
            mounted.iter().any(|(i, _)| *i == 0),
            mounted.iter().any(|(i, _)| *i == 1)
        )?;
        Ok((media, drives.remove(1)))
    }
    fn install(&self) -> R<()> {
        self.owner()?;
        let id = self.vm.ok_or("no VM")?;
        let key = fs::read(self.root.join("pairing.key"))?
            .try_into()
            .map_err(|_| "pairing key")?;
        let listener = terminal::listen(self.net.channel)?;
        let mut service = Service::new(self.net, &self.plan.spec.name);
        service.register()?;
        let (vm, cfg) = self.check_vm()?;
        self.installation_media(&cfg, true)?;
        self.h.power_on(&vm)?;
        let deadline = Instant::now() + Duration::from_secs(35 * 60);
        let mut grace = None;
        let mut monitor = Instant::now();
        let mut installed = None;
        while Instant::now() < deadline {
            if Instant::now() >= monitor {
                self.owner()?;
                let (vm, _) = self.check_vm()?;
                if vm.state()? == 3 {
                    break;
                }
                if grace.is_some_and(|t| Instant::now() > t) && vm.state()? == 2 {
                    self.h.shutdown(&vm)?;
                    grace = None;
                }
                monitor = Instant::now() + Duration::from_secs(3);
            }
            if installed.is_some() {
                sleep(Duration::from_millis(500));
                continue;
            }
            if let Some(socket) = terminal::accept(&listener, id)? {
                let mut channel = Channel::pair(socket, key, true)?;
                installed = Some(installed_gnome(channel.receive()?, self.plan.slot)?);
                channel.send(&json!(true))?;
                grace = Some(Instant::now() + Duration::from_secs(180));
            }
        }
        service.remove(false)?;
        let (vm, cfg) = self.check_vm()?;
        let gnome = installed.ok_or("unconfirmed installation")?;
        ensure(vm.state()? == 3, "installer still running")?;
        let (media, answers) = self.installation_media(&cfg, false)?;
        if !media.is_empty() {
            self.h.resources("RemoveResourceSettings", None, &media)?;
        }
        self.h
            .resources("RemoveResourceSettings", None, &[answers])?;
        self.memory(&cfg, Memory::configured(&self.plan.spec))?;
        if gnome {
            // Re-read settings after removing the media. No host policy change
            // or running VM update. The listener is installed only on opt-in.
            let (vm, settings) = self.check_vm()?;
            ensure(vm.state()? == 3, "VM started during display setup")?;
            settings.put_property(ENHANCED_TRANSPORT, HV_SOCKET)?;
            self.h.invoke(
                &self.h.management,
                "ModifySystemSettings",
                vec![("SystemSettings", self.h.xml(&settings)?.into())],
            )?;
            let (_, applied) = self.check_vm()?;
            ensure(
                applied.value::<u16>(ENHANCED_TRANSPORT)? == HV_SOCKET,
                "enhanced session transport not applied",
            )?;
            writeln!(&self.log, "Ubuntu GNOME detected, HvSocket verified")?;
        }
        self.publish(id)
    }

    fn publish(&self, id: Uuid) -> R<()> {
        let (vm, cfg) = self.check_vm()?;
        let cpu = one(self.h.parts(&cfg, "Msvm_ProcessorSettingData")?)?;
        let memory = one(self.h.parts(&cfg, "Msvm_MemorySettingData")?)?;
        ensure(
            vm.state()? == 3
                && self.h.subtype(&cfg, STORAGE, DVD)?.is_empty()
                && one(self.h.subtype(&cfg, RES, DVD_DRIVE)?)?.string("AddressOnParent")? == "0"
                && cpu.value::<u64>("VirtualQuantity")? == u64::from(self.plan.spec.cpus)
                && Memory::read(&memory)? == Memory::configured(&self.plan.spec),
            "final VM validation",
        )?;
        let disk = delete::verify_disk(self.root)?;
        ensure(self.disk == Some(disk), "disk changed")?;
        let resources = json!({"vmId":id.to_string(),"diskId":disk.to_string(),"switchId":self.switch.unwrap().to_string()});
        write_new(
            &self.root.join("created.resources.json"),
            resources.to_string().as_bytes(),
        )?;
        write_new(&self.root.join("created.id"), id.to_string().as_bytes())
    }

    /// A copied disk still has the original control channel. Permit only
    /// the new VM GUID to pair on that channel, with the NIC disconnected.
    fn personalize(&mut self, old_slot: u8) -> R<()> {
        let id = self.vm.ok_or("missing copy")?;
        let (vm, _) = self.check_vm()?;
        let run = &self.plan.run;
        let flag = |name: &str| self.root.join(format!("{run}.{name}"));
        for key in ["id", "done", "abort", "isolated", "finished", "paired"] {
            ensure(!flag(key).try_exists()?, "stale provisioning signal")?;
        }
        let mut service = Service::new(Network::for_slot(old_slot)?, &self.plan.spec.name);
        ensure(!service.exists()?, "source service busy")?;
        service.register()?;
        self.h.power_on(&vm)?;
        let relay = terminal::relay(id, run, &self.owner)?;
        write_new(&flag("id"), id.to_string().as_bytes())?;
        let until = Instant::now() + Duration::from_secs(255);
        let mut paired = false;
        let mut audit = Instant::now();
        loop {
            self.owner()?;
            ensure(
                Instant::now() < until && !relay.is_finished() && !flag("abort").try_exists()?,
                "copy interrupted",
            )?;
            if Instant::now() >= audit {
                self.check_vm()?;
                audit = Instant::now() + Duration::from_secs(3);
            }
            if !paired && flag("paired").is_file() {
                self.check_vm()?;
                write_new(&flag("isolated"), b"1")?;
                paired = true;
            }
            if paired && flag("done").is_file() {
                break;
            }
            sleep(Duration::from_millis(200));
        }
        let (vm, _) = self.check_vm()?;
        self.h.shutdown(&vm)?;
        let until =
            Instant::now() + Duration::from_secs(u64::from(super::supervisor::SHUTDOWN_SECS));
        while self.vm()?.state()? != 3 {
            ensure(Instant::now() < until, "copy shutdown timed out")?;
            sleep(Duration::from_millis(400))
        }
        service.remove(false)?;
        self.publish(id)?;
        write_new(&flag("finished"), b"1")
    }
    fn rollback(&self) -> R<()> {
        ensure(!self.root.join("created.id").try_exists()?, "published")?;
        if self.vm.is_some() {
            let vm = self.vm()?;
            if vm.state()? == 2 {
                self.check_vm()?;
                self.h.shutdown(&vm)?;
                let until = Instant::now() + Duration::from_secs(45);
                while self.vm()?.state()? != 3 {
                    ensure(Instant::now() < until, "shutdown not confirmed")?;
                    sleep(Duration::from_millis(500))
                }
            }
            let vm = self.vm()?;
            ensure(vm.state()? == 3, "VM not off")?;
            self.h.invoke(
                &self.h.management,
                "DestroySystem",
                vec![("AffectedSystem", vm.path()?.into())],
            )?;
        }
        if let Some(id) = self.switch {
            let switch = self.h.find(SWITCH, id, &self.switch_name())?;
            ensure(
                self.h
                    .related(&switch, "Msvm_SystemDevice", "Msvm_EthernetSwitchPort")?
                    .len()
                    == 1,
                "unexpected switch members",
            )?;
            self.h.invoke(
                &self.h.switching,
                "DestroySystem",
                vec![("AffectedSystem", switch.path()?.into())],
            )?;
        }
        if let Some(id) = self.disk
            && self.plan.copy_slot.is_none()
        {
            delete::rollback_disk(self.root, &self.plan.spec, self.plan.slot, self.vm, id)?;
        }
        Ok(())
    }

    fn execute(&mut self, code: &mut u8) -> R<()> {
        let name = &self.plan.spec.name;
        *code = 23;
        for (class, reserved) in [(VM, name.clone()), (SWITCH, self.switch_name())] {
            for item in self.h.all(class)? {
                ensure(
                    !item.string("ElementName")?.eq_ignore_ascii_case(&reserved),
                    "duplicate name",
                )?;
            }
        }
        *code = 24;
        self.h.check_routes(None, self.net)?;
        ensure(
            self.h.adapter(&self.alias())?.is_none() && !Service::new(self.net, name).exists()?,
            "network occupied",
        )?;
        for port in [self.net.ingress.port(), self.net.witness] {
            ensure(
                crate::ports::check(Ipv4Addr::UNSPECIFIED, NonZeroU16::new(port).unwrap())
                    .available(),
                "port conflict",
            )?;
        }
        *code = 26;
        let mut memory = MEMORYSTATUSEX {
            dwLength: size_of::<MEMORYSTATUSEX>() as _,
            ..Default::default()
        };
        ensure(
            unsafe { GlobalMemoryStatusEx(&mut memory) } != 0
                && memory.ullAvailPhys
                    >= boot_budget(&self.plan.spec, self.plan.copy_slot.is_some()).1,
            "insufficient memory",
        )?;
        *code = 25;
        self.owner()?;
        let size = u64::from(self.plan.spec.disk_gb) << 30;
        if self.plan.copy_slot.is_some() {
            let path = self.root.join("lab.vhdx");
            ensure(
                delete::disk::size(&path).map_err(|_| "disk")? == size,
                "copy size mismatch",
            )?;
        } else {
            create_disk(&self.root.join("lab.vhdx"), size)?;
        }
        self.disk = Some(delete::verify_disk(self.root)?);
        self.define()?;
        self.internal_switch()?;
        *code = 27;
        match self.plan.copy_slot {
            Some(slot) => self.personalize(slot),
            None => self.install(),
        }
    }
}

fn validate<'a>(root: &'a Path, slot: u8, owner: u32, run: &str) -> R<Install<'a>> {
    ensure(
        crate::host::elevated()
            && (1..=catalog::MAX_SLOT).contains(&slot)
            && super::desktop::run_id(run),
        "invalid request",
    )?;
    let owner_handle = elevation::initiator(owner).map_err(|_| "owner")?;
    let pool = catalog::pool()?;
    let index = pool.join(catalog::folder(slot));
    catalog::check_location(&index.join(PENDING))?;
    ensure(
        elevation::locked(&pool.join("create.lock"))
            && !index.join(catalog::RECORD).try_exists()?,
        "unreserved slot",
    )?;
    let plan: Pending = serde_json::from_slice(&fs::read(index.join(PENDING))?)?;
    plan.spec.validate()?;
    ensure(
        plan.slot == slot
            && plan.owner == owner
            && plan.run == run
            && catalog::machine_root(&pool, slot, &plan.spec, plan.install_parent.as_deref())?
                == root,
        "wrong root",
    )?;
    let copying = plan.copy_slot.is_some();
    ensure(
        plan.copy_slot
            .is_none_or(|s| (1..=catalog::MAX_SLOT).contains(&s)),
        "invalid source slot",
    )?;
    let materials: &[&str] = if copying {
        &["lab.vhdx", "pairing.key"]
    } else {
        &["install.iso", "answers.iso", "pairing.key"]
    };
    for name in materials {
        catalog::check_location(&root.join(name))?;
        ensure(root.join(name).is_file(), "missing installation media")?;
    }
    for name in [
        if copying { "install.iso" } else { "lab.vhdx" },
        &plan.spec.name,
        "created.id",
        "created.resources.json",
        catalog::RECORD,
    ] {
        ensure(!root.join(name).try_exists()?, "occupied VM location")?;
    }
    let log = File::create_new(root.join(format!("{run}.admin.log")))?;
    Ok(Install {
        root,
        plan,
        net: super::Network::for_slot(slot)?,
        owner: owner_handle,
        h: HyperV::connect()?,
        vm: None,
        switch: None,
        disk: None,
        log,
    })
}

pub(super) fn elevated(root: &Path, slot: u8, owner: u32, run: Option<&str>) -> u8 {
    let Ok(mut task) = validate(root, slot, owner, run.unwrap_or_default()) else {
        return 25;
    };
    let mut code = 25;
    if let Err(e) = task.execute(&mut code) {
        let _ = writeln!(task.log, "creation failed at stage {code}: {e}");
        if let Err(e) = task.rollback() {
            let _ = writeln!(task.log, "rollback incomplete: {e}");
        } else {
            let _ = writeln!(task.log, "rollback complete");
        }
        return code;
    }
    0
}

#[cfg(test)]
mod tests {
    #[test]
    fn display_transport_requires_a_typed_installation_report_for_this_slot() {
        assert!(installed_gnome(json!(["installed", 7, true]), 7).unwrap());
        assert!(!installed_gnome(json!(["installed", 7, false]), 7).unwrap());
        for bad in [
            json!(["installed", 8, true]),
            json!(["installed", 7]),
            json!(["installed", 7, "false"]),
            json!(["installed", 7, true, true]),
            json!(["other", 7, true]),
        ] {
            assert!(installed_gnome(bad, 7).is_err());
        }
    }

    #[test]
    fn memory_gate_tracks_the_actual_boot_method() {
        let mut spec = catalog::Spec {
            name: "Test-Guest".into(),
            cpus: 2,
            memory_gb: 4,
            dynamic_memory: None,
            disk_gb: 32,
        };
        assert_eq!(boot_budget(&spec, true), (Memory::fixed(4), 5 << 30));
        assert_eq!(boot_budget(&spec, false), (Memory::fixed(6), 9 << 30));
        for max_gb in [4, 32] {
            spec.dynamic_memory = Some(catalog::DynamicMemory { min_gb: 2, max_gb });
            assert_eq!(
                boot_budget(&spec, true),
                (Memory::configured(&spec), 5 << 30)
            );
            assert_eq!(boot_budget(&spec, false), (Memory::fixed(6), 9 << 30));
        }
        spec.memory_gb = 12;
        assert_eq!(
            boot_budget(&spec, true),
            (Memory::configured(&spec), 13 << 30)
        );
        assert_eq!(boot_budget(&spec, false), (Memory::fixed(12), 15 << 30));
    }
    use super::*;

    #[test]
    fn only_completed_installations_may_have_ejected_media() {
        let root = Path::new(r"D:\example\vm");
        let boot = (0, root.join("install.iso").display().to_string());
        let answers = (1, root.join("answers.iso").display().to_string());
        let both = [answers.clone(), boot.clone()];
        assert!(check_media(root, &both, true).is_ok());
        for subset in [&both[..1], &both[1..], &both[..0]] {
            assert!(check_media(root, subset, true).is_err());
            assert!(check_media(root, subset, false).is_ok());
        }
        for invalid in [
            vec![boot.clone(), boot],
            vec![(0, answers.1.clone())],
            vec![(1, r"D:\example\other\answers.iso".into())],
            vec![(2, answers.1)],
        ] {
            assert!(check_media(root, &invalid, false).is_err());
        }
    }
}
