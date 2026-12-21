//! Host removal is ordered so every interruption leaves enough identity
//! information to retry. User files stay with the original lock owner.
use super::{Entry, check_path, desktop};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    fs::{self, File},
    io::{ErrorKind, Write},
    path::{Path, PathBuf},
};
use uuid::Uuid;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(in super::super) enum Error {
    InUse = 31,
    Identity,
    Incomplete,
    Provider,
    Disk,
    RemoveVm,
    RemoveSwitch,
    Timeout,
}

use Error::*;
pub(super) type Result<T> = std::result::Result<T, Error>;

pub(super) fn guid(value: &str) -> Result<Uuid> {
    Uuid::parse_str(value)
        .ok()
        .filter(|id| !id.is_nil())
        .ok_or(Identity)
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Receipt {
    vm_id: String,
    switch_id: String,
    disk_id: String,
    run: Option<String>,
}

fn read(path: &Path) -> Result<Option<Receipt>> {
    check_path(path).map_err(|_| Identity)?;
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|_| Identity),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(_) => Err(Identity),
    }
}

fn receipt(entry: &Entry, run: Option<&str>) -> Result<Option<Receipt>> {
    let item = read(&entry.target.root.join(desktop::DELETING))?;
    if let Some(r) = &item {
        if r.vm_id != entry.target.vm_id || r.run.as_deref() != run {
            return Err(Identity);
        }
        guid(&r.disk_id)?;
        guid(&r.switch_id)?;
    }
    Ok(item)
}

pub(super) fn verify_receipt(entry: &Entry, run: Option<&str>) -> Result<Uuid> {
    guid(&receipt(entry, run)?.ok_or(Incomplete)?.disk_id)
}

// Earlier provisioners only recorded the switch ID in the creation log.
// Never infer it from the display name or from a later takeover session.
pub(super) fn switch_id(entry: &Entry) -> Result<Uuid> {
    if let Some(r) = read(&entry.target.root.join("created.resources.json"))? {
        if r.vm_id != entry.target.vm_id {
            return Err(Identity);
        }
        return guid(&r.switch_id);
    }
    legacy_switch(entry)
}
fn legacy_switch(entry: &Entry) -> Result<Uuid> {
    let id = &entry.target.vm_id;
    let new = format!(" new VM {id}");
    let created = format!(" VM {id} created");
    let mut found = None;
    for item in fs::read_dir(&entry.target.root).map_err(|_| Identity)? {
        let item = item.map_err(|_| Identity)?;
        if !item
            .file_name()
            .to_str()
            .is_some_and(|s| s.strip_suffix(".admin.log").is_some_and(desktop::run_id))
        {
            continue;
        }
        let meta = fs::symlink_metadata(item.path()).map_err(|_| Identity)?;
        if !meta.is_file() || crate::environment::is_reparse(&meta) {
            continue;
        }
        let text = fs::read_to_string(item.path()).map_err(|_| Identity)?;
        if text
            .lines()
            .any(|s| s.ends_with(&new) || s.ends_with(&created))
        {
            for value in text
                .lines()
                .filter_map(|s| s.rsplit_once(" new internal switch "))
            {
                if found.replace(guid(value.1)?).is_some() {
                    return Err(Identity);
                }
            }
        }
    }
    found.ok_or(Identity)
}

#[derive(Clone)]
pub(super) struct Machine {
    pub path: String,
    pub off: bool,
    pub has_checkpoint: bool,
    pub generation_two: bool,
    pub config_root: PathBuf,
    pub drives: Vec<PathBuf>,
    pub nics: usize,
    pub connected: bool,
}

pub(super) struct Inventory {
    pub target: Option<Machine>,
    // Includes drives from powered-off siblings and their checkpoints.
    pub other_drives: Vec<PathBuf>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum System {
    Vm,
    Switch,
}

pub(super) trait HyperV {
    fn inventory(&self, entry: &Entry) -> Result<Inventory>;
    fn vm_present(&self, entry: &Entry) -> Result<bool>;
    fn private_switch(&self, entry: &Entry, id: Uuid) -> Result<Option<String>>;
    fn disk_id(&self, path: &Path) -> Result<Uuid>;
    fn parent(&self, path: &Path) -> Result<Option<PathBuf>>;
    fn destroy(&mut self, system: System, path: &str) -> Result<()>;
}

pub(super) fn exclusive(host: &impl HyperV, disk: &Path, drives: Vec<PathBuf>) -> Result<()> {
    // Resolve junctions and alternate spellings used in sibling VMs. The
    // target itself may already be gone on a cleanup-only retry.
    let key = |p: &Path| -> Result<PathBuf> {
        let path = match fs::canonicalize(p) {
            Ok(path) => path,
            Err(e) if e.kind() == ErrorKind::NotFound => p.to_owned(),
            Err(_) => return Err(Disk),
        };
        Ok(PathBuf::from(path.to_string_lossy().to_lowercase()))
    };
    let disk = key(disk)?;
    let mut checked = HashSet::new();
    for drive in drives {
        let mut chain = HashSet::new();
        let mut next = Some(drive);
        while let Some(path) = next {
            let path_key = key(&path)?;
            if path_key == disk || !chain.insert(path_key.clone()) {
                return Err(InUse);
            }
            if checked.contains(&path_key) {
                break;
            }
            next = host.parent(&path)?;
        }
        checked.extend(chain);
    }
    Ok(())
}

fn confirm_disk(
    host: &impl HyperV,
    path: &Path,
    required: bool,
    prior: Option<Uuid>,
) -> Result<Uuid> {
    check_path(path).map_err(|_| Identity)?;
    if !path.try_exists().map_err(|_| Disk)? {
        return if required {
            Err(Identity)
        } else {
            prior.ok_or(Identity)
        };
    }
    let actual = host.disk_id(path)?;
    if actual.is_nil() || prior.is_some_and(|id| id != actual) {
        return Err(Identity);
    }
    Ok(actual)
}

fn same_path(actual: &Path, expected: &Path) -> bool {
    actual == expected
        || fs::canonicalize(actual).is_ok_and(|a| fs::canonicalize(expected).is_ok_and(|b| a == b))
}

/// Maintenance requires a complete, unshared, offline machine. Unlike a
/// deletion retry it can never proceed with a missing VM or missing disk.
#[cfg(windows)]
pub(super) fn offline(host: &impl HyperV, entry: &Entry) -> Result<Uuid> {
    let root = &entry.target.root;
    let disk = root.join("lab.vhdx");
    let inv = host.inventory(entry)?;
    let vm = inv.target.ok_or(Identity)?;
    if !vm.off || vm.connected || vm.has_checkpoint {
        return Err(InUse);
    }
    if !vm.generation_two
        || vm.nics != 1
        || !same_path(&vm.config_root, &root.join(&entry.spec.name))
        || !matches!(vm.drives.as_slice(), [drive] if same_path(drive, &disk))
    {
        return Err(Identity);
    }
    let saved = read(&root.join("created.resources.json"))?;
    if saved
        .as_ref()
        .is_some_and(|s| s.vm_id != entry.target.vm_id)
    {
        return Err(Identity);
    }
    let id = confirm_disk(
        host,
        &disk,
        true,
        saved.map(|s| guid(&s.disk_id)).transpose()?,
    )?;
    exclusive(host, &disk, inv.other_drives)?;
    Ok(id)
}

pub(super) fn remove(
    host: &mut impl HyperV,
    entry: &Entry,
    run: Option<&str>,
    guard: impl Fn() -> Result<()>,
) -> Result<()> {
    let root = &entry.target.root;
    let disk = root.join("lab.vhdx");
    let pending = receipt(entry, run)?;
    let created = read(&root.join("created.resources.json"))?;
    if let Some(r) = &created
        && (r.vm_id != entry.target.vm_id
            || pending
                .as_ref()
                .is_some_and(|p| p.switch_id != r.switch_id || p.disk_id != r.disk_id))
    {
        return Err(Identity);
    }
    let (switch, recorded_disk) = match pending.as_ref().or(created.as_ref()) {
        Some(r) => (guid(&r.switch_id)?, Some(guid(&r.disk_id)?)),
        None => (legacy_switch(entry)?, None),
    };
    let inventory = host.inventory(entry)?;
    if let Some(vm) = &inventory.target {
        if !vm.off || vm.connected || vm.has_checkpoint {
            return Err(InUse);
        }
        if !vm.generation_two
            || vm.nics != 1
            || !same_path(&vm.config_root, &root.join(&entry.spec.name))
            || !matches!(vm.drives.as_slice(), [drive] if same_path(drive, &disk))
        {
            return Err(Identity);
        }
    } else if pending.is_none() {
        return Err(Identity);
    }
    let disk_id = confirm_disk(host, &disk, inventory.target.is_some(), recorded_disk)?;
    exclusive(host, &disk, inventory.other_drives)?;
    let network = host.private_switch(entry, switch)?;
    if network.is_none() && pending.is_none() {
        return Err(Identity);
    }
    guard()?;
    if pending.is_none() {
        // Publish before the first irreversible operation, never replacing
        // an existing record. The previous JSON format is also accepted.
        let bytes = serde_json::to_vec(&Receipt {
            vm_id: entry.target.vm_id.clone(),
            run: run.map(str::to_owned),
            disk_id: disk_id.to_string(),
            switch_id: switch.to_string(),
        })
        .map_err(|_| Incomplete)?;
        let mut file = File::create_new(root.join(desktop::DELETING)).map_err(|_| Incomplete)?;
        file.write_all(&bytes)
            .and_then(|()| file.sync_all())
            .map_err(|_| Incomplete)?;
    }
    if let Some(vm) = inventory.target {
        guard()?;
        host.destroy(System::Vm, &vm.path)?;
    }
    guard()?;
    if host.vm_present(entry)? {
        return Err(Incomplete);
    }
    if network.is_some()
        && let Some(path) = host.private_switch(entry, switch)?
    {
        guard()?;
        host.destroy(System::Switch, &path)?;
    }
    if host.private_switch(entry, switch)?.is_some() {
        return Err(Incomplete);
    }
    let remaining = host.inventory(entry)?;
    if remaining.target.is_some() {
        return Err(Incomplete);
    }
    exclusive(host, &disk, remaining.other_drives)?;
    confirm_disk(host, &disk, false, Some(disk_id))?;
    guard()
}

#[cfg(test)]
mod tests;
