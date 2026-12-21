//! Keep the allocation and per-machine reservations for the entire transaction.
//! An idle journal alone is insufficient during the first moments of a start.
use super::*;
use crate::{
    deployment,
    hyperv_desktop::{Phase, Target, catalog},
};
const WAIT: &str = "有虚拟机正在操作、接管、等待恢复或状态未知，暂不能升级。";
const UNSUPPORTED: &str = "安装包未声明兼容当前的 WSL 与 Hyper-V 环境，已拒绝升级。";

fn entries() -> Result<Vec<catalog::Entry>, String> {
    let entries = catalog::catalog().map_err(|_| WAIT)?;
    for e in &entries {
        let registered = e.target.registered().map_err(|_| WAIT)?;
        if registered.spec != e.spec
            || registered.slot != e.slot
            || e.target.observe().map_err(|_| WAIT)?.phase != Phase::Idle
        {
            return Err(WAIT.into());
        }
    }
    Ok(entries)
}
fn reserve(target: &Target) -> Result<File, String> {
    let path = target.root.join("hyperv.lock");
    if path.is_symlink() {
        return Err(WAIT.into());
    }
    let file = File::open(path).map_err(|_| WAIT)?;
    file.try_lock_shared().map_err(|_| WAIT)?;
    if target.observe().map_err(|_| WAIT)?.phase != Phase::Idle {
        return Err(WAIT.into());
    }
    Ok(file)
}
pub(super) fn guard() -> Result<Vec<File>, String> {
    let pool = catalog::pool()?;
    let path = pool.join("create.lock");
    if pool.is_symlink() || path.is_symlink() {
        return Err(WAIT.into());
    }
    fs::create_dir_all(&pool).map_err(|_| WAIT)?;
    let lock = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .map_err(|_| WAIT)?;
    lock.try_lock().map_err(|_| WAIT)?;
    let mut locks = vec![lock];
    for entry in entries()? {
        locks.push(reserve(&entry.target)?);
    }
    Ok(locks)
}

pub(super) fn require_support(manifest: &Value) -> Result<(), String> {
    if deployment::compatible(manifest)
        && manifest["product"] == PRODUCT
        && manifest["kind"] == "release-candidate"
        && manifest["target"] == TARGET
        && manifest["architecture"] == "x64"
    {
        Ok(())
    } else {
        Err(UNSUPPORTED.into())
    }
}
/// The worker repeats validation against the pinned ZIP before switching.
pub fn check_environment_archive(path: &Path, expected: &str) -> Result<(), String> {
    check_upgrade_archive(path, expected, false)
}
pub fn check_upgrade_archive(path: &Path, expected: &str, automatic: bool) -> Result<(), String> {
    let file = File::open(path).map_err(|_| UNSUPPORTED)?;
    let mut zip = ZipArchive::new(file).map_err(|_| UNSUPPORTED)?;
    let entry = zip.by_name("release.json").map_err(|_| UNSUPPORTED)?;
    const LIMIT: u64 = 4 * 1024 * 1024;
    if entry.size() > LIMIT {
        return Err(UNSUPPORTED.into());
    }
    let manifest: Value =
        serde_json::from_reader(entry.take(LIMIT + 1)).map_err(|_| UNSUPPORTED)?;
    require_support(&manifest)?;
    if automatic
        && (manifest["verification"]["health_api"] != 1
            || manifest["verification"]["component_api"] != 1)
    {
        return Err("自动升级需要支持启动确认和回滚的版本。".into());
    }
    if manifest["version"] != expected {
        return Err("安装包与检查到的版本不同。".into());
    }
    Ok(())
}

pub fn check_environments(dir: &Path) -> Result<(), String> {
    if deployment::pending(dir)?.is_some() {
        return Err("原 WSL 后台尚未交接，暂不能升级。".into());
    }
    let _guard = guard()?;
    Ok(())
}

/// Prepare a fresh portable package beside an authenticated, running owner.
/// This command has no shutdown, overwrite, shortcut or startup side effects.
pub(super) fn stage(old: &Path, dir: &Path) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let source = exe.parent().ok_or("无法定位安装包")?;
    assert_separate(source, dir)?;
    assert_separate(old, dir)?;
    assert_no_reparse(dir)?;
    if dir.try_exists().map_err(|e| e.to_string())? {
        return Err("迁移只允许新目录，原目录不会覆盖。".into());
    }
    let parent = dir.parent().ok_or("新目录无父目录")?;
    security::assert_portable_owner(parent)?;
    let package = get_package(source, Layout::Source)?;
    require_support(&read_json(&source.join("release.json"))?)?;
    if package.version != env!("CARGO_PKG_VERSION")
        || sha256_file(&exe)? != package.files["wsl-proxy-installer.exe"].sha256
    {
        return Err("当前安装器与发布包不匹配。".into());
    }
    let previous = old.join(deployment::CONTROLLER);
    let db = old.join(deployment::STORE);
    security::assert_portable_owner(&db)?;
    security::assert_portable_owner(&previous)?;
    let hash = sha256_file(&previous)?;
    let _pin = pin_program(&previous, &hash)?;
    let peer = crate::ipc::RunningController::attach(&previous)?;
    let status = peer.request(&json!({"command":"status"}))?;
    if !status["sessions"].is_array() {
        return Err("无法核对原后台状态。".into());
    }
    let tmp = parent.join(format!(
        ".wsl-proxy-stage-{}",
        uuid::Uuid::new_v4().simple()
    ));
    security::create_private_directory(&tmp)?;
    let result = (|| {
        fill_payload(&package, &tmp)?;
        let snapshot = tmp.join(deployment::STORE);
        deployment::snapshot(&db, &snapshot)?;
        let handoff = deployment::Handoff {
            source: old.to_owned(),
            controller_sha256: hash,
            snapshot_sha256: sha256_file(&snapshot)?,
        };
        write_new_json(&tmp.join(deployment::HANDOFF), &handoff)?;
        if get_package(&tmp, Layout::Portable)?.digest != package.digest
            || deployment::pending(&tmp)?.is_none()
        {
            return Err("迁移包核对失败。".to_string());
        }
        fs::rename(&tmp, dir).map_err(|e| e.to_string())
    })();
    if result.is_err() {
        let _ = fs::remove_dir_all(&tmp);
    }
    result?;
    report(dir)
}

pub(super) fn report(dir: &Path) -> Result<(), String> {
    let version = env!("CARGO_PKG_VERSION");
    check_upgrade_target(dir, version)?;
    let manifest = dir.join("release.json");
    require_support(&read_json(&manifest)?)?;
    let fleet = catalog::catalog()?;
    let mut states = Vec::new();
    for item in fleet {
        let status = item.target.observe()?;
        states.push(json!({"name":item.spec.name,"phase":format!("{:?}",status.phase)}));
    }
    println!(
        "{}",
        json!({"version":version,"manifest_sha256":sha256_file(&manifest)?,
        "environment_api":deployment::ENVIRONMENT_API,"handoff_pending":deployment::pending(dir)?.is_some(),
        "virtual_machines":states})
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_install_checks_the_same_handoff_and_api_as_an_explicit_target() {
        let root = std::env::temp_dir().join(format!("install-target-{}", uuid::Uuid::new_v4()));
        let target = root.join("Programs/WslProxy");
        let source = root.join("package");
        fs::create_dir_all(&source).unwrap();
        let state = || Ok(root.join("WSLProxyLab"));
        let check =
            |path, package, machines| checked_install_target(path, state, package, machines);
        let package = Some(source.as_path());
        fs::write(source.join("release.json"), "{}").unwrap();
        // A first install has no previous environment. It still has to
        // support any machines already registered in the user's catalog.
        assert_eq!(check(None, package, false).unwrap(), target);
        assert_eq!(check(None, package, true).unwrap_err(), UNSUPPORTED);
        assert!(!target.exists());
        fs::create_dir_all(&target).unwrap();
        fs::write(target.join("release.json"), "{}").unwrap();
        let marker = target.join(deployment::HANDOFF);
        let handoff = deployment::Handoff {
            source: root.join("old"),
            controller_sha256: "a".repeat(64),
            snapshot_sha256: "b".repeat(64),
        };
        fs::write(&marker, serde_json::to_vec(&handoff).unwrap()).unwrap();
        for path in [None, Some(target.as_path())] {
            for incoming in [None, package] {
                assert!(
                    check(path, incoming, false)
                        .unwrap_err()
                        .contains("尚未交接")
                );
            }
        }
        fs::remove_file(&marker).unwrap();
        for path in [None, Some(target.as_path())] {
            assert_eq!(check(path, package, false).unwrap_err(), UNSUPPORTED);
            // Recovery and uninstall do not install an incoming release.
            assert_eq!(check(path, None, false).unwrap(), target);
        }
        let supported = json!({"product":PRODUCT,"kind":"release-candidate","target":TARGET,
            "architecture":"x64","verification":{"environment_api":deployment::ENVIRONMENT_API}});
        fs::write(source.join("release.json"), supported.to_string()).unwrap();
        assert_eq!(check(None, package, false).unwrap(), target);
        assert_eq!(check(Some(&target), package, false).unwrap(), target);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn idle_reservation_rejects_start_races_recovery_and_pending_deletion() {
        let id = uuid::Uuid::new_v4().to_string();
        let root = std::env::temp_dir().join(format!("installer-vm-{id}"));
        fs::create_dir(&root).unwrap();
        let t = Target {
            root: root.clone(),
            vm_id: id.clone(),
        };
        let lock = File::create_new(root.join("hyperv.lock")).unwrap();
        let state = |phase: &str| {
            fs::write(
                root.join("hyperv-session.json"),
                json!({"phase":phase,"vm_id":id,"run":"aabbccddeeff"}).to_string(),
            )
            .unwrap()
        };
        fs::write(root.join("hyperv.json"), json!({"vm_id":id}).to_string()).unwrap();
        state("idle");
        lock.try_lock().unwrap();
        assert!(reserve(&t).is_err());
        lock.unlock().unwrap();
        let guard = reserve(&t).unwrap();
        assert!(lock.try_lock().is_err());
        drop(guard);
        state("active");
        assert!(reserve(&t).is_err());
        state("idle");
        fs::write(root.join("hyperv-deleting.json"), "{}").unwrap();
        assert!(reserve(&t).is_err());
        drop(lock);
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn archive_requires_matching_version_and_environment_support() {
        let path = std::env::temp_dir().join(format!("upgrade-{}.zip", uuid::Uuid::new_v4()));
        for supported in [false, true] {
            let mut file = zip::ZipWriter::new(File::create(&path).unwrap());
            file.start_file("release.json", zip::write::SimpleFileOptions::default())
                .unwrap();
            let mut manifest = json!({"product":PRODUCT,"kind":"release-candidate","target":TARGET,"architecture":"x64","version":"1.2.3","verification":{}});
            if supported {
                manifest["verification"]["environment_api"] = json!(deployment::ENVIRONMENT_API)
            }
            file.write_all(manifest.to_string().as_bytes()).unwrap();
            file.finish().unwrap();
            assert_eq!(check_environment_archive(&path, "1.2.3").is_ok(), supported);
            assert!(check_environment_archive(&path, "1.2.4").is_err());
        }
        fs::remove_file(path).unwrap();
    }
}
