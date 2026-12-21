use super::*;
use crate::controller::hyperv::Target;
use std::collections::HashMap;

const RUN: &str = "0123456789ab";

struct Fake {
    entry: Entry,
    vm: Option<Machine>,
    switch: Option<Uuid>,
    disk_id: Result<Uuid>,
    drives: Vec<PathBuf>,
    parents: HashMap<PathBuf, PathBuf>,
    switch_busy: bool,
    fail: Option<System>,
    removed: Vec<System>,
}

impl Fake {
    fn new() -> Self {
        let vm_id = Uuid::new_v4().to_string();
        let root = std::env::temp_dir().join(format!("delete ' lab {vm_id}"));
        fs::create_dir(&root).unwrap();
        let disk = root.join("lab.vhdx");
        fs::write(&disk, b"private").unwrap();
        let entry = Entry::legacy(Target { root, vm_id });
        let vm = Machine {
            path: "verified-vm".into(),
            config_root: entry.target.root.join(&entry.spec.name),
            generation_two: true,
            off: true,
            has_checkpoint: false,
            nics: 1,
            connected: false,
            drives: vec![disk],
        };
        let host = Self {
            entry,
            vm: Some(vm),
            switch: Some(Uuid::new_v4()),
            disk_id: Ok(Uuid::new_v4()),
            drives: vec![],
            parents: HashMap::new(),
            switch_busy: false,
            fail: None,
            removed: vec![],
        };
        host.write_record("created.resources.json", None);
        host
    }

    fn write_record(&self, file: &str, run: Option<&str>) {
        // Match both the old PowerShell receipt and the provisioner's JSON.
        let mut data = serde_json::json!({
            "vmId": self.entry.target.vm_id, "diskId": self.disk_id.unwrap().to_string(),
            "switchId": self.switch.unwrap().to_string(),
        });
        if let Some(id) = run {
            data["run"] = id.into();
        }
        fs::write(self.entry.target.root.join(file), data.to_string()).unwrap();
    }

    fn request(&mut self) -> Result<()> {
        remove(self, &self.entry.clone(), Some(RUN), || Ok(()))
    }

    fn rejected(&mut self, error: Error) {
        assert_eq!(self.request(), Err(error));
        assert!(!self.entry.target.root.join(desktop::DELETING).exists());
        assert!(self.removed.is_empty());
    }
}

impl Drop for Fake {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.entry.target.root).unwrap();
    }
}

impl HyperV for Fake {
    fn inventory(&self, _: &Entry) -> Result<Inventory> {
        Ok(Inventory {
            target: self.vm.clone(),
            other_drives: self.drives.clone(),
        })
    }

    fn vm_present(&self, _: &Entry) -> Result<bool> {
        Ok(self.vm.is_some())
    }

    fn private_switch(&self, _: &Entry, id: Uuid) -> Result<Option<String>> {
        if self.switch_busy {
            return Err(InUse);
        }
        if self.switch.is_some_and(|actual| actual != id) {
            return Err(Identity);
        }
        Ok(self.switch.map(|_| "verified-switch".into()))
    }

    fn disk_id(&self, _: &Path) -> Result<Uuid> {
        self.disk_id
    }

    fn parent(&self, path: &Path) -> Result<Option<PathBuf>> {
        Ok(self.parents.get(path).cloned())
    }

    fn destroy(&mut self, system: System, path: &str) -> Result<()> {
        verify_receipt(&self.entry, Some(RUN))?;
        if self.fail == Some(system) {
            return Err(if system == System::Vm {
                RemoveVm
            } else {
                RemoveSwitch
            });
        }
        match system {
            System::Vm => {
                assert_eq!(path, "verified-vm");
                assert!(self.vm.take().is_some());
            }
            System::Switch => {
                assert_eq!(path, "verified-switch");
                assert!(self.vm.is_none() && self.switch.take().is_some());
            }
        }
        self.removed.push(system);
        Ok(())
    }
}

#[test]
fn never_remove_running_connected_checkpointed_or_mismatched_vms() {
    let mut f = Fake::new();
    let vm = f.vm.take().unwrap();
    f.rejected(Identity);
    for (bad, error) in [
        (
            Machine {
                off: false,
                ..vm.clone()
            },
            InUse,
        ),
        (
            Machine {
                connected: true,
                ..vm.clone()
            },
            InUse,
        ),
        (
            Machine {
                has_checkpoint: true,
                ..vm.clone()
            },
            InUse,
        ),
        (
            Machine {
                generation_two: false,
                ..vm.clone()
            },
            Identity,
        ),
        (
            Machine {
                nics: 2,
                ..vm.clone()
            },
            Identity,
        ),
        (
            Machine {
                drives: vec!["other.vhdx".into()],
                ..vm.clone()
            },
            Identity,
        ),
        (
            Machine {
                config_root: "elsewhere".into(),
                ..vm
            },
            Identity,
        ),
    ] {
        f.vm = Some(bad);
        f.rejected(error);
    }
}

#[test]
fn disk_and_switch_must_be_proven_and_exclusive() {
    let mut f = Fake::new();
    f.switch_busy = true;
    f.rejected(InUse);
    f.switch_busy = false;
    let switch = f.switch.take();
    f.rejected(Identity);
    f.switch = Some(Uuid::new_v4());
    f.rejected(Identity);
    f.switch = switch;
    let original = f.disk_id;
    f.disk_id = Err(InUse);
    f.rejected(InUse);
    f.disk_id = Err(Disk);
    f.rejected(Disk);
    f.disk_id = Ok(Uuid::new_v4());
    f.rejected(Identity);
    f.disk_id = original;
    let disk = f.entry.target.root.join("lab.vhdx");
    f.drives = vec![disk.clone()];
    f.rejected(InUse);
    f.drives = vec!["child.avhdx".into()];
    f.parents
        .insert("child.avhdx".into(), "middle.avhdx".into());
    f.parents.insert("middle.avhdx".into(), disk);
    f.rejected(InUse);
    f.parents
        .insert("middle.avhdx".into(), "child.avhdx".into());
    f.rejected(InUse);
}

#[test]
fn legacy_creation_must_pin_one_switch_in_the_same_log() {
    for message in ["new VM {}", "VM {} created"] {
        let mut f = Fake::new();
        let root = f.entry.target.root.clone();
        fs::remove_file(root.join("created.resources.json")).unwrap();
        f.rejected(Identity);
        let vm = message.replace("{}", &f.entry.target.vm_id);
        let log = format!(
            "time {vm}\r\ntime new internal switch {}\r\n",
            f.switch.unwrap()
        );
        let first = root.join("aaaaaaaabbbb.admin.log");
        fs::write(&first, &log).unwrap();
        fs::write(root.join("ccccccccdddd.admin.log"), log).unwrap();
        f.rejected(Identity);
        fs::remove_file(first).unwrap();
        f.request().unwrap();
        assert_eq!(f.removed, [System::Vm, System::Switch]);
        assert!(root.join("lab.vhdx").is_file());
    }
}

#[test]
fn previous_receipt_still_checks_session_power_and_disk_on_retry() {
    let mut f = Fake::new();
    let root = f.entry.target.root.clone();
    fs::remove_file(root.join("created.resources.json")).unwrap();
    f.write_record(desktop::DELETING, Some("abcdef123456"));
    assert_eq!(f.request(), Err(Identity));
    f.write_record(desktop::DELETING, Some(RUN));
    f.vm.as_mut().unwrap().off = false;
    assert_eq!(f.request(), Err(InUse));
    f.vm.as_mut().unwrap().off = true;
    f.fail = Some(System::Switch);
    assert_eq!(f.request(), Err(RemoveSwitch));
    assert_eq!(f.removed, [System::Vm]);
    f.fail = None;
    let original = f.disk_id;
    f.disk_id = Ok(Uuid::new_v4());
    assert_eq!(f.request(), Err(Identity));
    f.disk_id = original;
    f.request().unwrap();
    assert_eq!(f.removed, [System::Vm, System::Switch]);
    fs::remove_file(root.join("lab.vhdx")).unwrap();
    f.request().unwrap();
    assert_eq!(f.removed, [System::Vm, System::Switch]);
}

#[test]
fn interrupted_vm_delete_keeps_receipt_and_requires_live_owner() {
    let mut f = Fake::new();
    let entry = f.entry.clone();
    assert_eq!(
        remove(&mut f, &entry, Some(RUN), || Err(Incomplete)),
        Err(Incomplete)
    );
    assert!(!entry.target.root.join(desktop::DELETING).exists());
    f.fail = Some(System::Vm);
    assert_eq!(f.request(), Err(RemoveVm));
    verify_receipt(&entry, Some(RUN)).unwrap();
    assert!(f.removed.is_empty());
    f.fail = None;
    f.request().unwrap();
    assert_eq!(f.removed, [System::Vm, System::Switch]);
}
