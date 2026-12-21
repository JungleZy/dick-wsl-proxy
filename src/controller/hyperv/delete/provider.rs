//! Local Hyper-V WMI v2 provider. Object paths used by DestroySystem come
//! only from the provider, after matching both UUID and display name.
use super::{
    Entry, disk,
    host::{
        Error::{self, *},
        HyperV, Inventory, Machine, Result, System, guid,
    },
};
use serde::{Deserialize, de::DeserializeOwned};
use std::{
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use uuid::Uuid;
use wmi::WMIConnection;

const NS: &str = r"ROOT\virtualization\v2";
const VM_SERVICE: &str = "Msvm_VirtualSystemManagementService";
const SWITCH_SERVICE: &str = "Msvm_VirtualEthernetSwitchManagementService";
const COMPONENT: &str = "Msvm_VirtualSystemSettingDataComponent";
const PORT: &str = "Msvm_EthernetPortAllocationSettingData";

#[derive(Deserialize)]
struct Object {
    #[serde(rename = "__PATH")]
    path: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Device {
    #[serde(rename = "__PATH")]
    path: String,
    name: String,
    element_name: String,
    enabled_state: u16,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Settings {
    #[serde(rename = "__PATH")]
    path: String,
    virtual_system_identifier: String,
    virtual_system_sub_type: String,
    configuration_data_root: String,
    is_saved: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Drive {
    resource_sub_type: String,
    host_resource: Option<Vec<String>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Resource {
    resource_type: u16,
    resource_sub_type: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Port {
    host_resource: Option<Vec<String>>,
    enabled_state: Option<u16>,
    #[serde(rename = "PoolID")]
    pool: Option<String>,
}

impl Port {
    fn resources(&self) -> impl Iterator<Item = &str> {
        self.host_resource
            .iter()
            .flatten()
            .map(String::as_str)
            .filter(|s| !s.is_empty())
    }

    fn connected(&self) -> bool {
        // Disconnect can leave a disabled allocation with the previous
        // switch still in HostResource. It is no longer a live connection.
        self.enabled_state != Some(3)
            && (self.resources().next().is_some()
                || self.pool.as_ref().is_some_and(|s| !s.is_empty()))
    }
}

#[derive(Deserialize)]
struct Address {
    #[serde(rename = "IPAddress")]
    address: String,
    #[serde(rename = "PrefixLength")]
    prefix: u8,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Outcome {
    return_value: u32,
    job: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Job {
    job_state: u16,
    error_code: Option<u16>,
}

fn one<T>(mut rows: Vec<T>) -> Result<T> {
    if rows.len() != 1 {
        return Err(Identity);
    }
    Ok(rows.pop().unwrap())
}

fn select<'a>(devices: &'a [Device], id: Uuid, name: &str) -> Result<Option<&'a Device>> {
    let mut found = None;
    for device in devices {
        let by_id = guid(&device.name)? == id;
        let by_name = device.element_name.eq_ignore_ascii_case(name);
        if by_id != by_name || (by_id && found.replace(device).is_some()) {
            return Err(Identity);
        }
    }
    Ok(found)
}

fn wait_job(out: Outcome, failure: Error, mut poll: impl FnMut(&str) -> Result<Job>) -> Result<()> {
    match out.return_value {
        0 => return Ok(()),
        4096 => {}
        _ => return Err(failure),
    }
    let path = out.job.filter(|s| !s.is_empty()).ok_or(failure)?;
    let deadline = Instant::now() + Duration::from_secs(90);
    loop {
        let job = poll(&path)?;
        match job.job_state {
            7 if job.error_code == Some(0) => return Ok(()),
            2..=6 | 11 | 12 if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(200))
            }
            2..=6 | 11 | 12 => return Err(Timeout),
            _ => return Err(failure),
        }
    }
}

pub(super) struct Provider {
    vmms: WMIConnection,
    network: WMIConnection,
    vm_service: String,
    switch_service: String,
}

impl Provider {
    pub(super) fn connect() -> Result<Self> {
        let vmms = WMIConnection::with_namespace_path(NS).map_err(|_| Error::Provider)?;
        let network = WMIConnection::with_namespace_path(r"ROOT\StandardCimv2")
            .map_err(|_| Error::Provider)?;
        // An unelevated query can return the host alone with no error.
        // Require both management services, including on a pending retry.
        let service = |class: &str| -> Result<String> {
            let rows = vmms
                .raw_query::<Object>(format!("SELECT * FROM {class}"))
                .map_err(|_| Error::Provider)?;
            Ok(one(rows).map_err(|_| Error::Provider)?.path)
        };
        let vm_service = service(VM_SERVICE)?;
        let switch_service = service(SWITCH_SERVICE)?;
        Ok(Self {
            vmms,
            network,
            vm_service,
            switch_service,
        })
    }

    fn query<T: DeserializeOwned>(&self, query: &str) -> Result<Vec<T>> {
        self.vmms.raw_query(query).map_err(|_| Error::Provider)
    }

    fn related<T: DeserializeOwned>(&self, path: &str, assoc: &str, class: &str) -> Result<Vec<T>> {
        self.query(&format!(
            "ASSOCIATORS OF {{{path}}} WHERE AssocClass={assoc} ResultClass={class}"
        ))
    }

    fn vms(&self) -> Result<Vec<Device>> {
        let mut systems: Vec<Device> = self.query("SELECT * FROM Msvm_ComputerSystem")?;
        // The host uses its computer name. Guest names are UUIDs. Caption is
        // localized, so filtering on the English caption would lose guests.
        let total = systems.len();
        systems.retain(|s| Uuid::parse_str(&s.name).is_ok());
        if systems.len() + 1 != total {
            return Err(Error::Provider);
        }
        Ok(systems)
    }

    fn drives(&self, settings: &str) -> Result<Vec<PathBuf>> {
        let drives =
            self.related::<Drive>(settings, COMPONENT, "Msvm_StorageAllocationSettingData")?;
        drives
            .into_iter()
            .filter(|d| {
                d.resource_sub_type
                    .eq_ignore_ascii_case("Microsoft:Hyper-V:Virtual Hard Disk")
            })
            .map(|d| {
                let path = PathBuf::from(one(d.host_resource.ok_or(Identity)?)?);
                if !path.is_absolute() {
                    return Err(Identity);
                }
                Ok(path)
            })
            .collect()
    }

    fn machine(&self, vm: &Device, current: &str, has_checkpoint: bool) -> Result<Machine> {
        let settings: Settings = self
            .vmms
            .get_by_path(current)
            .map_err(|_| Error::Provider)?;
        if guid(&settings.virtual_system_identifier)? != guid(&vm.name)? {
            return Err(Identity);
        }
        // A pass-through disk would not appear among VHD allocations.
        // Require one synthetic drive as well as one VHDX backing file.
        let drives =
            self.related::<Resource>(current, COMPONENT, "Msvm_ResourceAllocationSettingData")?;
        let mut disks = drives.iter().filter(|r| r.resource_type == 17);
        if !disks.next().is_some_and(|r| {
            r.resource_sub_type
                .eq_ignore_ascii_case("Microsoft:Hyper-V:Synthetic Disk Drive")
        }) || disks.next().is_some()
        {
            return Err(Identity);
        }
        let nics =
            self.related::<Object>(current, COMPONENT, "Msvm_SyntheticEthernetPortSettingData")?;
        let ports = self.related::<Port>(current, COMPONENT, PORT)?;
        Ok(Machine {
            path: vm.path.clone(),
            off: vm.enabled_state == 3 && !settings.is_saved,
            has_checkpoint,
            generation_two: settings.virtual_system_sub_type == "Microsoft:Hyper-V:SubType:2",
            config_root: PathBuf::from(settings.configuration_data_root),
            drives: self.drives(&settings.path)?,
            nics: nics.len(),
            connected: ports.iter().any(Port::connected),
        })
    }

    fn internal_port(&self, switch: &Device) -> Result<()> {
        // Internal means exactly one host port, with no external uplink or
        // attached guest. Inactive guests are checked separately below.
        let ports =
            self.related::<Object>(&switch.path, "Msvm_SystemDevice", "Msvm_EthernetSwitchPort")?;
        if ports.len() > 1 {
            return Err(InUse);
        }
        let settings = self.related::<Port>(&one(ports)?.path, "Msvm_ElementSettingData", PORT)?;
        let port = one(settings)?;
        let resource = one(port.host_resource.ok_or(Identity)?)?;
        let relative = resource
            .rsplit_once(':')
            .map_or(resource.as_str(), |(_, path)| path);
        if !relative
            .split_once('.')
            .is_some_and(|(class, _)| class.eq_ignore_ascii_case("Msvm_ComputerSystem"))
        {
            return Err(Identity);
        }
        Ok(())
    }
}

impl HyperV for Provider {
    fn vm_present(&self, entry: &Entry) -> Result<bool> {
        Ok(select(&self.vms()?, guid(&entry.target.vm_id)?, &entry.spec.name)?.is_some())
    }

    fn inventory(&self, entry: &Entry) -> Result<Inventory> {
        let systems = self.vms()?;
        let selected = select(&systems, guid(&entry.target.vm_id)?, &entry.spec.name)?;
        let mut target = None;
        let mut other_drives = Vec::new();
        for vm in &systems {
            let current = one(self.related::<Object>(
                &vm.path,
                "Msvm_SettingsDefineState",
                "Msvm_VirtualSystemSettingData",
            )?)?;
            let snapshots = self.related::<Object>(
                &vm.path,
                "Msvm_SnapshotOfVirtualSystem",
                "Msvm_VirtualSystemSettingData",
            )?;
            if selected.is_some_and(|v| v.path == vm.path) {
                target = Some(self.machine(vm, &current.path, !snapshots.is_empty())?);
            } else {
                for s in std::iter::once(current).chain(snapshots) {
                    other_drives.extend(self.drives(&s.path)?);
                }
            }
        }
        Ok(Inventory {
            target,
            other_drives,
        })
    }

    fn private_switch(&self, entry: &Entry, id: Uuid) -> Result<Option<String>> {
        let name = format!("{}-Internal", entry.spec.name);
        let switches = self.query("SELECT * FROM Msvm_VirtualEthernetSwitch")?;
        let Some(switch) = select(&switches, id, &name)? else {
            return Ok(None);
        };
        self.internal_port(switch)?;
        // A configured switch reference persists even when a VM is powered
        // off and has no live switch port.
        let ports: Vec<Port> = self.query(
            "SELECT HostResource, PoolID, EnabledState FROM Msvm_EthernetPortAllocationSettingData",
        )?;
        let needle = id.to_string();
        if ports
            .iter()
            .filter(|p| p.connected())
            .flat_map(Port::resources)
            .any(|s| s.to_ascii_lowercase().contains(&needle))
        {
            return Err(InUse);
        }
        // Only the validated catalog name (ASCII letters/digits, '-' and '_')
        // is used here, never a user-provided WQL expression.
        let ips: Vec<Address> = self.network.raw_query(format!(
            "SELECT IPAddress, PrefixLength FROM MSFT_NetIPAddress WHERE AddressFamily=2 AND InterfaceAlias='vEthernet ({name})'"
        )).map_err(|_| Error::Provider)?;
        let ip = one(ips)?;
        if ip.prefix != 30 || ip.address != entry.network().host.to_string() {
            return Err(Identity);
        }
        Ok(Some(switch.path.clone()))
    }

    fn disk_id(&self, path: &Path) -> Result<Uuid> {
        disk::private_id(path)
    }

    fn parent(&self, path: &Path) -> Result<Option<PathBuf>> {
        disk::parent(path)
    }

    fn destroy(&mut self, system: System, path: &str) -> Result<()> {
        let (class, service, failure) = match system {
            System::Vm => (VM_SERVICE, &self.vm_service, RemoveVm),
            System::Switch => (SWITCH_SERVICE, &self.switch_service, RemoveSwitch),
        };
        let signature = self
            .vmms
            .get_object(class)
            .and_then(|class| class.get_method("DestroySystem"))
            .map_err(|_| Error::Provider)?
            .ok_or(Error::Provider)?;
        let args = signature.spawn_instance().map_err(|_| failure)?;
        args.put_property("AffectedSystem", path.to_owned())
            .map_err(|_| failure)?;
        if system == System::Vm {
            // Scanning the other disks may have taken time. Never accept a
            // transition to saved/running just because the VM was off earlier.
            let current: Device = self.vmms.get_by_path(path).map_err(|_| failure)?;
            if current.enabled_state != 3 {
                return Err(InUse);
            }
        }
        let result = self
            .vmms
            .exec_method(service, "DestroySystem", Some(&args))
            .map_err(|_| failure)?
            .ok_or(failure)?;
        wait_job(result.into_desr().map_err(|_| failure)?, failure, |job| {
            self.vmms.get_by_path(job).map_err(|_| failure)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn id_and_display_name_must_match_one_provider_object() {
        let id = Uuid::new_v4();
        let device = |id: Uuid, name: &str| Device {
            path: "provider-path".into(),
            name: id.to_string().to_uppercase(),
            element_name: name.into(),
            enabled_state: 3,
        };
        let devices = [device(id, "Test")];
        assert_eq!(
            select(&devices, id, "Test").unwrap().unwrap().path,
            "provider-path"
        );
        assert!(select(&devices, Uuid::new_v4(), "Test").is_err());
        assert!(select(&devices, id, "Other").is_err());
        let devices = [device(id, "Test"), device(Uuid::new_v4(), "TEST")];
        assert!(select(&devices, id, "Test").is_err());
    }

    #[test]
    fn disabled_nic_can_retain_its_former_switch() {
        let mut port = Port {
            host_resource: Some(vec!["switch".into()]),
            pool: None,
            enabled_state: Some(3),
        };
        assert!(!port.connected());
        port.enabled_state = Some(2);
        assert!(port.connected());
        port.host_resource = None;
        assert!(!port.connected());
        port.pool = Some("pool".into());
        assert!(port.connected());
    }

    #[test]
    fn accepts_only_successful_immediate_or_completed_jobs() {
        let outcome = |code| Outcome {
            return_value: code,
            job: Some("provider-job".into()),
        };
        assert_eq!(wait_job(outcome(0), RemoveVm, |_| unreachable!()), Ok(()));
        assert_eq!(
            wait_job(outcome(5), RemoveVm, |_| unreachable!()),
            Err(RemoveVm)
        );
        assert_eq!(
            wait_job(
                Outcome {
                    return_value: 4096,
                    job: None
                },
                RemoveSwitch,
                |_| unreachable!()
            ),
            Err(RemoveSwitch)
        );
        for (state, error) in [(7, Some(1)), (7, None), (8, Some(0)), (10, Some(1))] {
            assert_eq!(
                wait_job(outcome(4096), RemoveVm, |_| Ok(Job {
                    job_state: state,
                    error_code: error
                })),
                Err(RemoveVm)
            );
        }
        let mut states = [4, 7].into_iter();
        wait_job(outcome(4096), RemoveVm, |path| {
            assert_eq!(path, "provider-job");
            Ok(Job {
                job_state: states.next().unwrap(),
                error_code: Some(0),
            })
        })
        .unwrap();
        assert_eq!(states.next(), None);
    }
}
