//! Windows-only host management. The provider builds the CIM XML itself,
//! including proper quoting, reference types and inherited default fields.
use super::{Network, desktop};
use std::{
    path::Path,
    thread::sleep,
    time::{Duration, Instant},
};
use uuid::Uuid;
use windows::Win32::System::{
    Com::{CLSCTX_INPROC_SERVER, CoCreateInstance},
    Wmi::{IWbemObjectTextSrc, WMI_OBJ_TEXT_WMI_DTD_2_0, WbemObjectTextSrc},
};
use wmi::{IWbemClassWrapper as Object, Variant, WMIConnection as Wmi};

mod memory;
pub(super) use memory::Memory;
mod network;
pub(super) use network::{Firewall, Service, acl_rules};
pub(super) type R<T> = Result<T, Box<dyn std::error::Error>>;
pub(super) const VM: &str = "Msvm_ComputerSystem";
pub(super) const SWITCH: &str = "Msvm_VirtualEthernetSwitch";
pub(super) const SETTINGS: &str = "Msvm_VirtualSystemSettingData";
pub(super) const RES: &str = "Msvm_ResourceAllocationSettingData";
pub(super) const STORAGE: &str = "Msvm_StorageAllocationSettingData";
pub(super) const NIC: &str = "Msvm_SyntheticEthernetPortSettingData";
pub(super) const PORT: &str = "Msvm_EthernetPortAllocationSettingData";
pub(super) const SECURITY: &str = "Msvm_EthernetSwitchPortSecuritySettingData";
pub(super) const ACL: &str = "Msvm_EthernetSwitchPortExtendedAclSettingData";
pub(super) const DISK: &str = "Microsoft:Hyper-V:Virtual Hard Disk";
pub(super) const DVD: &str = "Microsoft:Hyper-V:Virtual CD/DVD Disk";
pub(super) const DISK_DRIVE: &str = "Microsoft:Hyper-V:Synthetic Disk Drive";
pub(super) const DVD_DRIVE: &str = "Microsoft:Hyper-V:Synthetic DVD Drive";
pub(super) const GEN2: &str = "Microsoft:Hyper-V:SubType:2";

pub(super) fn argument(root: &Path) -> Result<&str, String> {
    desktop::catalog::check_location(root)?;
    root.to_str()
        .filter(|s| !s.contains(['"', '\0']) && !s.ends_with(['\\', '/']))
        .ok_or_else(|| "vm_root_invalid".into())
}
pub(super) fn ensure(ok: bool, msg: &'static str) -> R<()> {
    if ok { Ok(()) } else { Err(msg.into()) }
}
pub(super) fn one(mut rows: Vec<Object>) -> R<Object> {
    ensure(rows.len() == 1, "unexpected provider object count")?;
    Ok(rows.pop().unwrap())
}
fn query(db: &Wmi, q: &str) -> R<Vec<Object>> {
    Ok(db.exec_query(q)?.collect::<wmi::WMIResult<_>>()?)
}
pub(super) trait Fields {
    fn value<T: TryFrom<Variant>>(&self, name: &str) -> R<T>;
    fn string(&self, name: &str) -> R<String> {
        self.value(name)
    }
    fn list(&self, name: &str) -> R<Vec<String>> {
        self.value(name)
    }
    fn port_hosts(&self) -> R<Vec<String>>;
    fn id(&self) -> R<Uuid> {
        Ok(Uuid::parse_str(&self.string("Name")?)?)
    }
    fn state(&self) -> R<u16> {
        self.value("EnabledState")
    }
}
impl Fields for Object {
    fn port_hosts(&self) -> R<Vec<String>> {
        // detach clears the optional port binding with VT_NULL. Disk and
        // drive bindings still require an actual array.
        match self.get_property("HostResource")? {
            Variant::Null => Ok(Vec::new()),
            value => Ok(Vec::try_from(value)?),
        }
    }
    fn value<T: TryFrom<Variant>>(&self, name: &str) -> R<T> {
        self.get_property(name)?
            .try_into()
            .map_err(|_| format!("invalid CIM property {name}").into())
    }
}
pub(super) struct HyperV {
    pub db: Wmi,
    pub net: Wmi,
    pub management: Object,
    pub switching: Object,
    pub host: Object,
    xml: IWbemObjectTextSrc,
}

impl HyperV {
    pub fn connect() -> R<Self> {
        let db = Wmi::with_namespace_path(r"ROOT\virtualization\v2")?;
        let net = Wmi::with_namespace_path(r"ROOT\StandardCimv2")?;
        let management = one(query(
            &db,
            "SELECT * FROM Msvm_VirtualSystemManagementService",
        )?)?;
        let switching = one(query(
            &db,
            "SELECT * FROM Msvm_VirtualEthernetSwitchManagementService",
        )?)?;
        let host = one(query(&db, "SELECT * FROM Msvm_ComputerSystem")?
            .into_iter()
            .filter(|o| o.string("Name").is_ok_and(|s| Uuid::parse_str(&s).is_err()))
            .collect())?;
        // SAFETY: WMI initialized COM on this thread. No interfaces cross threads.
        let xml = unsafe { CoCreateInstance(&WbemObjectTextSrc, None, CLSCTX_INPROC_SERVER)? };
        Ok(Self {
            db,
            net,
            management,
            switching,
            host,
            xml,
        })
    }

    pub fn xml(&self, instance: &Object) -> R<String> {
        // SAFETY: both interfaces belong to this thread and are held by the caller.
        Ok(unsafe {
            self.xml
                .GetText(0, &instance.inner, WMI_OBJ_TEXT_WMI_DTD_2_0.0 as _, None)?
        }
        .to_string())
    }
    pub fn all(&self, class: &str) -> R<Vec<Object>> {
        query(&self.db, &format!("SELECT * FROM {class}"))
    }
    pub fn find(&self, class: &str, id: Uuid, name: &str) -> R<Object> {
        let mut found = None;
        for obj in self.all(class)? {
            let same = obj.string("ElementName")?.eq_ignore_ascii_case(name);
            let matched = Uuid::parse_str(&obj.string("Name")?).ok() == Some(id);
            ensure(matched == same, "resource identity changed")?;
            if same {
                ensure(found.replace(obj).is_none(), "duplicate resource")?
            }
        }
        found.ok_or_else(|| "resource missing".into())
    }
    pub fn related(&self, src: &Object, assoc: &str, class: &str) -> R<Vec<Object>> {
        query(
            &self.db,
            &format!(
                "ASSOCIATORS OF {{{}}} WHERE AssocClass={assoc} ResultClass={class}",
                src.path()?
            ),
        )
    }
    pub fn settings(&self, vm: &Object) -> R<Object> {
        one(self.related(vm, "Msvm_SettingsDefineState", SETTINGS)?)
    }
    pub fn parts(&self, cfg: &Object, class: &str) -> R<Vec<Object>> {
        self.related(cfg, "Msvm_VirtualSystemSettingDataComponent", class)
    }
    pub fn subtype(&self, cfg: &Object, class: &str, kind: &str) -> R<Vec<Object>> {
        let mut found = vec![];
        for item in self.parts(cfg, class)? {
            if item.string("ResourceSubType")?.eq_ignore_ascii_case(kind) {
                found.push(item)
            }
        }
        Ok(found)
    }
    pub fn template(&self, kind: &'static str) -> R<Object> {
        let filter = if kind == PORT {
            "ResourceType=33".to_owned()
        } else {
            format!("ResourceSubType='{kind}'")
        };
        let pool = one(query(
            &self.db,
            &format!("SELECT * FROM Msvm_ResourcePool WHERE Primordial=TRUE AND {filter}"),
        )?)?;
        let caps = one(self.related(
            &pool,
            "Msvm_ElementCapabilities",
            "Msvm_AllocationCapabilities",
        )?)?;
        let refs = query(
            &self.db,
            &format!(
                "REFERENCES OF {{{}}} WHERE ResultClass=Msvm_SettingsDefineCapabilities",
                caps.path()?
            ),
        )?;
        for rel in refs {
            if rel.value::<u16>("ValueRole")? == 0 {
                return Ok(self.db.get_object(rel.string("PartComponent")?)?);
            }
        }
        Err("resource template missing".into())
    }
    pub fn feature(&self, class: &'static str) -> R<Object> {
        one(query(
            &self.db,
            &format!("SELECT * FROM {class} WHERE InstanceID LIKE 'Microsoft:Definition%Default'"),
        )?)
    }
    pub fn invoke(
        &self,
        object: &Object,
        method: &str,
        args: Vec<(&str, Variant)>,
    ) -> R<(Object, Option<String>)> {
        let class = object.class()?;
        let params = self
            .db
            .get_object(&class)?
            .get_method(method)?
            .ok_or("no method input")?
            .spawn_instance()?;
        for (name, value) in args {
            params.put_property(name, value)?;
        }
        let out = self
            .db
            .exec_method(object.path()?, method, Some(&params))?
            .ok_or("no method response")?;
        let code = out.value::<u32>("ReturnValue")?;
        if code == 0 {
            return Ok((out, None));
        }
        if code != 4096 {
            return Err(format!("{class}.{method} return {code}").into());
        }
        let path = out.string("Job")?;
        let until = Instant::now() + Duration::from_secs(60);
        loop {
            let job = self.db.get_object(&path)?;
            let state = job.value::<u16>("JobState")?;
            match state {
                7 if job.value::<u16>("ErrorCode")? == 0 => return Ok((out, Some(path))),
                2..=6 | 11 | 12 if Instant::now() < until => sleep(Duration::from_millis(180)),
                _ => {
                    return Err(format!(
                        "{class}.{method} job {state}, error {:?}",
                        job.value::<u16>("ErrorCode").ok()
                    )
                    .into());
                }
            }
        }
    }
    pub fn define(&self, settings: &Object, ports: Vec<String>, switch: bool) -> R<Object> {
        let (service, class) = if switch {
            (&self.switching, SWITCH)
        } else {
            (&self.management, VM)
        };
        let mut args = vec![("SystemSettings", self.xml(settings)?.into())];
        if !ports.is_empty() {
            args.push(("ResourceSettings", ports.into()))
        }
        let (out, job) = self.invoke(service, "DefineSystem", args)?;
        let obj = if let Ok(path) = out.string("ResultingSystem") {
            self.db.get_object(path)?
        } else {
            let job = self
                .db
                .get_object(job.ok_or("missing creation identity")?)?;
            one(self.related(&job, "Msvm_AffectedJobElement", class)?)?
        };
        ensure(
            obj.class()?.eq_ignore_ascii_case(class)
                && !obj.id()?.is_nil()
                && obj.string("ElementName")? == settings.string("ElementName")?,
            "wrong created resource",
        )?;
        Ok(obj)
    }
    pub fn resources(&self, action: &str, config: Option<&Object>, items: &[Object]) -> R<()> {
        let modifying = action.starts_with("Modify");
        let feature = action.ends_with("FeatureSettings");
        let mut args = vec![];
        if let Some(cfg) = config {
            args.push(("AffectedConfiguration", cfg.path()?.into()))
        }
        let mut values = vec![];
        for obj in items {
            values.push(if modifying || config.is_some() {
                self.xml(obj)?
            } else {
                obj.path()?
            });
        }
        args.push((
            if feature {
                "FeatureSettings"
            } else {
                "ResourceSettings"
            },
            values.into(),
        ));
        self.invoke(&self.management, action, args)?;
        Ok(())
    }
    pub fn add(&self, cfg: &Object, resource: Object) -> R<()> {
        self.resources("AddResourceSettings", Some(cfg), &[resource])
    }
    pub fn modify(&self, resource: Object) -> R<()> {
        self.resources("ModifyResourceSettings", None, &[resource])
    }
    pub fn power_on(&self, vm: &Object) -> R<()> {
        ensure(vm.state()? == 3, "VM must be off")?;
        self.invoke(
            vm,
            "RequestStateChange",
            vec![("RequestedState", 2u16.into())],
        )?;
        Ok(())
    }
    pub fn shutdown(&self, vm: &Object) -> R<()> {
        let component = one(self.related(vm, "Msvm_SystemDevice", "Msvm_ShutdownComponent")?)?;
        self.invoke(
            &component,
            "InitiateShutdown",
            vec![
                ("Force", false.into()),
                ("Reason", "WSL Proxy".to_owned().into()),
            ],
        )?;
        Ok(())
    }
    pub fn assert_machine(&self, vm: &Object, root: &Path, name: &str) -> R<Object> {
        let cfg = self.settings(vm)?;
        ensure(
            cfg.string("VirtualSystemSubType")? == GEN2
                && Uuid::parse_str(&cfg.string("VirtualSystemIdentifier")?)? == vm.id()?
                && Path::new(&cfg.string("ConfigurationDataRoot")?) == root.join(name),
            "wrong generation or VM directory",
        )?;
        let disk = one(self.subtype(&cfg, STORAGE, DISK)?)?;
        let files = disk.list("HostResource")?;
        ensure(
            files.len() == 1 && Path::new(&files[0]) == root.join("lab.vhdx"),
            "wrong VM disk",
        )?;
        one(self.parts(&cfg, NIC)?)?;
        Ok(cfg)
    }
    pub fn port(&self, cfg: &Object) -> R<Object> {
        let port = one(self.parts(cfg, PORT)?)?;
        let nic = one(self.parts(cfg, NIC)?)?;
        ensure(
            self.db
                .get_object(port.string("Parent")?)?
                .path()?
                .eq_ignore_ascii_case(&nic.path()?),
            "wrong port parent",
        )?;
        Ok(port)
    }
    pub fn linked(&self, port: &Object, switch: Uuid) -> R<bool> {
        let hosts = port.port_hosts()?;
        if port.state()? == 3 {
            return Ok(false);
        }
        if hosts.is_empty() || hosts == [""] {
            ensure(
                port.string("PoolID").unwrap_or_default().is_empty(),
                "unexpected switch pool",
            )?;
            return Ok(false);
        }
        ensure(hosts.len() == 1, "multiple upstream switches")?;
        let dest = self.db.get_object(&hosts[0])?;
        ensure(
            dest.class()?.eq_ignore_ascii_case(SWITCH) && dest.id()? == switch,
            "unexpected switch",
        )?;
        Ok(true)
    }
    pub fn attach(&self, port: Object, switch: &Object) -> R<()> {
        port.put_property("HostResource", vec![switch.path()?])?;
        port.put_property("EnabledState", 2u16)?;
        self.modify(port)
    }
    pub fn detach(&self, port: Object) -> R<()> {
        port.put_property("EnabledState", 3u16)?;
        port.put_property("HostResource", Variant::Null)?;
        self.modify(port)
    }
}

// Replacing an ISO at the same path loses VMMS's per-VM read grant. Check
// the ACE for this VM's SID rather than granting access to every machine.
pub(super) fn vm_read_grant(path: &Path, id: Uuid) -> R<bool> {
    use std::{os::windows::ffi::OsStrExt, ptr};
    use windows_sys::Win32::{
        Foundation::LocalFree,
        Security::{
            ACCESS_ALLOWED_ACE, ACE_HEADER, ACL,
            Authorization::{ConvertStringSidToSidW, GetNamedSecurityInfoW, SE_FILE_OBJECT},
            DACL_SECURITY_INFORMATION, EqualSid, GetAce,
        },
        Storage::FileSystem::FILE_READ_DATA,
        System::SystemServices::ACCESS_ALLOWED_ACE_TYPE,
    };
    struct Local(*mut std::ffi::c_void);
    impl Drop for Local {
        fn drop(&mut self) {
            unsafe { LocalFree(self.0) };
        }
    }
    let mut sid = String::from("S-1-5-83-1");
    for bytes in id.to_bytes_le().as_chunks::<4>().0 {
        sid.push_str(&format!("-{}", u32::from_le_bytes(*bytes)));
    }
    let sid: Vec<_> = sid.encode_utf16().chain([0]).collect();
    let name: Vec<_> = path.as_os_str().encode_wide().chain([0]).collect();
    let mut acl: *mut ACL = ptr::null_mut();
    let mut sd = Local(ptr::null_mut());
    let mut expected = Local(ptr::null_mut());
    // SAFETY: Windows owns the layout and validates the DACL. The descriptor
    // and SID are live until all ACE comparisons have completed.
    unsafe {
        ensure(
            ConvertStringSidToSidW(sid.as_ptr(), &mut expected.0) != 0,
            "VM SID",
        )?;
        let status = GetNamedSecurityInfoW(
            name.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            ptr::null_mut(),
            ptr::null_mut(),
            &mut acl,
            ptr::null_mut(),
            &mut sd.0,
        );
        ensure(status == 0 && !acl.is_null(), "image DACL")?;
        for index in 0..(*acl).AceCount {
            let mut raw = ptr::null_mut();
            ensure(
                GetAce(acl, index.into(), &mut raw) != 0 && !raw.is_null(),
                "image permission",
            )?;
            if (*raw.cast::<ACE_HEADER>()).AceType as u32 != ACCESS_ALLOWED_ACE_TYPE {
                continue;
            }
            let ace = &*raw.cast::<ACCESS_ALLOWED_ACE>();
            if ace.Mask & FILE_READ_DATA != 0
                && EqualSid((&raw const ace.SidStart).cast_mut().cast(), expected.0) != 0
            {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    #[ignore = "read-only check of a locally enrolled VM"]
    fn enrolled_file_grants_are_per_vm() -> R<()> {
        let machines = desktop::catalog::catalog()?;
        ensure(!machines.is_empty(), "no enrolled VM")?;
        for entry in &machines {
            let id = Uuid::parse_str(&entry.target.vm_id)?;
            // Only the legacy registration keeps a management DVD attached.
            let media = (entry.slot == 0).then_some("managed.iso");
            for name in std::iter::once("lab.vhdx").chain(media) {
                let path = entry.target.root.join(name);
                assert!(vm_read_grant(&path, id)?);
                assert!(!vm_read_grant(&path, Uuid::new_v4())?);
                for other in &machines {
                    if other.target.vm_id != entry.target.vm_id {
                        assert!(!vm_read_grant(
                            &path,
                            Uuid::parse_str(&other.target.vm_id)?
                        )?);
                    }
                }
            }
        }
        Ok(())
    }

    #[test]
    #[ignore = "requires the local Hyper-V WMI provider; never submits a method"]
    fn windows_method_inputs_and_firewall_are_valid_without_applying_changes() -> R<()> {
        use windows::Win32::NetworkManagement::WindowsFirewall::*;
        let db = Wmi::with_namespace_path(r"ROOT\virtualization\v2")?;
        let host = query(&db, "SELECT * FROM Msvm_ComputerSystem")?
            .into_iter()
            .find(|o| o.id().is_err())
            .ok_or("host")?;
        let vm = db.get_object(SETTINGS)?.spawn_instance()?;
        vm.put_property("ElementName", "Guest-Test".to_owned())?;
        vm.put_property("VirtualSystemSubType", GEN2.to_owned())?;
        vm.put_property("AutomaticStartupAction", 2u16)?;
        vm.put_property("AutomaticShutdownAction", 4u16)?;
        vm.put_property("AutomaticSnapshotsEnabled", false)?;
        vm.put_property("UserSnapshotType", 2u16)?;
        vm.put_property("SecureBootEnabled", false)?;
        let xml = unsafe { CoCreateInstance(&WbemObjectTextSrc, None, CLSCTX_INPROC_SERVER)? };
        let h = HyperV {
            net: Wmi::with_namespace_path(r"ROOT\StandardCimv2")?,
            management: db.get_object("Msvm_VirtualSystemManagementService")?,
            switching: db.get_object("Msvm_VirtualEthernetSwitchManagementService")?,
            host,
            db,
            xml,
        };
        let text = h.xml(&vm)?;
        assert!(text.contains("Guest-Test") && text.contains(GEN2));
        let signature = h
            .management
            .get_method("DefineSystem")?
            .unwrap()
            .spawn_instance()?;
        signature.put_property("SystemSettings", text)?;
        let mut features = vec![];
        for rule in acl_rules(Network::for_slot(5)?) {
            features.push(h.xml(&rule.feature(&h)?)?);
        }
        h.management
            .get_method("AddFeatureSettings")?
            .unwrap()
            .spawn_instance()?
            .put_property("FeatureSettings", features)?;
        let port = h.db.get_object(PORT)?.spawn_instance()?;
        port.put_property("HostResource", vec![h.host.path()?])?;
        port.put_property("EnabledState", 3u16)?;
        assert!(h.xml(&port)?.contains("Msvm_ComputerSystem"));
        port.put_property("HostResource", Variant::Null)?;
        let service = h.db.get_object("Msvm_ShutdownComponent")?;
        let args = service
            .get_method("InitiateShutdown")?
            .unwrap()
            .spawn_instance()?;
        args.put_property("Force", false)?;
        let sw =
            h.db.get_object("Msvm_VirtualEthernetSwitchSettingData")?
                .spawn_instance()?;
        sw.put_property("ElementName", "WPL-Example".to_owned())?;
        let args = h
            .switching
            .get_method("DefineSystem")?
            .unwrap()
            .spawn_instance()?;
        args.put_property("SystemSettings", h.xml(&sw)?)?;
        let alias = query(&h.net, "SELECT Name FROM MSFT_NetAdapter")?
            .into_iter()
            .filter_map(|a| a.string("Name").ok())
            .find(|n| n.starts_with("vEthernet ("))
            .ok_or("no local Hyper-V adapter")?;
        let aliases = network::interfaces(&alias)?;
        unsafe {
            let rule: INetFwRule = CoCreateInstance(&NetFwRule, None, CLSCTX_INPROC_SERVER)?;
            rule.SetInterfaces(&aliases)
                .expect("firewall interface array");
            let policy: INetFwPolicy2 =
                CoCreateInstance(&NetFwPolicy2, None, CLSCTX_INPROC_SERVER)?;
            let test_name = windows::core::BSTR::from(format!("absent-{}", Uuid::new_v4()));
            assert_eq!(
                policy.Rules()?.Item(&test_name).unwrap_err().code().0 as u32,
                0x80070002
            );
        }
        Ok(())
    }
}
