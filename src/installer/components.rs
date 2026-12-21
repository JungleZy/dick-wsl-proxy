//! Each component selects a verified complete release by manifest digest.
//! No active program or profile moves. A full installation replacement
//! invalidates the old selection by changing the anchor manifest.
use super::*;
use crate::deployment::{self, CONTROLLER};
mod rollout;
pub(super) use rollout::automatic;
pub use rollout::{acknowledge, cancel_queued, failed_release};
pub(crate) use rollout::{activate_queued, rollback_hyperv};
const DESKTOP: &str = "wsl-proxy-desktop.exe";
const SUFFIX: &str = ".components";
const BAD: &str = "组件目录或版本记录不正确，请检查完整的 Windows 发布包。";
const BUSY: &str = "另一个组件操作正在进行，请稍后重试。";
const API: u64 = 1;

#[derive(Serialize, Deserialize, Default, Clone, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
struct Channels {
    anchor: String,
    desktop: Option<String>,
    hyperv: Option<String>,
    wsl: Option<String>,
    next_wsl: Option<String>,
}

#[derive(Serialize, Clone, Default, Debug, PartialEq)]
pub struct Report {
    pub desktop: String,
    pub hyperv: String,
    pub wsl: String,
    pub next_desktop: Option<String>,
    pub next_hyperv: Option<String>,
    pub next_wsl: Option<String>,
}

fn digest(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

fn library(base: &Path) -> Result<PathBuf, String> {
    let mut name = base.file_name().ok_or(BAD)?.to_os_string();
    name.push(SUFFIX);
    Ok(base.with_file_name(name))
}

// The previous desktop may still be running after a new one has been
// selected. A whole-package upgrade must wait for either image to exit.
pub(super) fn desktop_slot(base: &Path, image: &Path) -> bool {
    if !image
        .file_name()
        .is_some_and(|f| f.eq_ignore_ascii_case(DESKTOP))
    {
        return false;
    }
    let Some(dir) = image.parent() else {
        return false;
    };
    let Some(id) = dir
        .file_name()
        .and_then(OsStr::to_str)
        .filter(|s| digest(s))
    else {
        return false;
    };
    library(base).is_ok_and(|lib| same_path(&lib.join(id), dir))
}

fn compatible(value: &Value) -> Result<(), String> {
    environments::require_support(value)?;
    if value["verification"]["component_api"].as_u64() != Some(API) {
        return Err("所选发布包不支持独立组件更新。".into());
    }
    Ok(())
}

fn stamp(dir: &Path) -> Result<String, String> {
    sha256_file(&dir.join("release.json"))
}

fn slot(base: &Path, id: &str) -> Result<PathBuf, String> {
    if !digest(id) {
        return Err(BAD.into());
    }
    let dir = library(base)?.join(id);
    assert_no_reparse(&dir)?;
    if stamp(&dir)? != id {
        return Err(BAD.into());
    }
    Ok(dir)
}

/// Only a direct child with the exact manifest digest has a shared data root.
pub fn installation(dir: &Path) -> Result<PathBuf, String> {
    let Some(parent) = dir.parent() else {
        return Ok(dir.into());
    };
    let Some(name) = parent
        .file_name()
        .and_then(OsStr::to_str)
        .and_then(|s| s.strip_suffix(SUFFIX))
    else {
        return Ok(dir.into());
    };
    let Some(id) = dir
        .file_name()
        .and_then(OsStr::to_str)
        .filter(|s| digest(s))
    else {
        return Ok(dir.into());
    };
    if name.is_empty() || name == "." || name == ".." {
        return Err(BAD.into());
    }
    let base = parent.with_file_name(name);
    if slot(&base, id)? != dir {
        return Err(BAD.into());
    }
    compatible(&read_json(&base.join("release.json"))?)?;
    let release = read_json(&dir.join("release.json"))?;
    compatible(&release)?;
    if release["version"] != env!("CARGO_PKG_VERSION") {
        return Err(BAD.into());
    }
    Ok(base)
}

fn lock(base: &Path) -> Result<File, String> {
    let lib = library(base)?;
    assert_no_reparse(&lib)?;
    if !lib.exists() {
        // Same target policy as stage(): a portable parent may inherit
        // ordinary drive permissions. Only the new library is private.
        security::assert_portable_owner(lib.parent().ok_or(BAD)?)?;
        security::create_private_directory(&lib)?
    }
    security::assert_owned(&lib)?;
    let path = lib.join("update.lock");
    assert_no_reparse(&path)?;
    let file = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .map_err(|_| BUSY)?;
    file.try_lock().map_err(|_| BUSY)?;
    Ok(file)
}
// Contention with a user import is ordinary backpressure for the scheduler.
fn background_lock(base: &Path) -> Result<Option<File>, String> {
    match lock(base) {
        Err(e) if e == BUSY => Ok(None),
        result => result.map(Some),
    }
}
fn channels(base: &Path) -> Result<Channels, String> {
    let path = library(base)?.join("channels.json");
    if !path.try_exists().map_err(|_| BAD)? {
        return Ok(Channels::default());
    }
    assert_no_reparse(&path)?;
    let c: Channels = serde_json::from_value(read_json(&path)?).map_err(|_| BAD)?;
    if !digest(&c.anchor)
        || [&c.desktop, &c.hyperv, &c.wsl, &c.next_wsl]
            .into_iter()
            .flatten()
            .any(|v| !digest(v))
    {
        return Err(BAD.into());
    }
    if stamp(base)? != c.anchor {
        return Ok(Channels::default());
    }
    Ok(c)
}

fn write(base: &Path, c: &Channels) -> Result<(), String> {
    let lib = library(base)?;
    let temp = lib.join(format!("{}.tmp", uuid::Uuid::new_v4()));
    write_new_json(&temp, c)?;
    let dest = lib.join("channels.json");
    assert_no_reparse(&dest)?;
    fs::rename(temp, dest).map_err(|e| e.to_string())
}

fn version(dir: &Path) -> Result<String, String> {
    let v = read_json(&dir.join("release.json"))?;
    let ver = v["version"].as_str().ok_or(BAD)?;
    parse_version(ver)?;
    Ok(ver.to_owned())
}
pub fn label(dir: &Path) -> Result<String, String> {
    Ok(format!("v{} · {}", version(dir)?, &stamp(dir)?[..12]))
}

/// The full installer compares --from against its own installation.
/// A separately upgraded desktop may have a different version.
pub fn check_desktop_target(base: &Path) -> Result<String, String> {
    let current = env!("CARGO_PKG_VERSION");
    let from = version(base)?;
    let image = desktop(base)?;
    let dir = image.parent().ok_or(BAD)?;
    if version(dir)? != current
        || (dir != base && !crate::ipc::same_directory(dir, &crate::paths::program_dir()?))
    {
        return Err("桌面版本已切换，请重新打开桌面再升级。".into());
    }
    check_upgrade_target(base, &from)?;
    Ok(from)
}

pub fn check_full_version(base: &Path, incoming: &str) -> Result<(), String> {
    let c = channels(base)?;
    for id in [c.desktop, c.hyperv, c.wsl, c.next_wsl]
        .into_iter()
        .flatten()
    {
        if compare_version(incoming, &version(&slot(base, &id)?)?)?.is_lt() {
            return Err("整包版本低于已选组件，请使用更新的完整发布包。".into());
        }
    }
    Ok(())
}

fn directory(base: &Path, id: Option<&str>) -> Result<PathBuf, String> {
    match id {
        Some(id) => slot(base, id),
        None => Ok(base.to_path_buf()),
    }
}

// Keep one verified file handle per active component. Repeated status
// requests do not rehash the executable or trust a replacement by name.
fn checked(base: &Path, id: Option<&str>, name: &str) -> Result<PathBuf, String> {
    let Some(id) = id else {
        return Ok(base.join(name));
    };
    let dir = slot(base, id)?;
    let path = dir.join(name);
    static PINS: std::sync::Mutex<Vec<(PathBuf, File)>> = std::sync::Mutex::new(Vec::new());
    let mut pins = PINS.lock().map_err(|_| BAD)?;
    if !pins.iter().any(|(p, _)| *p == path) {
        let manifest = read_json(&dir.join("release.json"))?;
        compatible(&manifest)?;
        let file = package_file_names(&manifest)?
            .into_iter()
            .find(|f| f.path == name)
            .ok_or(BAD)?;
        let pin = pin_program(&path, &file.sha256)?;
        pins.push((path.clone(), pin));
    }
    Ok(path)
}
pub fn desktop(base: &Path) -> Result<PathBuf, String> {
    checked(base, channels(base)?.desktop.as_deref(), DESKTOP)
}
pub fn installer_helper(base: &Path) -> Result<PathBuf, String> {
    checked(
        base,
        channels(base)?.desktop.as_deref(),
        "wsl-proxy-installer.exe",
    )
}
pub fn hyperv(base: &Path) -> Result<PathBuf, String> {
    checked(base, channels(base)?.hyperv.as_deref(), CONTROLLER)
}
pub fn wsl(base: &Path) -> Result<PathBuf, String> {
    checked(base, channels(base)?.wsl.as_deref(), CONTROLLER)
}
pub fn report(base: &Path) -> Result<Report, String> {
    let c = channels(base)?;
    let name = |id: &Option<String>| label(&directory(base, id.as_deref())?);
    let selected = name(&c.desktop)?;
    let actual = crate::paths::program_dir()?;
    let current = if crate::ipc::same_directory(&crate::paths::data_dir()?, base)
        && std::env::current_exe()
            .ok()
            .and_then(|exe| exe.file_name().map(OsStr::to_owned))
            .is_some_and(|exe| exe.eq_ignore_ascii_case(DESKTOP))
    {
        label(&actual)?
    } else {
        selected.clone()
    };
    let pending = deployment::pending(base)?;
    let desired = name(&c.wsl)?;
    let wsl = if let Some(old) = &pending {
        label(&old.source)?
    } else {
        desired.clone()
    };
    let next = if c.next_wsl.is_some() {
        Some(name(&c.next_wsl)?)
    } else {
        pending.map(|_| desired)
    };
    Ok(Report {
        next_hyperv: rollout::queued(base, &c)?,
        next_desktop: (current != selected).then_some(selected),
        desktop: current,
        hyperv: name(&c.hyperv)?,
        wsl,
        next_wsl: next,
    })
}

fn install(base: &Path, package: &Package) -> Result<(), String> {
    let lib = library(base)?;
    let dest = lib.join(&package.digest);
    if !dest.try_exists().map_err(|_| BAD)? {
        let tmp = lib.join(format!(".import-{}", uuid::Uuid::new_v4()));
        let result = (|| {
            copy_payload(package, &tmp)?;
            if get_package(&tmp, Layout::Source)?.digest != package.digest {
                return Err(BAD.to_string());
            }
            fs::rename(&tmp, &dest).map_err(|e| e.to_string())
        })();
        if result.is_err() {
            let _ = fs::remove_dir_all(tmp);
        }
        result?;
    }
    if get_package(&dest, Layout::Source)?.digest != package.digest {
        return Err(BAD.into());
    }
    Ok(())
}

impl Channels {
    fn set(&mut self, role: &str, id: String) -> Result<(), String> {
        match role {
            "hyperv" => self.hyperv = Some(id),
            "desktop" => self.desktop = Some(id),
            "wsl" => {
                self.next_wsl = (self.wsl.as_deref().unwrap_or(&self.anchor) != id).then_some(id)
            }
            _ => return Err("请选择 desktop、hyperv 或 wsl。".into()),
        }
        Ok(())
    }
}

/// Install from an explicitly chosen extracted package. No program in the
/// source directory is started during the import.
pub fn select(base: &Path, role: &str, source: &Path) -> Result<String, String> {
    let base = normalize_path(base)?;
    let source = normalize_path(source)?;
    assert_separate(&base, &source)?;
    compatible(&read_json(&base.join("release.json"))?)?;
    check_upgrade_target(&base, &version(&base)?)?;
    let _lock = lock(&base)?;
    rollout::ensure_no_trial(&base)?;
    let mut c = channels(&base)?;
    let anchor = stamp(&base)?;
    let package = get_package(&source, Layout::Source)?;
    compatible(&read_json(&source.join("release.json"))?)?;
    let active = match role {
        "hyperv" | "hyperv-idle" => &c.hyperv,
        "desktop" => &c.desktop,
        "wsl" => &c.wsl,
        _ => return Err(BAD.into()),
    };
    if compare_version(
        &package.version,
        &version(&directory(&base, active.as_deref())?)?,
    )?
    .is_lt()
    {
        return Err("不能用较低版本替换当前组件。".into());
    }
    install(&base, &package)?;
    if stamp(&base)? != anchor {
        return Err(BAD.into());
    }
    c.anchor = anchor;
    if role == "hyperv-idle" {
        rollout::queue(&base, &c, &package.digest)?;
    } else {
        c.set(role, package.digest.clone())?;
        if role == "hyperv" {
            rollout::clear_queue(&base)?;
        }
        write(&base, &c)?;
    }
    Ok(package.digest)
}

/// An idle manager must not hold the portable installation open during
/// an ordinary full-package upgrade.
pub fn manager_image(base: &Path) -> Result<PathBuf, String> {
    if !base.join("release.json").is_file() {
        return Ok(base.join(CONTROLLER));
    }
    let _lock = lock(base)?;
    let id = if let Some(id) = channels(base)?.hyperv {
        id
    } else {
        let id = stamp(base)?;
        if !library(base)?.join(&id).exists() {
            compatible(&read_json(&base.join("release.json"))?)?;
            let package = get_package(base, Layout::Portable)?;
            install(base, &package)?;
        }
        id
    };
    checked(base, Some(&id), CONTROLLER)
}

fn idle(status: &Value) -> bool {
    status["sessions"]
        .as_array()
        .is_some_and(|s| s.iter().all(|v| v["phase"] == "idle"))
        && status["environment_job"].is_null()
        && status.get("code").is_none()
}

fn switch_pending(old: &Path) -> Result<bool, String> {
    let peer = crate::ipc::RunningController::attach(old)?;
    let status = || peer.request(&json!({"command":"status"}));
    match status() {
        Ok(s) if idle(&s) => {
            let r = peer.retire_for_update()?;
            if r.get("code").is_some() {
                return Ok(false);
            }
            for _ in 0..50 {
                match status() {
                    Err(e) if e == "ipc_unavailable: Windows error 2" => return Ok(true),
                    Ok(_) => return Ok(false),
                    _ => thread::sleep(Duration::from_millis(100)),
                }
            }
            Ok(false)
        }
        Err(e) if e == "ipc_unavailable: Windows error 2" => Ok(true),
        Ok(_) => Ok(false),
        Err(e) => Err(e),
    }
}

pub(crate) fn startup_lock() -> Result<Option<File>, String> {
    let base = crate::paths::data_dir()?;
    if !library(&base)?
        .join("channels.json")
        .try_exists()
        .map_err(|_| BAD)?
    {
        return Ok(None);
    }
    lock(&base).map(Some)
}

/// Only process a WSL upgrade explicitly selected for this installation.
/// During an initial side-by-side migration, the old daemon remains the
/// authority until both the IPC identity and the idle gate are confirmed.
pub fn activate_idle(base: &Path) -> Result<bool, String> {
    let c = channels(base)?;
    if c.next_wsl.is_none() {
        return Ok(false);
    }
    let Some(gate) = background_lock(base)? else {
        return Ok(false);
    };
    let mut c = channels(base)?;
    let Some(id) = c.next_wsl.take() else {
        return Ok(false);
    };
    let new_image = checked(base, Some(&id), CONTROLLER)?;
    let old = if let Some(h) = deployment::pending(base)? {
        let exe = h.source.join(CONTROLLER);
        if !deployment::hash_matches(&exe, &h.controller_sha256) {
            return Err(BAD.into());
        }
        exe
    } else {
        checked(base, c.wsl.as_deref(), CONTROLLER)?
    };
    if !switch_pending(&old)? {
        return Ok(false);
    }
    let previous = c.wsl.replace(id.clone());
    write(base, &c)?;
    drop(gate);
    if let Err(error) = crate::ipc::ensure_daemon() {
        let guard = lock(base)?;
        let mut current = channels(base)?;
        if current.wsl == Some(id) && current.anchor == c.anchor && switch_pending(&new_image)? {
            current.wsl = previous;
            write(base, &current)?;
            drop(guard);
            crate::hyperv_desktop::operations::patrol::upgrade(
                false,
                "WSL 新后台启动失败，已回滚到原版本",
            );
            crate::ipc::ensure_daemon()?;
        }
        return Err(error);
    }
    crate::hyperv_desktop::operations::patrol::upgrade(true, "WSL 空闲交接完成");
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn whole_install_covers_old_and_pending_slots_but_not_other_installations() {
        let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let base = dir.join("app");
        let lib = library(&base).unwrap();
        fs::create_dir_all(&base).unwrap();
        fs::create_dir(&lib).unwrap();
        fs::write(base.join("release.json"), r#"{"version":"1.0.0"}"#).unwrap();
        let next = lib.join("pending");
        fs::create_dir(&next).unwrap();
        fs::write(next.join("release.json"), r#"{"version":"2.0.0"}"#).unwrap();
        let id = stamp(&next).unwrap();
        let dest = lib.join(&id);
        fs::rename(&next, &dest).unwrap();
        write(
            &base,
            &Channels {
                anchor: stamp(&base).unwrap(),
                next_wsl: Some(id),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(check_full_version(&base, "1.9.9").is_err());
        assert!(check_full_version(&base, "2.0.0").is_ok());
        assert!(desktop_slot(&base, &dest.join(DESKTOP)));
        assert!(!desktop_slot(&dir.join("other"), &dest.join(DESKTOP)));
        assert!(!desktop_slot(&base, &dest.join("subdir").join(DESKTOP)));
        assert!(!desktop_slot(&base, &dest.join(CONTROLLER)));
        fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn anchor_change_disables_old_choices_and_rejects_path_substitution() {
        let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let base = dir.join("app");
        fs::create_dir_all(&base).unwrap();
        let lib = library(&base).unwrap();
        fs::create_dir(&lib).unwrap();
        let path = lib.join("channels.json");
        let release = base.join("release.json");
        fs::write(&release, b"initial").unwrap();
        let mut c = Channels {
            anchor: stamp(&base).unwrap(),
            ..Default::default()
        };
        c.set("hyperv", "b".repeat(64)).unwrap();
        fs::write(&path, serde_json::to_vec(&c).unwrap()).unwrap();
        assert_eq!(channels(&base).unwrap(), c);
        assert!(hyperv(&base).is_err());
        fs::write(&release, b"upgraded").unwrap();
        assert_eq!(channels(&base).unwrap(), Channels::default());
        c.hyperv = Some("../elsewhere".into());
        fs::write(&path, serde_json::to_vec(&c).unwrap()).unwrap();
        assert!(channels(&base).is_err());
        fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn independent_choices_preserve_other_components_and_defer_wsl() {
        let mut c = Channels {
            anchor: "a".repeat(64),
            ..Default::default()
        };
        c.set("hyperv", "b".repeat(64)).unwrap();
        c.set("desktop", "c".repeat(64)).unwrap();
        c.set("wsl", "d".repeat(64)).unwrap();
        assert_eq!(c.wsl, None);
        assert_eq!(c.next_wsl, Some("d".repeat(64)));
        c.set("wsl", "a".repeat(64)).unwrap();
        assert_eq!(c.next_wsl, None);
        assert_eq!(c.hyperv, Some("b".repeat(64)));
        assert_eq!(c.desktop, Some("c".repeat(64)));
        assert!(c.set("all", "f".repeat(64)).is_err());
    }
    #[test]
    fn serving_and_recovery_sessions_never_allow_activation() {
        for status in [
            json!({}),
            json!({"sessions":[{}]}),
            json!({"sessions":[{"phase":"idle"},{"phase":"recovery_required"}]}),
            json!({"sessions":[{"phase":"forwarding_managed"}]}),
            json!({"sessions":[],"environment_job":{"running":true}}),
        ] {
            assert!(!idle(&status))
        }
        assert!(idle(&json!({"sessions":[{"phase":"idle"}]})));
    }
    #[test]
    fn component_ids_are_not_paths_and_api_is_mandatory() {
        assert!(!digest("../wsl-proxyctl.exe"));
        assert!(!digest(&"A".repeat(64)));
        assert!(digest(&"1".repeat(64)));
        let mut m = json!({"product":"wsl-proxy","kind":"release-candidate","target":TARGET,"architecture":"x64","verification":{"environment_api":1}});
        assert!(compatible(&m).is_err());
        m["verification"]["component_api"] = json!(API);
        assert!(compatible(&m).is_ok());
    }
}
