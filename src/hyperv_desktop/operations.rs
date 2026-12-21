//! Per-user automation and audit records live outside the installation and
//! outside guest profiles. A replacement or a clone never inherits a plan.
use super::{Observation, Phase, Target, catalog};
pub mod patrol;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use windows_sys::Win32::{Foundation::SYSTEMTIME, System::SystemInformation::GetLocalTime};

const DB: &str = "vm_operations_store";
const BAD: &str = "vm_schedule_invalid";
pub const LOG_LIMIT: usize = 10000;

#[derive(Clone, Copy)]
pub struct Clock {
    pub date: u32,
    pub minute: u16,
    pub weekday: u16,
    pub now: u64,
    pub second: u16,
}
impl Clock {
    pub fn read() -> Self {
        let mut t = SYSTEMTIME::default();
        // SAFETY: GetLocalTime fills the entire caller-owned structure.
        unsafe { GetLocalTime(&mut t) };
        Self {
            date: u32::from(t.wYear) * 10000 + u32::from(t.wMonth) * 100 + u32::from(t.wDay),
            minute: t.wHour * 60 + t.wMinute,
            weekday: t.wDayOfWeek,
            second: t.wSecond,
            now: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs(),
        }
    }
    pub fn label(self) -> String {
        format!(
            "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
            self.date / 10000,
            self.date / 100 % 100,
            self.date % 100,
            self.minute / 60,
            self.minute % 60,
            self.second
        )
    }
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default, deny_unknown_fields)]
pub struct Plan {
    pub startup: bool,
    pub local: bool,
    pub retries: u8,
    pub start: Option<u16>,
    pub stop: Option<u16>,
    pub backup: Option<Backup>,
}

#[derive(Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Backup {
    pub folder: PathBuf,
    pub minute: u16,
    pub weekday: Option<u16>,
    pub keep: u8,
}

impl Plan {
    pub fn enabled(&self) -> bool {
        self.startup
            || self.retries > 0
            || self.start.is_some()
            || self.stop.is_some()
            || self.backup.is_some()
    }
    pub fn validate(&self) -> Result<(), String> {
        if self.retries > 5
            || (self.start.is_some() && self.start == self.stop)
            || self.start.into_iter().chain(self.stop).any(|n| n >= 1440)
        {
            return Err(BAD.into());
        }
        if let Some(b) = &self.backup {
            if b.minute >= 1440 || b.weekday.is_some_and(|w| w > 6) || !(1..=30).contains(&b.keep) {
                return Err(BAD.into());
            }
            if !b.folder.is_absolute()
                || b.folder
                    .to_string_lossy()
                    .split(['\\', '/'])
                    .any(|s| matches!(s, "." | ".."))
            {
                return Err("vm_backup_location".into());
            }
        }
        Ok(())
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct State {
    pub launch: String,
    pub started: u32,
    pub stopped: u32,
    pub due: u32,
    pub archived: u32,
    pub next_backup: u64,
    pub attempts: u8,
    pub watch: Option<Watch>,
    pub last: String,
    pub last_backup: Option<PathBuf>,
}
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Watch {
    #[serde(default)]
    pub previous_stop: bool,
    pub run: String,
    pub local: bool,
    pub since: u64,
    pub after: u64,
    pub attempts: u8,
}
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Task {
    Start(bool),
    Stop,
    Reconnect(bool),
    Backup,
}
impl Task {
    pub fn name(self) -> &'static str {
        match self {
            Task::Start(true) => "自动本地启动",
            Task::Start(false) => "自动启动接管",
            Task::Stop => "定时关机",
            Task::Reconnect(true) => "恢复本地启动",
            Task::Reconnect(false) => "自动恢复接管",
            Task::Backup => "定时备份",
        }
    }
    pub fn group(self) -> &'static str {
        if self == Task::Backup {
            "备份"
        } else {
            "计划"
        }
    }
}

// One occurrence per local calendar day, including when a clock rolls back.
// A missed power operation is never replayed hours later. Cold copies may
// wait across days, and multiple missed backups coalesce into one.
pub fn decide(
    p: &Plan,
    s: &mut State,
    clock: Clock,
    launch: &str,
    obs: &Observation,
    run: &str,
    stopped: bool,
) -> Option<Task> {
    let new_launch = s.launch != launch;
    s.launch = launch.into();
    if let Some(b) = &p.backup
        && clock.date > s.archived
        && clock.minute >= b.minute
        && b.weekday.is_none_or(|w| clock.weekday == w)
        && s.due == 0
    {
        s.due = clock.date;
        s.attempts = 0;
        s.next_backup = 0;
    }
    let active = matches!(obs.phase, Phase::Active | Phase::Local);
    if p.stop == Some(clock.minute) && clock.date > s.stopped {
        s.stopped = clock.date;
        s.watch = None;
        if active {
            return Some(Task::Stop);
        }
    }
    let daily = p.start == Some(clock.minute) && clock.date > s.started;
    if daily {
        s.started = clock.date
    }
    let boot = (new_launch && p.startup || daily)
        && !(s.stopped == clock.date && p.stop == Some(clock.minute));
    if active && p.retries > 0 && !stopped {
        if let Some(w) = &mut s.watch
            && w.run == run
        {
            if clock.now.saturating_sub(w.since) >= 180 {
                w.attempts = 0;
            }
            w.after = 0;
        } else {
            s.watch = Some(Watch {
                previous_stop: false,
                run: run.into(),
                local: obs.phase == Phase::Local,
                since: clock.now,
                after: 0,
                attempts: 0,
            });
        }
    }
    if s.watch
        .as_ref()
        .is_some_and(|w| w.run != run || (stopped && !w.previous_stop) || p.retries == 0)
    {
        s.watch = None;
    }
    if boot && matches!(obs.phase, Phase::Idle | Phase::Recover) {
        s.watch = None;
        return Some(Task::Start(p.local));
    }
    if let Some(w) = &mut s.watch
        && matches!(obs.phase, Phase::Recover | Phase::Idle)
    {
        if w.attempts >= p.retries {
            s.watch = None;
            s.last = "已达到自动恢复上限，请手动检查".into();
        } else if w.after == 0 {
            let delay = [15, 30, 60, 120, 300][w.attempts as usize];
            w.after = clock.now + delay;
            s.last = format!("异常中断，{delay} 秒后尝试恢复（第 {} 次）", w.attempts + 1);
        } else if clock.now >= w.after {
            w.attempts += 1;
            w.after = 0;
            return Some(Task::Reconnect(w.local));
        }
    }
    if s.due > 0
        && obs.phase == Phase::Idle
        && s.watch.as_ref().is_none_or(|w| w.after == 0)
        && clock.now >= s.next_backup
    {
        return Some(Task::Backup);
    }
    None
}

pub struct Saved {
    pub revision: u64,
    pub plan: Plan,
    pub state: State,
}

#[derive(Clone)]
pub struct Log {
    pub id: String,
    pub name: String,
    pub run: String,
    pub time: String,
    pub group: String,
    pub level: String,
    pub text: String,
}
impl Log {
    pub fn line(&self) -> String {
        format!(
            "{}  [{}]  {}  {}  {}  {}",
            self.time, self.level, self.name, self.group, self.text, self.run
        )
    }
    pub fn matches(
        &self,
        id: Option<&str>,
        group: Option<&str>,
        level: Option<&str>,
        query: &str,
    ) -> bool {
        id.is_none_or(|s| s == self.id)
            && group.is_none_or(|s| s == self.group)
            && level.is_none_or(|s| s == self.level)
            && (query.is_empty()
                || self.line().to_lowercase().contains(&query.to_lowercase())
                || self.id.contains(query))
    }
}

pub fn export(path: &Path, rows: &[&Log]) -> Result<(), String> {
    let mut f = fs::File::create_new(path).map_err(|_| "vm_log_export")?;
    for r in rows {
        writeln!(f, "{}  {}", r.line(), r.id).map_err(|_| "vm_log_export")?;
    }
    f.sync_all().map_err(|_| "vm_log_export".into())
}

pub struct Store(Connection);
fn db<T>(r: rusqlite::Result<T>) -> Result<T, String> {
    r.map_err(|_| DB.to_string())
}
impl Store {
    pub fn open() -> Result<Self, String> {
        let dir = super::directory()?;
        fs::create_dir_all(&dir).map_err(|_| DB)?;
        let path = dir.join("operations.sqlite");
        catalog::check_location(&path)?;
        Self::init(db(Connection::open(path))?)
    }
    fn init(c: Connection) -> Result<Self, String> {
        db(c.busy_timeout(Duration::from_millis(400)))?;
        db(c.execute_batch("CREATE TABLE IF NOT EXISTS plans(
            vm TEXT PRIMARY KEY, rev INTEGER NOT NULL, enabled INTEGER NOT NULL,
            plan TEXT NOT NULL,state TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS events(
              n INTEGER PRIMARY KEY AUTOINCREMENT,vm TEXT NOT NULL,name TEXT NOT NULL,run TEXT NOT NULL,stamp TEXT NOT NULL,
              category TEXT NOT NULL,level TEXT NOT NULL,message TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS patrol(
              singleton INTEGER PRIMARY KEY CHECK(singleton=1),snapshot TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS archives(
              n INTEGER PRIMARY KEY AUTOINCREMENT,vm TEXT NOT NULL,folder TEXT NOT NULL UNIQUE,digest TEXT NOT NULL);"))?;
        Ok(Self(c))
    }
    pub fn enabled(&self) -> Result<Vec<String>, String> {
        let mut q = db(self
            .0
            .prepare("SELECT vm FROM plans WHERE enabled=1 ORDER BY vm"))?;
        db(db(q.query_map([], |r| r.get(0)))?.collect())
    }
    // Read-only preview keeps a tray with idle plans from starting a new
    // process on every poll. The command re-evaluates under the queue lock.
    pub fn pending(&self, launch: &str) -> Result<(Vec<String>, bool), String> {
        let ids = self.enabled()?;
        if ids.is_empty() {
            return Ok((ids, false));
        }
        let now = Clock::read();
        for e in catalog::catalog()? {
            if !ids.contains(&e.target.vm_id) {
                continue;
            }
            let Ok(o) = e.target.observe() else { continue };
            let Some(run) = o.run.as_deref() else {
                continue;
            };
            let saved = self.read(&e.target.vm_id)?;
            let mut next = saved.state.clone();
            let stopped = e
                .target
                .root
                .join(format!("{run}.stop"))
                .try_exists()
                .map_err(|_| "vm_state_unavailable")?;
            if decide(&saved.plan, &mut next, now, launch, &o, run, stopped).is_some()
                || next != saved.state
            {
                return Ok((ids, true));
            }
        }
        Ok((ids, false))
    }
    pub fn read(&self, id: &str) -> Result<Saved, String> {
        let row: Option<(u64, String, String)> = db(self
            .0
            .query_row("SELECT rev,plan,state FROM plans WHERE vm=?1", [id], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })
            .optional())?;
        let Some((revision, p, s)) = row else {
            return Ok(Saved {
                revision: 0,
                plan: Plan::default(),
                state: State::default(),
            });
        };
        let plan: Plan = serde_json::from_str(&p).map_err(|_| BAD)?;
        plan.validate()?;
        Ok(Saved {
            revision,
            plan,
            state: serde_json::from_str(&s).map_err(|_| DB)?,
        })
    }
    pub fn configure(
        &self,
        entry: &catalog::Entry,
        run: &str,
        rev: u64,
        plan: &Plan,
        launch: &str,
    ) -> Result<(), String> {
        let t = &entry.target;
        let _guard = queue_lock()?;
        if t.registered()?.spec != entry.spec {
            return Err("vm_identity_changed".into());
        }
        let obs = t.observe()?;
        if obs.run.as_deref() != Some(run)
            || !matches!(
                obs.phase,
                super::Phase::Idle | super::Phase::Active | super::Phase::Local
            )
        {
            return Err("vm_session_changed".into());
        }
        plan.validate()?;
        if (plan.startup || plan.start.is_some()) && !plan.local && !obs.proxy_ready {
            return Err("vm_proxy_missing".into());
        }
        if let Some(b) = &plan.backup {
            catalog::check_location(&b.folder)?;
            if !b.folder.is_dir() {
                return Err("vm_backup_location".into());
            }
            let dest = canonical(&b.folder)?;
            if dest.starts_with(canonical(&super::directory()?)?)
                || dest.starts_with(canonical(&crate::paths::data_dir()?)?)
                || catalog::catalog()?
                    .iter()
                    .any(|e| canonical(&e.target.root).is_ok_and(|p| dest.starts_with(p)))
            {
                return Err("vm_backup_location".into());
            }
        }
        let old = self.read(&t.vm_id)?;
        if old.revision != rev {
            return Err("vm_settings_stale".into());
        }
        let mut s = old.state;
        let clock = Clock::read();
        s.launch = launch.into();
        if old.plan.backup != plan.backup {
            s.due = 0;
            s.attempts = 0;
            s.next_backup = 0;
            s.archived = if plan
                .backup
                .as_ref()
                .is_some_and(|b| b.minute < clock.minute)
            {
                clock.date
            } else {
                0
            };
        }
        if old.plan.start != plan.start {
            s.started = 0
        }
        if old.plan.stop != plan.stop {
            s.stopped = 0
        }
        if plan.retries == 0 {
            s.watch = None
        }
        if plan.retries > 0 && matches!(obs.phase, super::Phase::Active | super::Phase::Local) {
            s.watch = Some(Watch {
                previous_stop: false,
                run: run.into(),
                local: obs.phase == super::Phase::Local,
                since: clock.now,
                after: 0,
                attempts: 0,
            });
        }
        s.last = if plan.enabled() {
            "已保存自动任务"
        } else {
            "已关闭自动任务"
        }
        .into();
        self.save(&t.vm_id, rev, plan, &s)?;
        self.log(entry, run, "计划", "信息", &s.last)
    }
    fn save(&self, id: &str, rev: u64, plan: &Plan, s: &State) -> Result<(), String> {
        let serialized = serde_json::to_string(plan).map_err(|_| DB)?;
        let state = serde_json::to_string(s).map_err(|_| DB)?;
        let changed = if rev == 0 {
            db(self.0.execute(
                "INSERT OR IGNORE INTO plans VALUES(?1,1,?2,?3,?4)",
                params![id, plan.enabled(), serialized, state],
            ))?
        } else {
            db(self.0.execute(
                "UPDATE plans SET rev=rev+1,enabled=?2,plan=?3,state=?4 WHERE vm=?1 AND rev=?5",
                params![id, plan.enabled(), serialized, state, rev],
            ))?
        };
        if changed != 1 {
            return Err("vm_settings_stale".into());
        }
        Ok(())
    }
    pub fn update(&self, id: &str, revision: u64, s: &State) -> Result<(), String> {
        let state = serde_json::to_string(s).map_err(|_| DB)?;
        if db(self.0.execute(
            "UPDATE plans SET state=?3 WHERE vm=?1 AND rev=?2",
            params![id, revision, state],
        ))? != 1
        {
            return Err("vm_settings_stale".into());
        }
        Ok(())
    }
    pub fn forget(&self, t: &Target) -> Result<(), String> {
        db(self.0.execute("DELETE FROM plans WHERE vm=?1", [&t.vm_id]))?;
        db(self
            .0
            .execute("DELETE FROM archives WHERE vm=?1", [&t.vm_id]))?;
        Ok(())
    }
    pub fn log(
        &self,
        e: &catalog::Entry,
        run: &str,
        group: &str,
        level: &str,
        text: &str,
    ) -> Result<(), String> {
        self.append(&e.target.vm_id, &e.spec.name, run, group, level, text)
    }
    pub(crate) fn append(
        &self,
        id: &str,
        name: &str,
        run: &str,
        group: &str,
        level: &str,
        text: &str,
    ) -> Result<(), String> {
        let stamp = Clock::read().label();
        db(self.0.execute("INSERT INTO events(vm,name,run,stamp,category,level,message) VALUES(?1,?2,?3,?4,?5,?6,?7)",
            params![id,name,run,stamp,group,level,text]))?;
        db(self.0.execute(
            "DELETE FROM events WHERE n<=?1",
            [self.0.last_insert_rowid() - LOG_LIMIT as i64],
        ))?;
        Ok(())
    }
    pub fn history(&self) -> Result<Vec<Log>, String> {
        let mut q = db(self.0.prepare(
            "SELECT vm,name,run,stamp,category,level,message FROM events ORDER BY n DESC LIMIT ?1",
        ))?;
        db(db(q.query_map([LOG_LIMIT as i64], |r| {
            let mut row = Log {
                id: r.get(0)?,
                name: r.get(1)?,
                run: r.get(2)?,
                time: r.get(3)?,
                group: r.get(4)?,
                level: r.get(5)?,
                text: r.get(6)?,
            };
            // Older owners emitted these messages only on process exit.
            // Preserve the original rows, but present the right lifecycle event.
            if row.group == "会话" && row.level == "信息" {
                match row.text.as_str() {
                    "启动接管完成" => row.text = "接管会话已结束".into(),
                    "本地启动完成" => row.text = "本地会话已结束".into(),
                    _ => {}
                }
            }
            Ok(row)
        }))?
        .collect())
    }
    pub fn remember(&self, id: &str, path: &Path, digest: &str) -> Result<(), String> {
        db(self.0.execute(
            "INSERT INTO archives(vm,folder,digest) VALUES(?1,?2,?3)",
            params![id, path.to_str().ok_or(DB)?, digest],
        ))?;
        Ok(())
    }
    pub fn archives(&self, id: &str) -> Result<Vec<(PathBuf, String)>, String> {
        let mut q = db(self
            .0
            .prepare("SELECT folder,digest FROM archives WHERE vm=?1 ORDER BY n DESC"))?;
        db(db(q.query_map([id], |r| {
            Ok((PathBuf::from(r.get::<_, String>(0)?), r.get(1)?))
        }))?
        .collect())
    }
    pub fn retired(&self, id: &str, path: &Path) -> Result<(), String> {
        db(self.0.execute(
            "DELETE FROM archives WHERE vm=?1 AND folder=?2",
            params![id, path.to_str().ok_or(DB)?],
        ))?;
        Ok(())
    }
}

fn canonical(p: &Path) -> Result<PathBuf, String> {
    fs::canonicalize(p)
        .map(|v| PathBuf::from(v.to_string_lossy().to_lowercase()))
        .map_err(|_| "vm_backup_location".into())
}

pub fn queue_lock() -> Result<fs::File, String> {
    let pool = catalog::pool()?;
    catalog::check_location(&pool)?;
    let f = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(pool.join("batch.lock"))
        .map_err(|_| DB)?;
    f.try_lock().map_err(|_| "vm_batch_busy")?;
    Ok(f)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn plans_are_scoped_and_an_old_editor_cannot_replace_a_newer_revision() {
        let db = Store::init(Connection::open_in_memory().unwrap()).unwrap();
        let p = Plan {
            startup: true,
            ..Default::default()
        };
        db.save("a", 0, &p, &State::default()).unwrap();
        assert!(
            db.save("a", 0, &Plan::default(), &State::default())
                .is_err()
        );
        let a = db.read("a").unwrap();
        assert!(a.plan.startup);
        assert!(!db.read("b").unwrap().plan.enabled());
        db.save("a", a.revision, &Plan::default(), &a.state)
            .unwrap();
        assert!(db.update("a", a.revision, &a.state).is_err());
        assert!(db.enabled().unwrap().is_empty());
    }
    #[test]
    fn rejects_invalid_time_or_unbounded_retries() {
        for p in [
            Plan {
                start: Some(100),
                stop: Some(100),
                ..Default::default()
            },
            Plan {
                start: Some(1440),
                ..Default::default()
            },
            Plan {
                retries: 6,
                ..Default::default()
            },
        ] {
            assert!(p.validate().is_err())
        }
    }
    #[test]
    fn old_exit_events_are_labeled_as_shutdown_only_in_the_session_group() {
        let db = Store::init(Connection::open_in_memory().unwrap()).unwrap();
        let e = catalog::Entry::legacy(Target {
            vm_id: "fixture".into(),
            root: "unused".into(),
        });
        for (group, text) in [
            ("会话", "启动接管完成"),
            ("会话", "本地启动完成"),
            ("计划", "自动启动接管完成"),
        ] {
            db.log(&e, "123456abcdef", group, "信息", text).unwrap();
        }
        let rows = db.history().unwrap();
        assert_eq!(rows[0].text, "自动启动接管完成");
        assert_eq!(rows[1].text, "本地会话已结束");
        assert_eq!(rows[2].text, "接管会话已结束");
    }
    #[test]
    fn audit_keeps_original_vm_after_removal_and_never_overwrites_exports() {
        let db = Store::init(Connection::open_in_memory().unwrap()).unwrap();
        let e = catalog::Entry::legacy(Target {
            vm_id: "fixture".into(),
            root: "unused".into(),
        });
        db.log(&e, "123456abcdef", "网络", "警告", "DNS 未通过")
            .unwrap();
        db.forget(&e.target).unwrap();
        let rows = db.history().unwrap();
        assert!(rows[0].matches(Some("fixture"), Some("网络"), Some("警告"), "dns"));
        assert!(!rows[0].matches(Some("other"), None, None, ""));
        let path = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        export(&path, &[&rows[0]]).unwrap();
        assert!(export(&path, &[]).is_err());
        assert!(fs::read_to_string(&path).unwrap().contains("DNS 未通过"));
        fs::remove_file(path).unwrap();
    }
}
