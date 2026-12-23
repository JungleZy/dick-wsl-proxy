//! Slot zero stays on its original disk, network and registration. Each added
//! machine owns its own directory and a fixed /30, port pair and service ID.
use super::{NAME, Target, directory, read};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    net::{Ipv4Addr, SocketAddrV4},
    path::{Path, PathBuf},
};

pub const MAX_SLOT: u8 = 63;
pub const GPU_SETTINGS: &str = "gpu-p.json";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GpuSettings {
    pub vm_id: String,
    pub enabled: bool,
}

impl Target {
    // Keep old catalogs readable, and never inherit a host device via a disk copy.
    pub fn gpu_p(&self) -> Result<bool, String> {
        let file = self.root.join(GPU_SETTINGS);
        check_location(&file)?;
        if !file.try_exists().map_err(|_| "vm_gpu_settings")? {
            return Ok(false);
        }
        let data = std::fs::read(&file).map_err(|_| "vm_gpu_settings")?;
        let settings: GpuSettings = serde_json::from_slice(&data).map_err(|_| "vm_gpu_settings")?;
        if settings.vm_id != self.vm_id {
            return Err("vm_identity_changed".into());
        }
        Ok(settings.enabled)
    }
}

pub const RECORD: &str = "machine.json";

pub fn pool() -> Result<PathBuf, String> {
    Ok(directory()?.join("machines"))
}
pub fn folder(slot: u8) -> String {
    format!("vm-{slot:02}")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DynamicMemory {
    pub min_gb: u8,
    pub max_gb: u8,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Spec {
    pub name: String,
    pub cpus: u8,
    /// Startup RAM for both modes. Older registrations only store this value.
    pub memory_gb: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dynamic_memory: Option<DynamicMemory>,
    pub disk_gb: u16,
}
impl Spec {
    pub fn validate(&self) -> Result<(), String> {
        let name = self.name.as_bytes();
        if !(1..=32).contains(&name.len())
            || !name[0].is_ascii_alphabetic()
            || !name
                .iter()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
            || matches!(
                self.name.to_ascii_uppercase().as_str(),
                "PRN" | "CON" | "AUX" | "NUL"
            )
            || (name.len() == 4
                && (self.name[..3].eq_ignore_ascii_case("COM")
                    || self.name[..3].eq_ignore_ascii_case("LPT"))
                && name[3].is_ascii_digit())
        {
            return Err("vm_name_invalid".into());
        }
        if !(1..=16).contains(&self.cpus)
            || !(4..=32).contains(&self.memory_gb)
            || !(32..=512).contains(&self.disk_gb)
        {
            return Err("vm_size_invalid".into());
        }
        if let Some(m) = self.dynamic_memory
            && (m.min_gb == 0
                || m.min_gb >= m.max_gb
                || m.max_gb > 32
                || !(m.min_gb..=m.max_gb).contains(&self.memory_gb))
        {
            return Err("vm_dynamic_memory_invalid".into());
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Network {
    pub host: Ipv4Addr,
    pub guest: Ipv4Addr,
    pub ingress: SocketAddrV4,
    pub witness: u16,
    pub channel: u32,
}
impl Network {
    pub fn for_slot(slot: u8) -> Result<Self, String> {
        if slot > MAX_SLOT {
            return Err("vm_slot_invalid".into());
        }
        let host = Ipv4Addr::new(10, 203, 254, 4 * slot + 1);
        let guest = Ipv4Addr::new(10, 203, 254, 4 * slot + 2);
        let port = 46739 + 2 * u16::from(slot);
        Ok(Self {
            host,
            guest,
            ingress: SocketAddrV4::new(host, port),
            witness: port + 1,
            channel: 0xb694 + 16 * u32::from(slot),
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MachineRecord {
    pub spec: Spec,
    pub vm_id: String,
    pub slot: u8,
    /// Absent on machines whose data lives directly in the slot directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub install_parent: Option<PathBuf>,
}
impl MachineRecord {
    pub fn target(&self) -> Result<Target, String> {
        self.target_at(&pool()?)
    }
    fn target_at(&self, base: &Path) -> Result<Target, String> {
        if self.slot == 0
            || self.slot > MAX_SLOT
            || !uuid::Uuid::parse_str(&self.vm_id)
                .is_ok_and(|v| v.to_string() == self.vm_id && !v.is_nil())
        {
            return Err("vm_record_invalid".into());
        }
        Ok(Target {
            root: machine_root(base, self.slot, &self.spec, self.install_parent.as_deref())?,
            vm_id: self.vm_id.clone(),
        })
    }
}

const BAD_LOCATION: &str = "vm_location_invalid";
pub fn machine_root(
    pool: &Path,
    slot: u8,
    spec: &Spec,
    parent: Option<&Path>,
) -> Result<PathBuf, String> {
    spec.validate()?;
    let Some(parent) = parent else {
        return Ok(pool.join(folder(slot)));
    };
    let raw = parent.to_str().ok_or(BAD_LOCATION)?;
    if !parent.is_absolute()
        || raw.split(['\\', '/']).any(|s| matches!(s, "." | ".."))
        || raw
            .chars()
            .any(|c| c.is_control() || "\"*?<>|[]".contains(c))
    {
        return Err(BAD_LOCATION.into());
    }
    #[cfg(windows)]
    if !matches!(parent.components().next(),Some(std::path::Component::Prefix(p)) if matches!(p.kind(),std::path::Prefix::Disk(_)))
        || raw[2..].contains(':')
    {
        return Err(BAD_LOCATION.into());
    }
    let root = parent.join(&spec.name);
    if root.as_os_str().to_string_lossy().encode_utf16().count() > 165 || overlaps(&root, pool) {
        return Err(BAD_LOCATION.into());
    }
    Ok(root)
}

fn overlaps(a: &Path, b: &Path) -> bool {
    let fold = |p: &Path| PathBuf::from(p.to_string_lossy().to_lowercase());
    let (a, b) = (fold(a), fold(b));
    a.starts_with(&b) || b.starts_with(&a)
}

pub fn check_location(path: &Path) -> Result<(), String> {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Storage::FileSystem::GetDriveTypeW;
        let Some(std::path::Component::Prefix(p)) = path.components().next() else {
            return Err(BAD_LOCATION.into());
        };
        let std::path::Prefix::Disk(drive) = p.kind() else {
            return Err(BAD_LOCATION.into());
        };
        let root = [drive as u16, 58, 92, 0];
        // SAFETY: root is a terminated drive root, e.g. D:\.
        if unsafe { GetDriveTypeW(root.as_ptr()) } != 3 {
            return Err(BAD_LOCATION.into());
        }
        crate::installer::assert_no_reparse(path).map_err(|_| BAD_LOCATION)?;
    }
    #[cfg(not(windows))]
    if path.ancestors().any(Path::is_symlink) {
        return Err(BAD_LOCATION.into());
    }
    Ok(())
}

/// Reserve only a fresh child of the chosen parent. Slot allocation and
/// network identity always remain under the account's central catalog lock.
pub fn reserve_location(
    slot: u8,
    spec: &Spec,
    parent: Option<&Path>,
    entries: &[Entry],
) -> Result<PathBuf, String> {
    reserve_at(&pool()?, slot, spec, parent, entries)
}

fn reserve_at(
    pool: &Path,
    slot: u8,
    spec: &Spec,
    parent: Option<&Path>,
    entries: &[Entry],
) -> Result<PathBuf, String> {
    if !(1..=MAX_SLOT).contains(&slot) || entries.iter().any(|e| e.slot == slot) {
        return Err("vm_slot_invalid".into());
    }
    let index = pool.join(folder(slot));
    check_location(&index)?;
    let root = machine_root(pool, slot, spec, parent)?;
    if let Some(base) = parent {
        check_location(&root)?;
        if !base.is_dir()
            || overlaps(&root, &directory()?)
            || overlaps(&root, &crate::paths::data_dir()?)
            || entries.iter().any(|e| overlaps(&root, &e.target.root))
        {
            return Err(BAD_LOCATION.into());
        }
        if root.try_exists().map_err(|_| BAD_LOCATION)? {
            return Err("vm_location_taken".into());
        }
    }
    std::fs::create_dir(&index).map_err(|_| "vm_creation_io")?;
    if parent.is_some() {
        #[cfg(windows)]
        let created = crate::installer::create_machine_directory(&root);
        #[cfg(not(windows))]
        let created = std::fs::create_dir(&root);
        if created.is_err() {
            let _ = std::fs::remove_dir(&index);
            return Err("vm_location_create".into());
        }
    }
    Ok(root)
}
#[derive(Clone, Debug)]
pub struct Entry {
    pub target: Target,
    pub spec: Spec,
    pub slot: u8,
}
impl Entry {
    pub fn legacy(target: Target) -> Self {
        Self {
            target,
            spec: Spec {
                name: NAME.into(),
                cpus: 2,
                memory_gb: 4,
                dynamic_memory: None,
                disk_gb: 12,
            },
            slot: 0,
        }
    }
    pub fn network(&self) -> Network {
        Network::for_slot(self.slot).expect("validated catalog slot")
    }
}
fn read_record(root: &Path) -> Result<MachineRecord, String> {
    let raw = read(&root.join(RECORD)).map_err(|_| "vm_record_unavailable")?;
    serde_json::from_slice(&raw).map_err(|_| "vm_record_invalid".into())
}
impl Target {
    /// Validate just the addressed machine. A missing sibling cannot prevent a
    /// healthy machine from being stopped.
    pub fn registered(&self) -> Result<Entry, String> {
        let pool = pool()?;
        if self.root.parent() != Some(pool.as_path()) && Self::load()?.as_ref() == Some(self) {
            return Ok(Entry::legacy(self.clone()));
        }
        self.registered_at(&pool)
    }
    fn registered_at(&self, pool: &Path) -> Result<Entry, String> {
        check_location(&self.root)?;
        let rec = read_record(&self.root)?;
        if &rec.target_at(pool)? == self {
            let index = pool.join(folder(rec.slot));
            if self.root != index {
                check_location(&index)?;
                if read_record(&index)? != rec {
                    return Err("vm_identity_changed".into());
                }
            }
            return Ok(Entry {
                target: self.clone(),
                spec: rec.spec,
                slot: rec.slot,
            });
        }
        Err("vm_identity_changed".into())
    }
}
pub fn catalog() -> Result<Vec<Entry>, String> {
    let mut list = Vec::new();
    if let Some(old) = Target::load()? {
        list.push(Entry::legacy(old))
    }
    let root = pool()?;
    read_pool(&root, &mut list)?;
    Ok(list)
}

fn read_pool(root: &Path, list: &mut Vec<Entry>) -> Result<(), String> {
    if root.try_exists().map_err(|_| "vm_record_unavailable")? {
        for item in std::fs::read_dir(root).map_err(|_| "vm_record_unavailable")? {
            let path = item.map_err(|_| "vm_record_unavailable")?.path();
            if !path
                .file_name()
                .and_then(|s| s.to_str())
                .is_some_and(|s| s.starts_with("vm-"))
                || !path
                    .join(RECORD)
                    .try_exists()
                    .map_err(|_| "vm_record_unavailable")?
            {
                continue;
            }
            check_location(&path)?;
            let rec = read_record(&path)?;
            let target = rec.target_at(root)?;
            if root.join(folder(rec.slot)) != path || path.is_symlink() {
                return Err("vm_identity_changed".into());
            }
            list.push(Entry {
                target,
                spec: rec.spec,
                slot: rec.slot,
            });
        }
    }
    list.sort_by_key(|e| e.slot);
    let mut ids = HashSet::new();
    let mut names = HashSet::new();
    for item in list.iter() {
        if !ids.insert(&item.target.vm_id) || !names.insert(item.spec.name.to_ascii_lowercase()) {
            return Err("vm_identity_changed".into());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gpu_preference_is_opt_in_and_bound_to_the_machine() {
        let root = std::env::temp_dir().join(format!("hv-gpu-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let target = Target {
            vm_id: uuid::Uuid::new_v4().to_string(),
            root: root.clone(),
        };
        let path = root.join(GPU_SETTINGS);
        assert!(!target.gpu_p().unwrap());
        for enabled in [true, false] {
            let settings = GpuSettings {
                vm_id: target.vm_id.clone(),
                enabled,
            };
            std::fs::write(&path, serde_json::to_vec(&settings).unwrap()).unwrap();
            assert_eq!(target.gpu_p(), Ok(enabled));
        }
        std::fs::write(&path, br#"{"vm_id":"other","enabled":true}"#).unwrap();
        assert!(target.gpu_p().is_err());
        std::fs::remove_file(path).unwrap();
        std::fs::remove_dir(root).unwrap();
    }

    #[test]
    fn legacy_specs_keep_their_shape_and_dynamic_limits_are_strict() {
        let old = serde_json::json!({"name":"Test-Guest","cpus":2,"memory_gb":4,"disk_gb":32});
        let mut spec: Spec = serde_json::from_value(old.clone()).unwrap();
        assert_eq!(spec.dynamic_memory, None);
        assert_eq!(serde_json::to_value(&spec).unwrap(), old);
        for (min_gb, max_gb) in [(2, 8), (1, 4), (4, 32)] {
            spec.dynamic_memory = Some(DynamicMemory { min_gb, max_gb });
            spec.validate().unwrap();
            let bytes = serde_json::to_vec(&spec).unwrap();
            assert_eq!(serde_json::from_slice::<Spec>(&bytes).unwrap(), spec);
        }
        for (min_gb, max_gb) in [(0, 8), (5, 8), (4, 4), (1, 3), (8, 2), (2, 33)] {
            spec.dynamic_memory = Some(DynamicMemory { min_gb, max_gb });
            assert_eq!(spec.validate().unwrap_err(), "vm_dynamic_memory_invalid");
        }
        let mut invalid = old;
        invalid["dynamic_memory"] = serde_json::json!({"min_gb":2});
        assert!(serde_json::from_value::<Spec>(invalid).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn custom_disk_and_default_folder_round_trip_without_retargeting() {
        use std::fs;
        let tmp = std::env::temp_dir().join(format!("hv-location-{}", uuid::Uuid::new_v4()));
        let index = tmp.join("machines");
        let parent = tmp.join("本地 虚拟机");
        fs::create_dir(&tmp).unwrap();
        fs::create_dir(&index).unwrap();
        fs::create_dir(&parent).unwrap();
        let mut spec = Spec {
            name: "Ubuntu-Example".into(),
            cpus: 2,
            memory_gb: 4,
            dynamic_memory: None,
            disk_gb: 32,
        };
        let old = reserve_at(&index, 1, &spec, None, &[]).unwrap();
        assert_eq!(old, index.join("vm-01"));
        let legacy =
            serde_json::json!({"spec":spec,"vm_id":uuid::Uuid::new_v4().to_string(),"slot":1});
        fs::write(old.join(RECORD), legacy.to_string()).unwrap();
        spec.name = "Ubuntu-Alternate".into();
        spec.dynamic_memory = Some(DynamicMemory {
            min_gb: 2,
            max_gb: 8,
        });
        let custom = reserve_at(&index, 2, &spec, Some(&parent), &[]).unwrap();
        assert_eq!(custom, parent.join(&spec.name));
        assert!(custom.is_dir());
        let rec = MachineRecord {
            spec: spec.clone(),
            slot: 2,
            vm_id: uuid::Uuid::new_v4().to_string(),
            install_parent: Some(parent.clone()),
        };
        let bytes = serde_json::to_vec(&rec).unwrap();
        fs::write(index.join("vm-02").join(RECORD), &bytes).unwrap();
        fs::write(custom.join(RECORD), &bytes).unwrap();
        let mut list = Vec::new();
        read_pool(&index, &mut list).unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].target.root, old);
        assert_eq!(list[1].target.root, custom);
        assert_eq!(list[1].target.registered_at(&index).unwrap().slot, 2);
        assert_eq!(list[1].spec, spec);
        assert_ne!(list[0].network(), list[1].network());
        assert_eq!(
            reserve_at(&index, 3, &spec, Some(&parent), &list).unwrap_err(),
            BAD_LOCATION
        );
        assert_eq!(
            reserve_at(&index, 3, &spec, Some(&parent), &[]).unwrap_err(),
            "vm_location_taken"
        );
        assert!(reserve_at(&index, 3, &spec, Some(&custom), &list).is_err());
        assert!(!index.join("vm-03").exists());
        assert_eq!(fs::read(custom.join(RECORD)).unwrap(), bytes);
        fs::write(custom.join(RECORD), legacy.to_string()).unwrap();
        assert!(list[1].target.registered_at(&index).is_err());
        fs::remove_dir_all(tmp).unwrap();
    }
    #[test]
    fn installation_requires_a_local_unambiguous_path() {
        let spec = Spec {
            name: "Ubuntu-Example".into(),
            cpus: 2,
            memory_gb: 4,
            dynamic_memory: None,
            disk_gb: 32,
        };
        let pool = std::env::temp_dir().join("machines");
        for path in [
            r"relative",
            r"C:\VMs\..\data",
            r"C:\VMs\.\demo",
            r"\\server\share",
            r"\\?\C:\VMs",
            r"C:\VMs:stream",
        ] {
            assert!(
                machine_root(&pool, 1, &spec, Some(Path::new(path))).is_err(),
                "{path}"
            );
        }
        assert!(machine_root(&pool, 1, &spec, Some(&pool)).is_err());
    }
    #[test]
    fn independent_control_channels_and_nonoverlapping_private_networks() {
        let mut addresses = HashSet::new();
        let mut ports = HashSet::new();
        let mut services = HashSet::new();
        for slot in 0..=MAX_SLOT {
            let n = Network::for_slot(slot).unwrap();
            assert_eq!(n.host.octets()[3] % 4, 1);
            assert_eq!(n.guest.octets()[3], n.host.octets()[3] + 1);
            assert!(addresses.insert(n.host) && addresses.insert(n.guest));
            assert!(ports.insert(n.ingress.port()) && ports.insert(n.witness));
            assert!(services.insert(n.channel) && n.channel != 0xb698);
        }
        assert_eq!(
            Network::for_slot(0).unwrap().ingress.to_string(),
            "10.203.254.1:46739"
        );
        assert!(Network::for_slot(64).is_err());
    }
    #[test]
    fn rejects_device_names_and_unbounded_resource_sizes() {
        let mut spec = Spec {
            name: "Ubuntu-Dev".into(),
            cpus: 2,
            memory_gb: 4,
            dynamic_memory: None,
            disk_gb: 32,
        };
        assert!(spec.validate().is_ok());
        for bad in [
            "", "../foo", "NUL", "con", "LPT2", "x*", "x'y", "x;net", "字", "-x",
        ] {
            spec.name = bad.into();
            assert!(spec.validate().is_err());
        }
        spec.name = "Dev".into();
        spec.disk_gb = 3;
        assert!(spec.validate().is_err())
    }
}
