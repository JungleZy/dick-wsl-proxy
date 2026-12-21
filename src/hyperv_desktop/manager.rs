//! User-session scheduler. The UI is a client, never a second task runner.
//! The lifetime lock is authoritative; a heartbeat is only descriptive.
use super::{
    catalog, directory,
    operations::{Clock, Store, patrol},
};
use crate::{installer::components, paths};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    fs::{self, File},
    io::{BufRead, BufReader, Write},
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};
use windows_sys::Win32::System::Threading::{CREATE_BREAKAWAY_FROM_JOB, CREATE_NO_WINDOW};

const IO: &str = "vm_manager_io";
const BUSY: &str = "vm_manager_busy";
const FOREIGN: &str = "vm_manager_foreign";
const LOCK: &str = "manager.lock";
const PAUSE: &str = "manager-hold.lock";
const STATUS: &str = "manager.json";
const STOP: &str = "manager-stop.json";
const SWITCH: &str = "manager-switch.lock";
const SCAN: &str = "patrol-now.json";
const POLL: Duration = Duration::from_secs(3);

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Status {
    pub root: PathBuf,
    pub launch: String,
    pub instance: String,
    pub pid: u32,
    pub heartbeat: u64,
    pub build: String,
    pub paused: bool,
    pub current: Option<String>,
    pub error: Option<String>,
    pub last: Option<(u64, bool, String)>,
}

fn guard(dir: &Path, name: &str) -> Result<Option<File>, String> {
    let path = dir.join(name);
    if path.is_symlink() {
        return Err(IO.into());
    }
    let f = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .map_err(|_| IO)?;
    match f.try_lock() {
        Ok(()) => Ok(Some(f)),
        Err(fs::TryLockError::WouldBlock) => Ok(None),
        Err(_) => Err(IO.into()),
    }
}
fn folder() -> Result<PathBuf, String> {
    let dir = directory()?;
    fs::create_dir_all(&dir).map_err(|_| IO)?;
    crate::installer::assert_no_reparse(&dir)?;
    Ok(dir)
}
pub fn pause() -> Result<File, String> {
    guard(&folder()?, PAUSE)?.ok_or_else(|| BUSY.to_owned())
}
fn put(dir: &Path, name: &str, data: &impl Serialize) -> Result<(), String> {
    let path = dir.join(format!("{}.tmp", uuid::Uuid::new_v4()));
    let mut f = File::create_new(&path).map_err(|_| IO)?;
    serde_json::to_writer(&mut f, data).map_err(|_| IO)?;
    f.flush().map_err(|_| IO)?;
    drop(f);
    fs::rename(&path, dir.join(name)).map_err(|_| IO.into())
}
fn get(dir: &Path) -> Result<Status, String> {
    serde_json::from_slice(&fs::read(dir.join(STATUS)).map_err(|_| IO)?).map_err(|_| IO.into())
}

fn spawn(exe: &Path, resume: Option<&str>) -> Result<Child, String> {
    let mut cmd = Command::new(exe);
    cmd.current_dir(exe.parent().ok_or(IO)?)
        .arg("hyperv")
        .arg("--root")
        .arg(catalog::pool()?)
        .arg("manager")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(launch) = resume {
        cmd.args(["--resume", launch]);
    }
    let child = cmd
        .creation_flags(CREATE_NO_WINDOW | CREATE_BREAKAWAY_FROM_JOB)
        .spawn()
        .or_else(|e| {
            if e.raw_os_error() == Some(5) {
                cmd.creation_flags(CREATE_NO_WINDOW).spawn()
            } else {
                Err(e)
            }
        })
        .map_err(|_| IO)?;
    Ok(child)
}

fn valid(s: &Status, base: &Path, now: u64) -> Result<(), String> {
    if s.root != base && !crate::ipc::same_directory(&s.root, base) {
        return Err(FOREIGN.into());
    }
    if s.pid == 0 || s.launch.is_empty() || s.instance.is_empty() || now.abs_diff(s.heartbeat) > 20
    {
        return Err("vm_manager_timeout".into());
    }
    Ok(())
}
pub fn inspect() -> Result<Option<Status>, String> {
    let dir = folder()?;
    if guard(&dir, LOCK)?.is_some() {
        return Ok(None);
    }
    let state = get(&dir)?;
    valid(&state, &paths::data_dir()?, Clock::read().now)?;
    Ok(Some(state))
}
/// Invoked on a desktop worker. Reopening a window must never change the
/// launch generation nor replay the user's startup policy.
pub fn ensure() -> Result<Status, String> {
    if let Some(s) = inspect()? {
        return Ok(s);
    }
    let dir = folder()?;
    if guard(&dir, SWITCH)?.is_none() {
        for _ in 0..60 {
            thread::sleep(Duration::from_millis(100));
            if let Ok(Some(s)) = inspect() {
                return Ok(s);
            }
        }
        return Err(BUSY.into());
    }
    let prior = get(&dir).ok().map(|s| s.instance);
    let image = components::manager_image(&paths::data_dir()?)?;
    drop(spawn(&image, None)?);
    for _ in 0..120 {
        thread::sleep(Duration::from_millis(100));
        if let Ok(Some(s)) = inspect()
            && Some(&s.instance) != prior.as_ref()
        {
            return Ok(s);
        }
    }
    Err("vm_manager_timeout".into())
}

pub fn shutdown() -> Result<(), String> {
    let dir = folder()?;
    let Some(s) = inspect()? else { return Ok(()) };
    if s.current.is_some() {
        return Err(BUSY.into());
    }
    put(&dir, STOP, &s.instance)?;
    for _ in 0..50 {
        thread::sleep(Duration::from_millis(100));
        if guard(&dir, LOCK)?.is_some() {
            return Ok(());
        }
    }
    Err(BUSY.into())
}

enum Event {
    Begin(String),
    End(bool, String),
    Done(Result<(), String>),
}
fn dispatch(image: PathBuf, launch: String, tx: &mpsc::Sender<Event>) -> Result<(), String> {
    let mut child = Command::new(image)
        .args(["hyperv", "--root"])
        .arg(catalog::pool()?)
        .args(["scheduled", "--launch", &launch])
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|_| IO)?;
    let mut done = false;
    let mut err = None;
    if let Some(out) = child.stdout.take() {
        for line in BufReader::new(out).lines().map_while(Result::ok) {
            let Ok(v) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            let r = &v["result"];
            match v["step"].as_str() {
                Some("scheduled_begin") => {
                    let _ = tx.send(Event::Begin(format!(
                        "{} · {}",
                        r["name"].as_str().unwrap_or(""),
                        r["action"].as_str().unwrap_or("")
                    )));
                }
                Some("scheduled_result") => {
                    let _ = tx.send(Event::End(
                        r["ok"] == true,
                        r["status"].as_str().unwrap_or_default().to_owned(),
                    ));
                }
                Some("schedule_complete") => done = true,
                _ if v["code"] == "hyperv" => err = v["message"].as_str().map(str::to_owned),
                _ => {}
            }
        }
    }
    if child.wait().is_ok_and(|v| v.success()) && done || err.as_deref() == Some("vm_batch_busy") {
        Ok(())
    } else {
        Err(err.unwrap_or_else(|| IO.into()))
    }
}

fn tick(dir: &Path, s: &mut Status) -> Result<(), String> {
    let (tx, rx) = mpsc::channel();
    let image = components::hyperv(&s.root)?;
    let launch = s.launch.clone();
    thread::spawn(move || {
        let result = dispatch(image, launch, &tx);
        let _ = tx.send(Event::Done(result));
    });
    loop {
        match rx.recv_timeout(POLL) {
            Ok(Event::Begin(title)) => s.current = Some(title),
            Ok(Event::End(ok, text)) => {
                let title = s.current.take().unwrap_or_default();
                s.last = Some((Clock::read().now, ok, format!("{title} · {text}")));
            }
            Ok(Event::Done(result)) => {
                s.current = None;
                return result;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(_) => {
                s.current = None;
                return Err(IO.into());
            }
        }
        s.heartbeat = Clock::read().now;
        let _ = put(dir, STATUS, s);
    }
}

fn stopping(dir: &Path, instance: &str) -> bool {
    fs::read(dir.join(STOP))
        .ok()
        .and_then(|b| serde_json::from_slice::<String>(&b).ok())
        .as_deref()
        == Some(instance)
}

pub fn request_patrol() -> Result<(), String> {
    let s = inspect()?.ok_or(IO)?;
    put(&folder()?, SCAN, &s.instance)
}
pub fn switching() -> bool {
    folder()
        .and_then(|dir| guard(&dir, SWITCH))
        .is_ok_and(|file| file.is_none())
}
fn start_patrol(dir: PathBuf, instance: String) {
    thread::spawn(move || {
        let mut next = Instant::now();
        let mut error = false;
        loop {
            if get(&dir).is_ok_and(|s| s.instance != instance) {
                break;
            }
            let force = dir.join(SCAN);
            if Instant::now() >= next || force.is_file() {
                if let Ok(Some(_guard)) = guard(&dir, "patrol.lock") {
                    let _ = fs::remove_file(&force);
                    match patrol::tick() {
                        Ok(()) => error = false,
                        Err(_) => {
                            if !error {
                                patrol::notify("健康巡检未能保存结果，请检查数据库和磁盘空间");
                            }
                            error = true;
                        }
                    }
                }
                next = Instant::now() + Duration::from_secs(5);
            }
            thread::sleep(Duration::from_millis(500));
        }
    });
}

fn cycle(dir: &Path, s: &mut Status) -> Result<Option<PathBuf>, String> {
    if guard(dir, PAUSE)?.is_none() {
        s.paused = true;
        return Ok(None);
    }
    s.paused = false;
    components::activate_queued(&s.root)?;
    let image = components::hyperv(&s.root)?;
    let full_upgrade = image.parent() == Some(s.root.as_path())
        && s.root.join("release.json").is_file()
        && components::label(&s.root)? != s.build;
    if full_upgrade
        || (image.parent() != Some(s.root.as_path())
            && image.parent() != Some(paths::program_dir()?.as_path()))
    {
        // Pass the same startup token across a component change. The new
        // process must acquire our lock before dispatching anything.
        let replacement = if full_upgrade {
            components::manager_image(&s.root)?
        } else {
            image
        };
        return Ok(Some(replacement));
    }
    if dir.join("operations.sqlite").try_exists().map_err(|_| IO)?
        && Store::open()?.pending(&s.launch)?.1
    {
        tick(dir, s)?;
    }
    if guard(dir, PAUSE)?.is_some() && !stopping(dir, &s.instance) {
        components::activate_idle(&s.root)?;
    }
    Ok(None)
}

// Keep the prior process available until two distinct heartbeats come from
// the expected child. Never terminate a VM or a process found by name.
fn ready(dir: &Path, old: &Status, child: &mut Child, image: &Path) -> bool {
    let Some(expected) = image.parent().and_then(|p| components::label(p).ok()) else {
        return false;
    };
    let mut seen = None;
    let until = Instant::now() + Duration::from_secs(18);
    while Instant::now() < until {
        if !matches!(child.try_wait(), Ok(None)) {
            return false;
        }
        if let Ok(s) = get(dir)
            && s.pid == child.id()
            && s.instance != old.instance
            && s.launch == old.launch
            && s.build == expected
            && s.error.is_none()
            && valid(&s, &old.root, Clock::read().now).is_ok()
        {
            if seen.is_some_and(|t| s.heartbeat > t) {
                return true;
            }
            seen = Some(s.heartbeat);
        }
        thread::sleep(Duration::from_millis(150));
    }
    false
}

pub fn run(resume: Option<&str>) -> Result<(), String> {
    if resume.is_some_and(|id| uuid::Uuid::parse_str(id).is_err()) {
        return Err(IO.into());
    }
    let dir = folder()?;
    let start = Instant::now();
    let mut owner = loop {
        if let Some(file) = guard(&dir, LOCK)? {
            break file;
        }
        if resume.is_none() || start.elapsed() > Duration::from_secs(8) {
            return Err(BUSY.into());
        }
        thread::sleep(Duration::from_millis(100));
    };
    let instance = uuid::Uuid::new_v4().simple().to_string();
    let base = paths::data_dir()?;
    let program = paths::program_dir()?;
    let build = if program.join("release.json").is_file() {
        components::label(&program)?
    } else {
        format!("v{} · 开发版", env!("CARGO_PKG_VERSION"))
    };
    let mut state = Status {
        root: base,
        launch: resume.unwrap_or(&instance).to_owned(),
        instance,
        pid: std::process::id(),
        build,
        ..Default::default()
    };
    state.heartbeat = Clock::read().now;
    put(&dir, STATUS, &state)?;
    start_patrol(dir.clone(), state.instance.clone());
    let mut due = Instant::now();
    loop {
        if stopping(&dir, &state.instance) {
            return Ok(());
        }
        if Instant::now() >= due {
            state.heartbeat = Clock::read().now;
            put(&dir, STATUS, &state)?;
            match cycle(&dir, &mut state) {
                Ok(Some(path)) => {
                    let Some(_switch) = guard(&dir, SWITCH)? else {
                        thread::sleep(Duration::from_millis(300));
                        continue;
                    };
                    let mut child = spawn(&path, Some(&state.launch));
                    drop(owner);
                    if child.as_mut().is_ok_and(|c| ready(&dir, &state, c, &path)) {
                        patrol::upgrade(
                            true,
                            &format!(
                                "Hyper-V 后台已切换到 {}",
                                components::label(path.parent().ok_or(IO)?)?
                            ),
                        );
                        return Ok(());
                    }
                    let result = components::rollback_hyperv(&state.root, &program, &path);
                    patrol::upgrade(
                        false,
                        if result.is_ok() {
                            "Hyper-V 新后台启动失败，已回滚到原版本"
                        } else {
                            "Hyper-V 启动失败，版本记录有变化，请检查组件"
                        },
                    );
                    result?;
                    let Some(held) = guard(&dir, LOCK)? else {
                        return Ok(());
                    };
                    owner = held;
                    state.instance = uuid::Uuid::new_v4().simple().to_string();
                    state.error = None;
                    put(&dir, STATUS, &state)?;
                    start_patrol(dir.clone(), state.instance.clone());
                }
                Ok(None) => state.error = None,
                Err(e) => {
                    if state.error.as_ref() != Some(&e)
                        && let Ok(db) = Store::open()
                    {
                        let _ = db.append("", "后台", "", "管理", "错误", "后台调度失败，正在重试");
                    }
                    state.error = Some(e)
                }
            }
            state.heartbeat = Clock::read().now;
            put(&dir, STATUS, &state)?;
            due = Instant::now() + POLL;
        }
        thread::sleep(Duration::from_millis(300));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn launcher_path_case_does_not_create_a_foreign_manager() {
        let dir = std::env::temp_dir().join(format!("WplCase-{}", uuid::Uuid::new_v4()));
        let alias = dir.with_file_name(dir.file_name().unwrap().to_string_lossy().to_lowercase());
        fs::create_dir(&dir).unwrap();
        let s = Status {
            root: dir.clone(),
            instance: "first".into(),
            launch: "first".into(),
            pid: 7,
            heartbeat: 41,
            ..Default::default()
        };
        assert!(valid(&s, &alias, 42).is_ok());
        assert!(valid(&s, dir.parent().unwrap(), 42).is_err());
        fs::remove_dir(dir).unwrap();
    }
    #[test]
    fn editing_suspends_dispatch_without_releasing_lifetime_lock() {
        let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        fs::create_dir(&dir).unwrap();
        let owner = guard(&dir, LOCK).unwrap().unwrap();
        let hold = guard(&dir, PAUSE).unwrap().unwrap();
        let mut s = Status {
            root: dir.join("test"),
            launch: "original".into(),
            ..Default::default()
        };
        assert!(cycle(&dir, &mut s).unwrap().is_none());
        assert!(s.paused);
        assert_eq!(s.launch, "original");
        assert!(guard(&dir, LOCK).unwrap().is_none());
        drop(hold);
        assert!(guard(&dir, PAUSE).unwrap().is_some());
        drop(owner);
        fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn lifetime_lock_survives_desktop_and_stale_shutdown_is_ignored() {
        let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        fs::create_dir(&dir).unwrap();
        let lock = guard(&dir, LOCK).unwrap().unwrap();
        assert!(guard(&dir, LOCK).unwrap().is_none());
        assert!(guard(&dir, PAUSE).unwrap().is_some());
        put(&dir, STOP, &"old").unwrap();
        assert!(!stopping(&dir, "new"));
        assert!(stopping(&dir, "old"));
        drop(lock);
        assert!(guard(&dir, LOCK).unwrap().is_some());
        fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn health_is_bound_to_installation_and_live_heartbeat() {
        let base = Path::new(r"D:\Lab");
        let s = Status {
            pid: 4,
            instance: "token".into(),
            launch: "one".into(),
            heartbeat: 10,
            root: base.into(),
            ..Default::default()
        };
        assert!(valid(&s, base, 11).is_ok());
        assert!(valid(&s, base, 31).is_err());
        assert!(valid(&s, Path::new(r"D:\Other"), 11).is_err());
    }
}
