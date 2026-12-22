//! Cold backups and independent copies of enrolled machines. Imported data
//! never selects a live machine or a destination path.
use super::{
    Action, Link, MachineRecord, REG, Registration, STATE, Target, create,
    delete::disk,
    desktop::catalog::{self, Entry, Spec},
    event, json, login, media,
    native::argument,
    save,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{Read, Write},
    os::windows::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    process::Stdio,
    time::{Duration, Instant},
};
use uuid::Uuid;
use wsl_proxyctl::hyperv_desktop::settings::Profile;

const BAD: &str = "vm_backup_invalid";
const IO: &str = "vm_copy_io";
const BOOT: &str = "vm_copy_boot";
const IMAGE: &str = "lab.vhdx";
const KEY: &str = "pairing.key";
const DB: &str = "hyperv.sqlite";
const MANIFEST: &str = "backup.json";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Destination {
    name: String,
    #[serde(default)]
    install_parent: Option<PathBuf>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Restore {
    backup: PathBuf,
    destination: Destination,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Backup {
    directory: PathBuf,
}
pub(super) enum Task {
    Backup(PathBuf),
    Clone(Destination),
}
pub(super) fn parse(action: Action) -> Result<Task, String> {
    match action {
        Action::Backup => Ok(Task::Backup(login::input::<Backup>()?.directory)),
        Action::Clone => Ok(Task::Clone(login::input()?)),
        _ => Err(BAD.into()),
    }
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    format: u8,
    spec: Spec,
    slot: u8,
    vm_id: String,
    bytes: u64,
    disk_sha256: String,
    key_sha256: String,
    profile_sha256: String,
}

fn valid_file(path: &Path) -> Result<(), String> {
    catalog::check_location(path)?;
    if !path.is_file() {
        return Err(BAD.into());
    }
    Ok(())
}

fn hash(path: &Path) -> Result<String, String> {
    valid_file(path)?;
    wsl_proxyctl::update::file_sha256(path).map_err(|_| BAD.into())
}

fn within(candidate: &Path, directory: &Path) -> Result<bool, String> {
    let normalize = |p: &Path| {
        fs::canonicalize(p)
            .map(|s| PathBuf::from(s.to_string_lossy().to_lowercase()))
            .map_err(|_| IO)
    };
    Ok(normalize(candidate)?.starts_with(normalize(directory)?))
}

fn write_new(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let mut f = File::create_new(path).map_err(|_| IO)?;
    f.write_all(bytes)
        .and_then(|_| f.sync_all())
        .map_err(|_| IO.into())
}

fn copy_disk(from: &Path, to: &Path, expected: Option<&str>) -> Result<(u64, String), String> {
    valid_file(from)?;
    let mut src = File::options()
        .read(true)
        .share_mode(1)
        .open(from)
        .map_err(|_| "vm_disk_in_use")?;
    let mut dst = File::create_new(to).map_err(|_| IO)?;
    let result = (|| {
        let length = src.metadata().map_err(|_| IO)?.len();
        let mut buf = vec![0u8; 4 * 1024 * 1024];
        let mut digest = Sha256::new();
        let mut copied = 0;
        let mut last = Instant::now();
        event("copying", json!({"bytes":length,"copied":0}));
        loop {
            let n = src.read(&mut buf).map_err(|_| IO)?;
            if n == 0 {
                break;
            }
            dst.write_all(&buf[..n]).map_err(|_| IO)?;
            digest.update(&buf[..n]);
            copied += n as u64;
            if last.elapsed() >= Duration::from_secs(1) {
                event("copying", json!({"bytes":length,"copied":copied}));
                last = Instant::now();
            }
        }
        dst.sync_all().map_err(|_| IO)?;
        drop(dst);
        let digest = hex::encode(digest.finalize());
        if copied != length || expected.is_some_and(|s| s != digest) {
            return Err(BAD.into());
        }
        event("checking_copy", json!({"bytes":length}));
        if hash(to)? != digest {
            return Err(BAD.into());
        }
        Ok((length, digest))
    })();
    if result.is_err() {
        let _ = fs::remove_file(to);
    }
    result
}

pub(super) fn from_machine(entry: Entry, task: Task) -> Result<(), String> {
    let root = &entry.target.root;
    let profile = entry.target.profile()?.ok_or("vm_settings_required")?;
    let key: [u8; 32] = fs::read(root.join(KEY))
        .map_err(|_| BAD)?
        .try_into()
        .map_err(|_| BAD)?;
    match task {
        Task::Clone(dest) => duplicate(entry.spec, entry.slot, root, profile, key, None, dest),
        Task::Backup(dir) => {
            catalog::check_location(&dir)?;
            if !dir.is_dir() || !dir.is_absolute() || dir.to_string_lossy().contains('"') {
                return Err("vm_backup_location".into());
            }
            let inside = |p: &Path| within(&dir, p);
            if inside(&super::desktop::directory()?)?
                || inside(&wsl_proxyctl::paths::data_dir()?)?
                || catalog::catalog()?
                    .iter()
                    .any(|e| inside(&e.target.root).unwrap_or(true))
            {
                return Err("vm_backup_location".into());
            }
            use super::desktop::resources::{GIB, volume};
            if volume(&dir).ok_or("vm_resource_unavailable")?.0
                < fs::metadata(root.join(IMAGE))
                    .map_err(|_| IO)?
                    .len()
                    .saturating_add(GIB)
            {
                return Err("vm_disk_low".into());
            }
            let id = Uuid::new_v4().simple().to_string();
            let folder = dir.join(format!("{}-{}", entry.spec.name, &id[..12]));
            let tmp = dir.join(format!(".wpl-backup-{id}"));
            wsl_proxyctl::installer::create_machine_directory(&tmp).map_err(|_| IO)?;
            let result = (|| -> Result<(), String> {
                let (bytes, disk_sha256) = copy_disk(&root.join(IMAGE), &tmp.join(IMAGE), None)?;
                write_new(&tmp.join(KEY), &key)?;
                let mut saved = profile;
                saved.revision = 1;
                let archived = Target {
                    root: tmp.clone(),
                    vm_id: entry.target.vm_id.clone(),
                };
                archived.save_profile(&saved, 0)?;
                let manifest = Manifest {
                    format: 1,
                    spec: entry.spec,
                    slot: entry.slot,
                    vm_id: entry.target.vm_id,
                    bytes,
                    disk_sha256,
                    key_sha256: hash(&tmp.join(KEY))?,
                    profile_sha256: hash(&tmp.join(DB))?,
                };
                save(&tmp, MANIFEST, &manifest)?;
                load_backup(&tmp)?;
                if folder.try_exists().map_err(|_| IO)? {
                    return Err(IO.into());
                }
                fs::rename(&tmp, &folder).map_err(|_| IO)?;
                event(
                    "backed_up",
                    json!({"directory":folder,"bytes":bytes,"verified":true}),
                );
                Ok(())
            })();
            if result.is_err() {
                for file in [IMAGE, KEY, DB, MANIFEST] {
                    let _ = fs::remove_file(tmp.join(file));
                }
                let _ = fs::remove_dir(tmp);
            }
            result
        }
    }
}

fn load_backup(root: &Path) -> Result<(Manifest, Profile, [u8; 32]), String> {
    if !root.is_absolute() {
        return Err(BAD.into());
    }
    for name in [MANIFEST, IMAGE, DB, KEY] {
        valid_file(&root.join(name))?;
    }
    for suffix in ["-wal", "-shm", "-journal"] {
        if root
            .join(format!("{DB}{suffix}"))
            .try_exists()
            .map_err(|_| BAD)?
        {
            return Err(BAD.into());
        }
    }
    let m: Manifest =
        serde_json::from_reader(File::open(root.join(MANIFEST)).map_err(|_| BAD)?.take(8192))
            .map_err(|_| BAD)?;
    m.spec.validate()?;
    if m.format != 1
        || !(1..=catalog::MAX_SLOT).contains(&m.slot)
        || !Uuid::parse_str(&m.vm_id).is_ok_and(|s| !s.is_nil() && s.to_string() == m.vm_id)
        || fs::metadata(root.join(IMAGE)).map_err(|_| BAD)?.len() != m.bytes
        || m.disk_sha256.len() != 64
        || !m.disk_sha256.bytes().all(|c| c.is_ascii_hexdigit())
        || m.key_sha256 != hash(&root.join(KEY))?
        || m.profile_sha256 != hash(&root.join(DB))?
    {
        return Err(BAD.into());
    }
    let key = fs::read(root.join(KEY))
        .map_err(|_| BAD)?
        .try_into()
        .map_err(|_| BAD)?;
    let t = Target {
        root: root.to_owned(),
        vm_id: m.vm_id.clone(),
    };
    let p = t.profile().map_err(|_| "vm_backup_account")?.ok_or(BAD)?;
    Ok((m, p, key))
}

// Only rotate directories whose creation was confirmed by a scheduled
// backup receipt. Manual backups are never discovered by scanning a parent.
pub(super) fn retain(
    db: &super::desktop::operations::Store,
    entry: &Entry,
    plan: &super::desktop::operations::Backup,
    new: &Path,
) -> Result<(), String> {
    let id = &entry.target.vm_id;
    let owned = |p: &Path| {
        p.parent() == Some(plan.folder.as_path())
            && p.file_name()
                .and_then(|n| n.to_str())
                .and_then(|n| n.strip_prefix(&format!("{}-", entry.spec.name)))
                .is_some_and(super::desktop::run_id)
    };
    if !owned(new) {
        return Err(BAD.into());
    }
    db.remember(id, new, &hash(&new.join(MANIFEST))?)?;
    let mut count = 0;
    for (folder, digest) in db.archives(id)? {
        if !owned(&folder) {
            continue;
        }
        if !folder.try_exists().map_err(|_| IO)? {
            db.retired(id, &folder)?;
            continue;
        }
        count += 1;
        if count <= plan.keep {
            continue;
        }
        if folder == new {
            return Err(BAD.into());
        }
        retire(&folder, id, &digest)?;
        db.retired(id, &folder)?;
    }
    Ok(())
}

fn retire(folder: &Path, id: &str, digest: &str) -> Result<(), String> {
    catalog::check_location(folder)?;
    if hash(&folder.join(MANIFEST))? != digest || fs::read_dir(folder).map_err(|_| IO)?.count() != 4
    {
        return Err(BAD.into());
    }
    let (m, _, _) = load_backup(folder)?;
    if m.vm_id != id || hash(&folder.join(IMAGE))? != m.disk_sha256 {
        return Err(BAD.into());
    }
    // Rename first so a failed rotation can never be offered for restore
    // as a complete snapshot. Only unlink the four exact verified files.
    let staging = folder.with_file_name(format!(".wpl-retiring-{}", Uuid::new_v4()));
    fs::rename(folder, &staging).map_err(|_| IO)?;
    for name in [IMAGE, DB, KEY, MANIFEST] {
        fs::remove_file(staging.join(name)).map_err(|_| IO)?;
    }
    fs::remove_dir(staging).map_err(|_| IO.into())
}

pub(super) fn restore(pool: PathBuf) -> Result<(), String> {
    if pool != catalog::pool()? {
        return Err("vm_root_invalid".into());
    }
    catalog::check_location(&pool)?;
    let _lock = create::lock_pool(&pool)?;
    let request: Restore = login::input()?;
    let (m, p, key) = load_backup(&request.backup)?;
    duplicate(
        m.spec,
        m.slot,
        &request.backup,
        p,
        key,
        Some(&m.disk_sha256),
        request.destination,
    )
}

fn duplicate(
    mut spec: Spec,
    source_slot: u8,
    source: &Path,
    profile: Profile,
    key: [u8; 32],
    expected: Option<&str>,
    dest: Destination,
) -> Result<(), String> {
    let pool = catalog::pool()?;
    let list = catalog::catalog()?;
    spec.name = dest.name;
    spec.validate()?;
    if list
        .iter()
        .any(|e| e.spec.name.eq_ignore_ascii_case(&spec.name))
    {
        return Err("vm_duplicate_name".into());
    }
    let slot = (1..=catalog::MAX_SLOT)
        .find(|&s| !pool.join(catalog::folder(s)).exists())
        .ok_or("vm_slots_full")?;
    let index = pool.join(catalog::folder(slot));
    let form = login::Form::from_backup(profile)?;
    if let Some(parent) = dest.install_parent.as_deref() {
        catalog::check_location(parent)?;
        if within(parent, source)? {
            return Err("vm_backup_location".into());
        }
    }
    use super::desktop::resources::{GIB, volume};
    super::desktop::resources::preflight(
        dest.install_parent.as_deref().unwrap_or(&pool),
        spec.memory_gb,
    )?;
    let space = volume(dest.install_parent.as_deref().unwrap_or(&pool))
        .ok_or("vm_resource_unavailable")?
        .0;
    let bytes = fs::metadata(source.join(IMAGE)).map_err(|_| IO)?.len();
    if space < bytes.saturating_add(GIB) {
        return Err("vm_disk_low".into());
    }
    let mut reg = Registration {
        machine: None,
        vm_id: String::new(),
        profile: create::common_policy()?,
        proxy_ready: false,
        database: false,
        protocol: form.residential.protocol,
    };
    if !form.residential.is_blank() {
        reg.with_proxy(&form.residential)?;
    }
    let root = catalog::reserve_location(slot, &spec, dest.install_parent.as_deref(), &list)?;
    let run = Uuid::new_v4().simple().to_string()[..12].to_owned();
    let mut created = None;
    let result = (|| -> Result<(), String> {
        let path = root.join(IMAGE);
        copy_disk(&source.join(IMAGE), &path, expected)?;
        if disk::size(&path).map_err(|_| BAD)? != u64::from(spec.disk_gb) << 30 {
            return Err(BAD.into());
        }
        disk::fresh_id(&path).map_err(|_| "vm_disk_identity")?;
        write_new(&root.join(KEY), &key)?;
        let pending = create::Pending {
            spec: spec.clone(),
            slot,
            install_parent: dest.install_parent.clone(),
            run: run.clone(),
            owner: std::process::id(),
            copy_slot: Some(source_slot),
        };
        save(&index, create::PENDING, &pending)?;
        let cmd = format!(
            "hyperv --root \"{}\" --expected-run {run} provision-host {} {slot}",
            argument(&root)?,
            pending.owner
        );
        event("personalizing", json!({"slot":slot}));
        let (link, id) = Link::copy_boot(&root, &run, source_slot, &cmd)?;
        if list.iter().any(|e| e.target.vm_id == id.to_string()) {
            return Err("vm_identity_changed".into());
        }
        let rec = MachineRecord {
            spec,
            slot,
            install_parent: dest.install_parent,
            vm_id: id.to_string(),
        };
        let target = rec.target()?;
        if target.terminal_dir()?.try_exists().map_err(|_| IO)? {
            return Err("vm_identity_changed".into());
        }
        created = Some(target.clone());
        reg.vm_id = id.to_string();
        reg.machine = Some(rec.clone());
        reg.check(&root)?;
        link.expect(json!(["isolated"]))?;
        login::configure(&target, reg, form)?;
        let mut p = target.profile()?.ok_or(BOOT)?;
        login::prepare(&target, &mut p, &link, &run)?;
        let mut newkey = [0u8; 32];
        getrandom::fill(&mut newkey).map_err(|_| BOOT)?;
        run_guest(&target, &p, &format!("rebind {slot}"), &newkey, "rebound")?;
        link.expect(json!(["isolated"]))?;
        write_new(&root.join("pairing.next"), &newkey)?;
        fs::rename(root.join("pairing.next"), root.join(KEY)).map_err(|_| IO)?;
        let rev = p.revision;
        p.host_key = None;
        p.revision += 1;
        target.save_profile(&p, rev)?;
        link.close()?;
        if fs::read_to_string(root.join("created.id"))
            .map_err(|_| BOOT)?
            .trim()
            != target.vm_id
        {
            return Err(BOOT.into());
        }
        File::create_new(root.join("hyperv.lock")).map_err(|_| IO)?;
        save(
            &root,
            STATE,
            json!({"vm_id":target.vm_id,"run":run,"phase":"idle"}),
        )?;
        save(&root, catalog::RECORD, &rec)?;
        if index != root {
            save(&index, catalog::RECORD, &rec)?;
        }
        super::schedule::notice(
            &target,
            &run,
            "管理",
            "信息",
            if expected.is_some() {
                "已从备份恢复为独立虚拟机"
            } else {
                "独立副本已创建"
            },
        );
        event(
            "created",
            json!({"vm_id":target.vm_id,"run":run,"slot":slot,"configured":true,"source":if expected.is_some(){"backup"}else{"clone"}}),
        );
        Ok(())
    })();
    let _ = fs::remove_file(index.join(create::PENDING));
    if result.is_err() && !root.join("created.id").exists() {
        // A failed WMI rollback can leave a registered disk. Retain such a
        // directory and its identifiers for inspection, never unlink the disk.
        let log = root.join(format!("{run}.admin.log"));
        let safe = !log.exists()
            || fs::read_to_string(&log).is_ok_and(|s| s.contains("rollback complete"));
        if safe {
            for file in [IMAGE, DB, KEY, "pairing.next", REG] {
                let _ = fs::remove_file(root.join(file));
            }
            if let Some(t) = created
                && let Ok(dir) = t.terminal_dir()
            {
                for file in ["id_ed25519", "id_ed25519.pub", "known_hosts", "ssh_config"] {
                    let _ = fs::remove_file(dir.join(file));
                }
                let _ = fs::remove_dir(dir);
            }
            if fs::remove_dir(&root).is_err() {
                let _ = fs::rename(&root, root.with_file_name(format!("failed-{run}")));
            }
            if index != root {
                let _ = fs::remove_dir(index);
            }
        }
    }
    result
}

pub(super) fn expand_root(t: &Target, p: &Profile, size: u16) -> Result<(), String> {
    run_guest(t, p, &format!("grow {size}"), &[], "expanded")
}

pub(super) fn upgrade_guest(t: &Target, p: &Profile) -> Result<(), String> {
    run_guest(t, p, "upgrade", &[], "upgraded")
}

fn run_guest(
    t: &Target,
    p: &Profile,
    operation: &str,
    extra: &[u8],
    expected: &str,
) -> Result<(), String> {
    let cfg = t.terminal_dir()?.join("ssh_config");
    let ssh = login::keygen()?.with_file_name("ssh.exe");
    let agent = media::AGENT;
    // No password or key is passed in process arguments. Keep stdin open
    // until sshd returns the completion token over the pinned private relay.
    let cmd = format!(
        r#"sudo -k -S -p "" -- /bin/sh -ec 'umask 077; f=$(mktemp /opt/hv0/.maintenance-XXXXXXXX); trap "rm -f -- \"$f\"" EXIT; dd iflag=fullblock bs={} count=1 status=none of="$f"; echo "{}  $f" | /usr/bin/sha256sum -c --status -; chmod 700 "$f"; "$f" {operation}'"#,
        agent.len(),
        hex::encode(Sha256::digest(agent))
    );
    let mut child = login::silent(ssh)
        .arg("-F")
        .arg(cfg)
        .args(["-T", "hv0", &cmd])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|_| BOOT)?;
    let mut pipe = child.stdin.take().ok_or(BOOT)?;
    let payload = p.password.clone();
    let extra = extra.to_vec();
    let writer = std::thread::spawn(move || {
        let written = writeln!(pipe, "{payload}")
            .and_then(|_| pipe.write_all(agent))
            .and_then(|_| pipe.write_all(&extra))
            .and_then(|_| pipe.flush());
        (pipe, written)
    });
    let until = Instant::now() + Duration::from_secs(145);
    let status = loop {
        if let Some(status) = child.try_wait().map_err(|_| BOOT)? {
            break status;
        }
        if Instant::now() >= until {
            let _ = child.kill();
            let _ = child.wait();
            return Err(BOOT.into());
        }
        std::thread::sleep(Duration::from_millis(150));
    };
    let (_pipe, sent) = writer.join().map_err(|_| BOOT)?;
    let mut message = String::new();
    child
        .stdout
        .take()
        .ok_or(BOOT)?
        .take(128)
        .read_to_string(&mut message)
        .map_err(|_| BOOT)?;
    if !status.success() || sent.is_err() || message.trim() != expected {
        return Err(BOOT.into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backup_rejects_another_format_changed_files_and_sqlite_sidecars() {
        let root = std::env::temp_dir().join(Uuid::new_v4().to_string());
        fs::create_dir(&root).unwrap();
        let archived = Target {
            root: root.clone(),
            vm_id: Uuid::new_v4().to_string(),
        };
        archived
            .save_profile(
                &Profile {
                    revision: 1,
                    username: "dev".into(),
                    password: "fixture".into(),
                    crypt: "fixture".into(),
                    public_key: "fixture".into(),
                    host_key: None,
                    residential: json!({}),
                },
                0,
            )
            .unwrap();
        fs::write(root.join(IMAGE), b"disk").unwrap();
        fs::write(root.join(KEY), [1; 32]).unwrap();
        let mut manifest = Manifest {
            format: 1,
            spec: Spec {
                name: "Test-Guest".into(),
                cpus: 2,
                memory_gb: 4,
                dynamic_memory: None,
                disk_gb: 32,
            },
            slot: 1,
            vm_id: archived.vm_id,
            bytes: 4,
            disk_sha256: hash(&root.join(IMAGE)).unwrap(),
            key_sha256: hash(&root.join(KEY)).unwrap(),
            profile_sha256: hash(&root.join(DB)).unwrap(),
        };
        let store =
            |m: &Manifest| fs::write(root.join(MANIFEST), serde_json::to_vec(m).unwrap()).unwrap();
        store(&manifest);
        assert_eq!(load_backup(&root).unwrap().1.username, "dev");
        assert_eq!(load_backup(&root).unwrap().0.spec.dynamic_memory, None);
        manifest.spec.dynamic_memory = Some(catalog::DynamicMemory {
            min_gb: 2,
            max_gb: 8,
        });
        store(&manifest);
        assert_eq!(load_backup(&root).unwrap().0.spec, manifest.spec);
        manifest.spec.dynamic_memory.as_mut().unwrap().max_gb = 3;
        store(&manifest);
        assert!(load_backup(&root).is_err());
        manifest.spec.dynamic_memory.as_mut().unwrap().max_gb = 8;
        manifest.format = 2;
        store(&manifest);
        assert!(load_backup(&root).is_err());
        manifest.format = 1;
        store(&manifest);
        let wal = root.join(format!("{DB}-wal"));
        fs::write(&wal, b"partial").unwrap();
        assert!(load_backup(&root).is_err());
        fs::remove_file(&wal).unwrap();
        fs::write(root.join(KEY), [2; 32]).unwrap();
        assert!(load_backup(&root).is_err());
        fs::write(root.join(KEY), [1; 32]).unwrap();
        assert!(load_backup(&root).is_ok());
        fs::write(root.join(IMAGE), b"partial").unwrap();
        assert!(load_backup(&root).is_err());
        assert!(within(&root, &root).unwrap());
        assert!(!within(root.parent().unwrap(), &root).unwrap());
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn copy_rejects_corruption_and_existing_destinations() {
        let dir = std::env::temp_dir().join(Uuid::new_v4().to_string());
        fs::create_dir(&dir).unwrap();
        let from = dir.join("from.vhdx");
        let to = dir.join("to.vhdx");
        fs::write(&from, b"original").unwrap();
        assert!(copy_disk(&from, &to, Some("wrong")).is_err());
        assert!(!to.exists());
        let (_, digest) = copy_disk(&from, &to, None).unwrap();
        assert_eq!(digest, hash(&from).unwrap());
        assert!(copy_disk(&from, &to, None).is_err());
        assert_eq!(fs::read(&to).unwrap(), b"original");
        assert!(load_backup(&dir).is_err());
        fs::remove_dir_all(dir).unwrap();
    }
}
