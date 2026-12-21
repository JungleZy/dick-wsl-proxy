//! Persistent component choices. Only immutable imports are referenced.
//! Undo a failed launch only if the selected release is still our own.
use super::*;
use crate::hyperv_desktop::operations::{patrol::upgrade, queue_lock};
const QUEUE: &str = "queued-hyperv.json";
const TRIAL: &str = "trial.json";
const ACK: &str = "desktop-ready.json";
const FAILED: &str = "failed-update.json";
const RECOVERY: &str = "请等待正在进行的升级完成或恢复后再试。";

fn read<T: serde::de::DeserializeOwned>(base: &Path, name: &str) -> Result<Option<T>, String> {
    let path = library(base)?.join(name);
    if !path.try_exists().map_err(|_| BAD)? {
        return Ok(None);
    }
    assert_no_reparse(&path)?;
    serde_json::from_value(read_json(&path)?)
        .map(Some)
        .map_err(|_| BAD.into())
}
fn save(base: &Path, name: &str, value: &impl Serialize) -> Result<(), String> {
    let dir = library(base)?;
    let path = dir.join(name);
    let temp = dir.join(format!("{}.tmp", uuid::Uuid::new_v4()));
    assert_no_reparse(&path)?;
    write_new_json(&temp, value)?;
    fs::rename(&temp, path).map_err(|_| BAD.to_owned())
}
fn remove(base: &Path, name: &str) -> Result<(), String> {
    let path = library(base)?.join(name);
    assert_no_reparse(&path)?;
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err(BAD.into()),
    }
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Queued {
    anchor: String,
    previous: Option<String>,
    digest: String,
}

pub(super) fn queue(base: &Path, c: &Channels, id: &str) -> Result<(), String> {
    if c.hyperv.as_deref().unwrap_or(&c.anchor) == id {
        return clear_queue(base);
    }
    save(
        base,
        QUEUE,
        &Queued {
            anchor: c.anchor.clone(),
            previous: c.hyperv.clone(),
            digest: id.to_owned(),
        },
    )
}
pub(super) fn queued(base: &Path, c: &Channels) -> Result<Option<String>, String> {
    let Some(q) = read::<Queued>(base, QUEUE)? else {
        return Ok(None);
    };
    if !digest(&q.digest) {
        return Err(BAD.into());
    }
    if stamp(base)? != q.anchor || q.previous != c.hyperv {
        return Ok(None);
    }
    Ok(Some(q.digest))
}
pub(super) fn clear_queue(base: &Path) -> Result<(), String> {
    remove(base, QUEUE)
}
pub fn cancel_queued(base: &Path, expected: &str) -> Result<(), String> {
    let _lock = lock(base)?;
    if queued(base, &channels(base)?)?.as_deref() != Some(expected) {
        return Err(BUSY.into());
    }
    clear_queue(base)
}
pub(crate) fn activate_queued(base: &Path) -> Result<(), String> {
    let lib = library(base)?;
    if lib.join(TRIAL).is_file() {
        if let Some(_trial) = owner(base)? {
            let Some(_lock) = background_lock(base)? else {
                return Ok(());
            };
            if let Some(t) = read::<Trial>(base, TRIAL)? {
                recover(base, &t)?;
            }
        }
        return Ok(());
    }
    if !lib.join(QUEUE).is_file() {
        return Ok(());
    }
    let Ok(_tasks) = queue_lock() else {
        return Ok(());
    };
    let Ok(_fleet) = environments::guard() else {
        return Ok(());
    };
    let Some(_lock) = background_lock(base)? else {
        return Ok(());
    };
    let mut c = channels(base)?;
    let Some(id) = queued(base, &c)? else {
        return clear_queue(base);
    };
    let verify = || -> Result<(), String> {
        let dir = slot(base, &id)?;
        if get_package(&dir, Layout::Source)?.digest != id
            || compare_version(
                &version(&dir)?,
                &version(&directory(base, c.hyperv.as_deref())?)?,
            )?
            .is_lt()
        {
            return Err(BAD.into());
        }
        checked(base, Some(&id), CONTROLLER)?;
        Ok(())
    };
    if verify().is_err() {
        clear_queue(base)?;
        upgrade(false, "Hyper-V 排队版本复核失败，已保留原版本");
        return Ok(());
    }
    c.anchor = stamp(base)?;
    c.hyperv = Some(id);
    write(base, &c)?;
    clear_queue(base)?;
    upgrade(true, "Hyper-V 已空闲，正在验证新后台");
    Ok(())
}
pub(crate) fn rollback_hyperv(base: &Path, prior: &Path, failed: &Path) -> Result<(), String> {
    let _guard = lock(base)?;
    let mut c = channels(base)?;
    let id = stamp(prior)?;
    let bad = stamp(failed.parent().ok_or(BAD)?)?;
    if c.hyperv.as_deref() != Some(bad.as_str()) || c.anchor != stamp(base)? {
        return Err(BUSY.into());
    }
    if !crate::ipc::same_directory(&slot(base, &id)?, prior) {
        return Err(BAD.into());
    }
    checked(base, Some(&id), CONTROLLER)?;
    c.hyperv = Some(id);
    write(base, &c)
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(deny_unknown_fields)]
struct Trial {
    before: Channels,
    candidate: Channels,
    nonce: String,
    version: String,
}
#[derive(Serialize, Deserialize)]
struct Ready {
    nonce: String,
    pid: u32,
    build: String,
}

fn owner(base: &Path) -> Result<Option<File>, String> {
    let path = library(base)?.join("trial.lock");
    assert_no_reparse(&path)?;
    let file = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .map_err(|_| BUSY)?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(fs::TryLockError::WouldBlock) => Ok(None),
        Err(_) => Err(BUSY.into()),
    }
}
pub(super) fn ensure_no_trial(base: &Path) -> Result<(), String> {
    if library(base)?.join(TRIAL).try_exists().map_err(|_| BAD)? {
        Err(RECOVERY.into())
    } else {
        Ok(())
    }
}
pub fn failed_release(base: &Path, version: &str) -> bool {
    read::<Value>(base, FAILED)
        .ok()
        .flatten()
        .is_some_and(|v| v["version"] == version && stamp(base).is_ok_and(|s| v["anchor"] == s))
}
/// Written only by the selected GUI after the first successful status read
/// and after the new Hyper-V manager has published its heartbeat.
pub fn acknowledge(base: &Path, manager: &str) -> Result<(), String> {
    let Some(t) = read::<Trial>(base, TRIAL)? else {
        return Ok(());
    };
    let actual = crate::paths::program_dir()?;
    let build = stamp(&actual)?;
    if t.candidate.desktop.as_ref() != Some(&build)
        || label(&actual)? != manager
        || channels(base)? != t.candidate
    {
        return Ok(());
    }
    save(
        base,
        ACK,
        &Ready {
            nonce: t.nonce,
            pid: std::process::id(),
            build,
        },
    )
}

// A failed trial can only change roles still pointing to that trial.
// A live WSL session keeps its authenticated peer until it becomes idle.
fn restore_choices(c: &mut Channels, t: &Trial, retired: bool) {
    let old = &t.before;
    if c.desktop == t.candidate.desktop {
        c.desktop.clone_from(&old.desktop);
    }
    if c.hyperv == t.candidate.hyperv {
        c.hyperv.clone_from(&old.hyperv);
    }
    if c.wsl == t.candidate.wsl {
        if retired {
            c.wsl.clone_from(&old.wsl)
        } else if c.next_wsl.is_none() {
            c.next_wsl = Some(old.wsl.clone().unwrap_or_else(|| old.anchor.clone()));
        }
    }
}
fn recover(base: &Path, t: &Trial) -> Result<(), String> {
    let mut c = channels(base)?;
    let old = &t.before;
    if stamp(base)? != old.anchor || t.candidate.anchor != old.anchor || !digest(&old.anchor) {
        return Err(BAD.into());
    }
    let id = t
        .candidate
        .desktop
        .as_ref()
        .filter(|id| digest(id))
        .ok_or(BAD)?;
    if t.candidate.wsl.as_ref() != Some(id)
        || t.candidate.hyperv.as_ref() != Some(id)
        || t.candidate.next_wsl.is_some()
    {
        return Err(BAD.into());
    }
    for v in [&old.desktop, &old.hyperv, &old.wsl, &old.next_wsl]
        .into_iter()
        .flatten()
    {
        if !digest(v) {
            return Err(BAD.into());
        }
    }
    if c.desktop == t.candidate.desktop
        || c.hyperv == t.candidate.hyperv
        || c.wsl == t.candidate.wsl
    {
        checked(base, old.desktop.as_deref(), DESKTOP)?;
        checked(base, old.hyperv.as_deref(), CONTROLLER)?;
        checked(base, old.wsl.as_deref(), CONTROLLER)?;
        let retired = c.wsl == t.candidate.wsl
            && checked(base, c.wsl.as_deref(), CONTROLLER)
                .and_then(|exe| switch_pending(&exe))
                .unwrap_or(false);
        restore_choices(&mut c, t, retired);
        write(base, &c)?;
    }
    save(
        base,
        FAILED,
        &json!({"anchor":old.anchor,"version":t.version,"manifest":id}),
    )?;
    remove(base, TRIAL)?;
    remove(base, ACK)?;
    upgrade(
        false,
        "自动升级未通过启动检查，已恢复原选择。使用中的 WSL 等待空闲交接",
    );
    Ok(())
}

fn ready(ack: Option<Ready>, t: &Trial, pid: u32) -> bool {
    ack.is_some_and(|r| r.pid == pid && r.nonce == t.nonce && Some(r.build) == t.candidate.desktop)
}

/// The helper runs outside the installation. Keep the previous package in
/// place, and publish the selection only after the idle gate is held.
pub(in crate::installer) fn automatic(base: &Path, source: &Path) -> Result<String, String> {
    let package = get_package(source, Layout::Source)?;
    let manifest = read_json(&source.join("release.json"))?;
    compatible(&manifest)?;
    if manifest["verification"]["health_api"] != 1 {
        return Err("自动升级需要支持启动确认和回滚的版本。".into());
    }
    if failed_release(base, &package.version) {
        return Err("上一次自动升级已回退，请手动检查该版本。".into());
    }
    let _queue = queue_lock()?;
    let _fleet = environments::guard()?;
    let gate = lock(base)?;
    let _owner = owner(base)?.ok_or(RECOVERY)?;
    ensure_no_trial(base)?;
    let mut before = channels(base)?;
    before.anchor = stamp(base)?;
    if deployment::pending(base)?.is_some()
        || before.next_wsl.is_some()
        || queued(base, &before)?.is_some()
    {
        return Err("正在等待组件交接，请稍后再试。".into());
    }
    check_full_version(base, &package.version)?;
    if !compare_version(
        &package.version,
        &version(&directory(base, before.desktop.as_deref())?)?,
    )?
    .is_gt()
    {
        return Err("自动升级只接受更高版本。".into());
    }
    install(base, &package)?;
    let id = Some(package.digest.clone());
    let candidate = Channels {
        anchor: before.anchor.clone(),
        desktop: id.clone(),
        hyperv: id.clone(),
        wsl: id,
        next_wsl: None,
    };
    let gui = checked(base, candidate.desktop.as_deref(), DESKTOP)?;
    let controller = checked(base, candidate.wsl.as_deref(), CONTROLLER)?;
    let old = checked(base, before.wsl.as_deref(), CONTROLLER)?;
    let t = Trial {
        before,
        candidate,
        nonce: uuid::Uuid::new_v4().simple().to_string(),
        version: package.version.clone(),
    };
    remove(base, ACK)?;
    assert_gui_closed(base)?;
    if !switch_pending(&old)? {
        return Err("WSL 正在工作，已取消本次升级。".into());
    }
    save(base, TRIAL, &t)?;
    let attempt = (|| -> Result<(), String> {
        write(base, &t.candidate)?;
        drop(gate);
        let mut child = Command::new(&gui)
            .arg("--tray")
            .current_dir(base)
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| e.to_string())?;
        let deadline = Instant::now() + Duration::from_secs(55);
        while Instant::now() < deadline {
            if child.try_wait().map_err(|e| e.to_string())?.is_some() {
                return Err("新版桌面提前退出".into());
            }
            if ready(read::<Ready>(base, ACK)?, &t, child.id()) {
                let peer = crate::ipc::RunningController::attach(&controller)?;
                if !peer.request(&json!({"command":"status"}))?["sessions"].is_array() {
                    return Err("WSL 后台未就绪".into());
                }
                if channels(base)? != t.candidate {
                    return Err(BUSY.into());
                }
                return Ok(());
            }
            thread::sleep(Duration::from_millis(250));
        }
        Err("新版桌面或后台未在期限内就绪".into())
    })();
    let _gate = lock(base)?;
    if let Err(err) = attempt {
        recover(base, &t)?;
        return Err(format!("{err}，已恢复原组件选择"));
    }
    remove(base, TRIAL)?;
    let _ = remove(base, ACK);
    let _ = remove(base, FAILED);
    let msg = format!("自动升级到 v{}，桌面和两个后台启动确认通过", t.version);
    upgrade(true, &msg);
    Ok(msg)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn choice(m: &str) -> Channels {
        let id = Some(m.repeat(64));
        Channels {
            anchor: "a".repeat(64),
            desktop: id.clone(),
            hyperv: id.clone(),
            wsl: id,
            next_wsl: None,
        }
    }
    #[test]
    fn rollback_restores_independent_selections_and_defers_only_a_busy_owner() {
        let mut previous = choice("b");
        previous.wsl = Some("d".repeat(64));
        previous.hyperv = Some("e".repeat(64));
        let t = Trial {
            before: previous.clone(),
            candidate: choice("c"),
            nonce: "trial".into(),
            version: "1.0.0".into(),
        };
        let mut c = t.candidate.clone();
        restore_choices(&mut c, &t, true);
        assert_eq!(c, previous);
        let mut c = t.candidate.clone();
        c.desktop = Some("f".repeat(64));
        restore_choices(&mut c, &t, false);
        assert_eq!(c.desktop, Some("f".repeat(64)));
        assert_eq!(c.hyperv, previous.hyperv);
        assert_eq!(c.wsl, t.candidate.wsl);
        assert_eq!(c.next_wsl, previous.wsl);
    }
    #[test]
    fn importer_contention_is_deferred_and_does_not_lose_a_pending_switch() {
        let parent = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let base = parent.join("app");
        fs::create_dir_all(&base).unwrap();
        let held = lock(&base).unwrap();
        assert!(background_lock(&base).unwrap().is_none());
        drop(held);
        assert!(background_lock(&base).unwrap().is_some());
        fs::remove_dir_all(parent).unwrap();
    }
    #[test]
    fn startup_confirmation_is_bound_to_attempt_pid_and_digest() {
        let t = Trial {
            before: choice("b"),
            candidate: choice("c"),
            nonce: "unique".into(),
            version: "1.0.0".into(),
        };
        let ack = |n: &str, pid, id: &str| {
            Some(Ready {
                nonce: n.into(),
                pid,
                build: id.repeat(64),
            })
        };
        assert!(!ready(None, &t, 7));
        assert!(!ready(ack("unique", 7, "b"), &t, 7));
        assert!(!ready(ack("old", 7, "c"), &t, 7));
        assert!(!ready(ack("unique", 6, "c"), &t, 7));
        assert!(ready(ack("unique", 7, "c"), &t, 7));
    }
    #[test]
    fn deferred_choice_cannot_override_new_selection_or_new_installation() {
        let parent = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let base = parent.join("root");
        fs::create_dir_all(&base).unwrap();
        fs::create_dir(library(&base).unwrap()).unwrap();
        fs::write(base.join("release.json"), "initial").unwrap();
        let mut c = choice("a");
        c.anchor = stamp(&base).unwrap();
        let id = "b".repeat(64);
        queue(&base, &c, &id).unwrap();
        assert_eq!(queued(&base, &c).unwrap(), Some(id.clone()));
        let mut replaced = c.clone();
        replaced.hyperv = Some("e".repeat(64));
        assert!(queued(&base, &replaced).unwrap().is_none());
        fs::write(base.join("release.json"), "other").unwrap();
        assert!(queued(&base, &c).unwrap().is_none());
        clear_queue(&base).unwrap();
        fs::remove_dir_all(parent).unwrap();
    }
}
