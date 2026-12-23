//! The controller keeps both the VM and allocation locks through host removal
//! and local cleanup. Neither a caller-supplied folder nor a name is authority
//! to recursively erase a machine.
use super::{REG, Registration, STATE, Target, create, desktop, event, json, save, state};
use desktop::catalog::{self, Entry};
use std::{
    fs::{self, File},
    io::{self, ErrorKind},
    path::Path,
};

// Only used to clean artifacts of previously installed machines.
fn legacy_kit(root: &Path) -> std::path::PathBuf {
    root.join("kit/scripts/hyperv-lab")
}

const IDENTITY: &str = "vm_delete_identity";
const INCOMPLETE: &str = "vm_delete_incomplete";

fn check_path(path: &Path) -> Result<(), String> {
    for part in path.ancestors() {
        match fs::symlink_metadata(part) {
            Ok(meta) if crate::environment::is_reparse(&meta) => return Err(IDENTITY.into()),
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(_) => return Err(IDENTITY.into()),
        }
    }
    Ok(())
}

pub(super) fn check_registration(
    entry: &Entry,
    reg: &Registration,
    run: Option<&str>,
) -> Result<(), String> {
    let target = &entry.target;
    let root = &target.root;
    if target.vm_id != reg.vm_id || !uuid::Uuid::parse_str(&reg.vm_id).is_ok_and(|id| !id.is_nil())
    {
        return Err(IDENTITY.into());
    }
    for name in [REG, STATE, "hyperv.lock", desktop::DELETING, "lab.vhdx"] {
        check_path(&root.join(name))?;
    }
    let journal = state(root)?;
    if journal["phase"] != "idle"
        || journal["vm_id"] != target.vm_id
        || journal.get("run").is_some_and(|value| !value.is_string())
        || journal["run"].as_str() != run
        || run.is_some_and(|id| !desktop::run_id(id))
    {
        return Err("vm_session_changed".into());
    }
    match &reg.machine {
        Some(rec)
            if rec.target()? == *target && rec.spec == entry.spec && rec.slot == entry.slot =>
        {
            check_path(&root.join(catalog::RECORD))?;
            if rec.install_parent.is_some() {
                check_path(
                    &catalog::pool()?
                        .join(catalog::folder(entry.slot))
                        .join(catalog::RECORD),
                )?;
                if target.registered()?.slot != entry.slot {
                    return Err(IDENTITY.into());
                }
            }
            check_path(&root.join("created.id"))?;
            check_path(&root.join("created.resources.json"))?;
            if fs::read_to_string(root.join("created.id"))
                .map_err(|_| IDENTITY)?
                .trim()
                != reg.vm_id
            {
                return Err(IDENTITY.into());
            }
            check_path(&legacy_kit(root))?;
            check_path(&root.join("kit/src/guest"))?;
        }
        None if entry.slot == 0 => check_path(&desktop::directory()?.join(desktop::POINTER))?,
        _ => return Err(IDENTITY.into()),
    }
    check_path(&target.terminal_dir()?)?;
    check_path(&root.join("dns").join(&target.vm_id))?;
    check_path(&root.join(&entry.spec.name).join("Virtual Machines"))?;
    Ok(())
}

#[cfg(windows)]
pub(super) mod disk;
#[cfg(windows)]
pub(super) mod elevation;
#[cfg(windows)]
mod host;
#[cfg(windows)]
mod provider;

#[cfg(windows)]
pub(super) use elevation::elevated;
#[cfg(windows)]
pub(super) fn switch_id(entry: &Entry) -> Result<uuid::Uuid, String> {
    host::switch_id(entry).map_err(|_| IDENTITY.into())
}
#[cfg(windows)]
pub(super) fn verify_disk(root: &Path) -> Result<uuid::Uuid, String> {
    disk::private_id(&root.join("lab.vhdx")).map_err(|_| IDENTITY.into())
}
#[cfg(windows)]
pub(super) fn offline_disk(entry: &Entry) -> Result<uuid::Uuid, String> {
    let provider = provider::Provider::connect().map_err(|_| IDENTITY)?;
    host::offline(&provider, entry).map_err(|_| "vm_hardware_unsafe".into())
}
#[cfg(windows)]
use elevation::unregister;

#[cfg(windows)]
pub(super) fn rollback_disk(
    root: &Path,
    spec: &catalog::Spec,
    slot: u8,
    vm: Option<uuid::Uuid>,
    disk: uuid::Uuid,
) -> Result<(), String> {
    use host::HyperV;
    let path = root.join("lab.vhdx");
    check_path(&path)?;
    let entry = Entry {
        target: Target {
            root: root.to_owned(),
            vm_id: vm.unwrap_or_else(uuid::Uuid::new_v4).to_string(),
        },
        spec: spec.clone(),
        slot,
    };
    let h = provider::Provider::connect().map_err(|_| IDENTITY)?;
    let inventory = h.inventory(&entry).map_err(|_| IDENTITY)?;
    if inventory.target.is_some() {
        return Err(IDENTITY.into());
    }
    host::exclusive(&h, &path, inventory.other_drives).map_err(|_| IDENTITY)?;
    if verify_disk(root)? != disk {
        return Err(IDENTITY.into());
    }
    fs::remove_file(path).map_err(|_| INCOMPLETE.into())
}

#[cfg(not(windows))]
fn unregister(_: &Entry, _: Option<&str>) -> Result<(), String> {
    Err("windows_required".into())
}

fn remove_file(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

fn remove_empty(path: &Path) -> io::Result<()> {
    match fs::remove_dir(path) {
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::DirectoryNotEmpty) => Ok(()),
        result => result,
    }
}

fn remove_files(dir: &Path, files: &[&str]) -> io::Result<()> {
    for name in files {
        remove_file(&dir.join(name))?;
    }
    remove_empty(dir)
}

fn session_file(name: &str) -> bool {
    let Some((id, suffix)) = name.split_once('.') else {
        return false;
    };
    desktop::run_id(id)
        && matches!(
            suffix,
            "admin.log"
                | "gpu"
                | "udp.json"
                | "probes.json"
                | "id"
                | "id.tmp"
                | "paired"
                | "connected"
                | "isolated"
                | "calibrated"
                | "locked"
                | "done"
                | "abort"
                | "finished"
                | "failed"
                | "stop"
                | "probe"
                | "network-request"
                | "network-reply"
                | "network-lock"
                | "ubuntu-request"
                | "tests.log"
                | "before.json"
                | "after.json"
        )
}

fn clean_private(entry: &Entry, terminal: &Path) -> io::Result<()> {
    let root = &entry.target.root;
    // The original lab directory can also contain unrelated builds, shortcuts
    // and backups. Remove only the controller's private artifacts.
    for name in [
        "lab.vhdx",
        "pairing.key",
        "managed.iso",
        "hyperv.sqlite",
        "hyperv.sqlite-wal",
        "hyperv.sqlite-shm",
        "hyperv.sqlite-journal",
        "hardware.pending.json",
        "hardware.applied.json",
        "grow.pending.json",
        "gpu-p.json",
        "gpu-ready.json",
        "gpu-boot.iso",
        "gpu-restore.json",
        desktop::LAST_ZONE,
        desktop::UBUNTU_SETUP,
    ] {
        remove_file(&root.join(name))?;
    }
    remove_files(
        terminal,
        &[
            "id_ed25519",
            "id_ed25519.pub",
            "known_hosts",
            "ssh_config",
            "login_proxy.py",
        ],
    )?;
    let dns = root.join("dns").join(&entry.target.vm_id);
    remove_files(
        &dns,
        &["dns-alias.highwater", "dns-alias.map", "dns-alias.pending"],
    )?;
    remove_empty(&root.join("dns"))?;
    if entry.slot == 0 {
        remove_file(&root.join("seed.iso"))?;
    } else {
        for name in [
            "created.resources.json",
            "install.iso",
            "answers.iso",
            "install-serial.log",
            "install.ps1",
            "media.py",
            "setup.py",
        ] {
            remove_file(&root.join(name))?;
        }
        remove_files(
            &legacy_kit(root),
            &[
                "lab.ps1",
                "wire.py",
                "managed_bridge.py",
                "guest.py",
                "login_guest.py",
                "managed_guest.py",
                "managed_probe.py",
                "prepare.py",
            ],
        )?;
        remove_files(
            &root.join("kit/src/guest"),
            &["kernel.py", "https_probe.py", "dns_probe.py"],
        )?;
        for dir in ["kit/scripts", "kit/src", "kit"] {
            remove_empty(&root.join(dir))?;
        }
    }
    for item in fs::read_dir(root)? {
        let item = item?;
        if item.file_name().to_str().is_some_and(session_file) {
            remove_file(&item.path())?;
        }
    }
    let config = root.join(&entry.spec.name);
    let machines = config.join("Virtual Machines");
    remove_empty(&machines.join(&entry.target.vm_id))?;
    remove_empty(&machines)?;
    remove_empty(&config)
}

pub(super) fn execute(
    target: Target,
    reg: &Registration,
    run: Option<&str>,
    lock: File,
) -> Result<(), String> {
    let pool = catalog::pool()?;
    check_path(&pool)?;
    let _allocation = create::lock_pool(&pool)?;
    // Also refuse duplicate VM IDs, including a conflicting legacy pointer.
    let entry = catalog::catalog()?
        .into_iter()
        .find(|e| e.target == target)
        .ok_or(IDENTITY)?;
    check_registration(&entry, reg, run)?;
    unregister(&entry, run)?;
    // Re-read the binding after UAC, before touching any per-user files.
    check_registration(&target.registered()?, reg, run)?;
    let root = &target.root;
    let record = if entry.slot == 0 {
        if create::installed_policy()?.is_none() {
            save(&pool, create::POLICY, &reg.profile)?;
        }
        desktop::directory()?.join(desktop::POINTER)
    } else {
        pool.join(catalog::folder(entry.slot)).join(catalog::RECORD)
    };
    #[cfg(windows)]
    {
        // The elevated process has exited. Verify the disk against its
        // receipt once more in the account which will actually unlink it.
        let expected = host::verify_receipt(&entry, run).map_err(|_| INCOMPLETE)?;
        let path = root.join("lab.vhdx");
        if path.try_exists().map_err(|_| INCOMPLETE)?
            && disk::private_id(&path).map_err(|_| INCOMPLETE)? != expected
        {
            return Err(IDENTITY.into());
        }
    }
    clean_private(&entry, &target.terminal_dir()?).map_err(|_| INCOMPLETE)?;
    // Keep the catalog, journal and deletion receipt available for retry
    // until the private disk, keys, settings and logs have all gone.
    target.registered()?;
    fs::remove_file(&record).map_err(|_| INCOMPLETE)?;
    // Once unpublished, the desktop cannot retry by VM ID. Report any
    // leftover bookkeeping files separately instead of keeping a dead row.
    let mut metadata_left = entry.slot != 0 && remove_file(&root.join("created.id")).is_err();
    if entry.slot != 0 && record != root.join(catalog::RECORD) {
        metadata_left |= remove_file(&root.join(catalog::RECORD)).is_err();
        metadata_left |= remove_empty(&pool.join(catalog::folder(entry.slot))).is_err();
    }
    for name in [REG, STATE, desktop::DELETING] {
        metadata_left |= remove_file(&root.join(name)).is_err();
    }
    drop(lock);
    metadata_left |= remove_file(&root.join("hyperv.lock")).is_err();
    if entry.slot != 0 {
        metadata_left |= remove_empty(root).is_err();
    }
    event(
        "deleted",
        json!({"vm_id":target.vm_id,"metadata_left":metadata_left}),
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    #[test]
    fn delete_refuses_implicit_or_stale_session_and_missing_identity() {
        let id = Uuid::new_v4().to_string();
        let root = std::env::temp_dir().join(format!("delete-guard-{id}"));
        fs::create_dir(&root).unwrap();
        let entry = Entry::legacy(Target {
            root: root.clone(),
            vm_id: id.clone(),
        });
        let reg = Registration {
            machine: None,
            vm_id: id.clone(),
            profile: root.join("desktop.sqlite"),
            proxy_ready: false,
            database: false,
            protocol: Default::default(),
        };
        let run = "0123456789ab";
        for (phase, expected) in [
            ("idle", None),
            ("idle", Some("fedcba987654")),
            ("active", Some(run)),
            ("local", Some(run)),
            ("stopping", Some(run)),
            ("recovery_required", Some(run)),
        ] {
            save(
                &root,
                STATE,
                json!({"vm_id": id, "phase": phase, "run": run}),
            )
            .unwrap();
            assert_eq!(
                check_registration(&entry, &reg, expected).unwrap_err(),
                "vm_session_changed"
            );
        }
        save(&root, STATE, json!({"phase":"idle", "run":run})).unwrap();
        assert!(check_registration(&entry, &reg, Some(run)).is_err());
        assert!(!root.join(desktop::DELETING).exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn private_cleanup_is_repeatable_and_keeps_shared_files_and_retry_state() {
        for slot in [0, 1] {
            let id = Uuid::new_v4().to_string();
            let base = std::env::temp_dir().join(format!("delete-files-{id}"));
            let root = base.join("machine");
            let terminal = base.join(&id);
            let mut entry = Entry::legacy(Target {
                root: root.clone(),
                vm_id: id.clone(),
            });
            entry.slot = slot;
            let dns = root.join("dns").join(&id);
            for dir in [&terminal, &dns, &legacy_kit(&root), &root.join("dns/other")] {
                fs::create_dir_all(dir).unwrap();
            }
            for path in [
                root.join("lab.vhdx"),
                root.join("pairing.key"),
                root.join("hyperv.sqlite"),
                root.join("0123456789ab.admin.log"),
                root.join("0123456789ab.probes.json"),
                root.join("0123456789ab.finished"),
                terminal.join("id_ed25519"),
                dns.join("dns-alias.map"),
                legacy_kit(&root).join("lab.ps1"),
            ] {
                fs::write(path, "private").unwrap();
            }
            let keep = [
                root.join(REG),
                root.join(STATE),
                root.join(desktop::DELETING),
                root.join(catalog::RECORD),
                root.join("hyperv.lock"),
                root.join("desktop.sqlite"),
                root.join("0123456789ab.notes"),
                root.join("user.probes.json"),
                root.join("source.iso"),
                root.join("dns/other/dns-alias.map"),
                base.join("sibling.vhdx"),
            ];
            for path in &keep {
                fs::write(path, "untouched").unwrap();
            }
            for _ in 0..2 {
                clean_private(&entry, &terminal).unwrap();
                assert!(!root.join("lab.vhdx").exists());
                assert!(!root.join("hyperv.sqlite").exists());
                assert!(!root.join("pairing.key").exists());
                assert!(!root.join("0123456789ab.admin.log").exists());
                assert!(!root.join("0123456789ab.probes.json").exists());
                assert!(!terminal.exists());
                assert!(!dns.exists());
                assert_eq!(legacy_kit(&root).join("lab.ps1").exists(), slot == 0);
                for path in &keep {
                    assert_eq!(fs::read_to_string(path).unwrap(), "untouched");
                }
            }
            fs::remove_dir_all(base).unwrap();
        }
    }
}
