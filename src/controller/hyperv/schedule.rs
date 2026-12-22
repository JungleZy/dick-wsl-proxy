//! A desktop tick owns the same queue as a reviewed batch. All mutations
//! still use the ordinary ID- and run-guarded controllers and their locks.
use super::{
    Action, Args, Target, Value, batch,
    desktop::{
        self, Observation, Phase,
        catalog::{self, Entry},
        operations::{self, Clock, Plan, State, Store, Task, Watch, decide},
    },
    event, json, login, snapshot,
};
use serde::Deserialize;
use std::path::PathBuf;

pub(super) struct Audit {
    entry: Entry,
    run: String,
    category: &'static str,
    title: &'static str,
    owner: bool,
    delete: bool,
}

pub(super) fn notice(t: &Target, run: &str, group: &str, level: &str, text: &str) {
    if let (Ok(entry), Ok(db)) = (t.registered(), Store::open()) {
        let _ = db.log(&entry, run, group, level, text);
    }
}

fn code(why: &str) -> &str {
    if why.len() <= 72
        && why
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
    {
        why
    } else {
        "vm_operation_failed"
    }
}

fn journal_run<'a>(action: &Action, expected: Option<&'a str>, new: &'a str) -> &'a str {
    match action {
        Action::Start | Action::Local | Action::Verify | Action::UpgradeGuest => new,
        _ => expected.filter(|s| desktop::run_id(s)).unwrap_or_default(),
    }
}

impl Audit {
    pub(super) fn begin(args: &Args, new: &str) -> Option<Self> {
        let (category, title) = match args.action {
            Action::Start => ("会话", "接管会话"),
            Action::Local => ("会话", "本地会话"),
            Action::UpgradeGuest => ("管理", "断网更新客机服务"),
            Action::Stop => ("会话", "停止并关机"),
            Action::Recover => ("会话", "恢复隔离"),
            Action::Diagnose => ("网络", "网络诊断"),
            Action::Probe => ("网络", "复查出口"),
            Action::Repair => ("网络", "一键修复"),
            Action::Preflight => ("网络", "离线预检"),
            Action::Verify => ("网络", "验证保护"),
            Action::Transfer => ("管理", "文件传输"),
            Action::OptimizeUbuntu => ("管理", "提交 Ubuntu 优化任务"),
            Action::Clone => ("管理", "克隆"),
            Action::Backup => ("备份", "冷备份"),
            Action::Delete => ("管理", "删除"),
            Action::Configure => ("管理", "保存登录与代理"),
            Action::SetProxy { check: false } => ("管理", "更新住宅代理"),
            Action::Resize => ("管理", "修改硬件"),
            _ => return None,
        };
        let t = Target {
            root: std::path::absolute(&args.root).ok()?,
            vm_id: args.expected_vm?.to_string(),
        };
        let entry = t.registered().ok()?;
        let run = journal_run(&args.action, args.expected_run.as_deref(), new).to_owned();
        let _ = Store::open()
            .and_then(|d| d.log(&entry, &run, category, "信息", &format!("开始{title}")));
        Some(Self {
            entry,
            run,
            category,
            title,
            owner: matches!(args.action, Action::Start | Action::Local),
            delete: matches!(args.action, Action::Delete),
        })
    }
    fn outcome(&self, result: &Result<(), String>) -> (&'static str, String) {
        match result {
            Ok(()) if self.owner => ("信息", format!("{}已结束", self.title)),
            Ok(()) => ("信息", format!("{}完成", self.title)),
            Err(why) => ("错误", format!("{}失败 · {}", self.title, code(why))),
        }
    }
    pub(super) fn finish(self, result: &Result<(), String>) {
        let Ok(db) = Store::open() else { return };
        let (level, text) = self.outcome(result);
        let _ = db.log(&self.entry, &self.run, self.category, level, &text);
        if self.delete && result.is_ok() {
            let _ = db.forget(&self.entry.target);
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    revision: u64,
    plan: Plan,
    launch: String,
}
pub(super) fn save(t: Target, run: &str) -> Result<(), String> {
    let p: Input = login::input()?;
    validate_launch(&p.launch)?;
    let db = Store::open()?;
    db.configure(&t.registered()?, run, p.revision, &p.plan, &p.launch)?;
    event(
        "scheduled",
        json!({"vm_id":t.vm_id,"revision":p.revision+1,"enabled":p.plan.enabled()}),
    );
    Ok(())
}
fn validate_launch(launch: &str) -> Result<(), String> {
    if launch.is_empty()
        || launch.len() > 64
        || !launch
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        return Err("vm_schedule_invalid".into());
    }
    Ok(())
}

fn run_task(
    db: &Store,
    e: &Entry,
    s: &mut State,
    plan: &Plan,
    obs: &Observation,
    run: &str,
    task: Task,
) -> Result<(String, String), String> {
    let t = &e.target;
    let call = |run: &str, verb: &str, data: Value| batch::scheduled(e, run, verb, data);
    let mut completed_run = run.to_owned();
    match task {
        Task::Start(local) | Task::Reconnect(local) => {
            let mut current = run.to_owned();
            if obs.phase == Phase::Recover {
                call(run, "recover", Value::Null)?;
                let new = t.observe()?;
                if new.phase != Phase::Idle {
                    return Err("vm_shutdown_unconfirmed".into());
                }
                current = new.run.ok_or("vm_missing_run")?;
                if let Some(w) = &mut s.watch {
                    w.run = current.clone();
                }
            }
            // Proxy preflight may fail before a new run is recorded. Only
            // ignore a marker proven to predate this attempt on that same run.
            let stopped_before = super::marker(&t.root, &current)
                .try_exists()
                .map_err(|_| "vm_state_unavailable")?;
            let result = call(&current, if local { "local" } else { "start" }, Value::Null);
            let retry = s.watch.as_ref().map_or(0, |w| w.attempts);
            if plan.retries > 0 {
                let next = match &result {
                    Ok(v) => v["run"].as_str().map(str::to_owned),
                    Err(why)
                        if !matches!(
                            why.as_str(),
                            "vm_identity_changed"
                                | "vm_session_changed"
                                | "vm_busy"
                                | "uac_cancelled"
                        ) =>
                    {
                        t.observe().ok().and_then(|v| v.run)
                    }
                    _ => None,
                };
                s.watch = next.map(|run| Watch {
                    previous_stop: result.is_err() && stopped_before && run == current,
                    run,
                    local,
                    since: Clock::read().now,
                    after: 0,
                    attempts: retry,
                });
            }
            // scheduled() has already verified the new owner's identity.
            completed_run = result?["run"].as_str().ok_or("vm_missing_run")?.to_owned();
        }
        Task::Stop => {
            call(run, "stop", Value::Null)?;
        }
        Task::Backup => {
            let b = plan.backup.as_ref().ok_or("vm_schedule_invalid")?;
            let result = call(run, "backup", json!({"directory":b.folder}))?;
            let path = PathBuf::from(result["directory"].as_str().ok_or("vm_backup_invalid")?);
            s.last_backup = Some(path.clone());
            s.archived = Clock::read().date;
            s.due = 0;
            s.attempts = 0;
            let message = format!("定时备份已校验 · {}", path.display());
            if let Err(err) = snapshot::retain(db, e, b, &path) {
                let _ = db.log(
                    e,
                    run,
                    "备份",
                    "警告",
                    &format!("新备份已保留，历史备份轮换未完成 · {}", code(&err)),
                );
                return Ok((format!("历史备份轮换未完成 · {message}"), completed_run));
            }
            return Ok((message, completed_run));
        }
    }
    Ok((format!("{}完成", task.name()), completed_run))
}

fn process(
    db: &Store,
    e: &Entry,
    expected: Option<&str>,
    launch: &str,
    clock: Clock,
) -> Result<bool, String> {
    let id = &e.target.vm_id;
    let saved = db.read(id)?;
    let (p, mut s) = (saved.plan, saved.state);
    if !p.enabled() {
        return Ok(false);
    }
    let obs = e.target.observe()?;
    let run = obs.run.as_deref().ok_or("vm_missing_run")?;
    if expected.is_some_and(|v| v != run) {
        return Err("vm_session_changed".into());
    }
    let stopped = super::marker(&e.target.root, run)
        .try_exists()
        .map_err(|_| "vm_state_unavailable")?;
    let old = s.clone();
    let next = decide(&p, &mut s, clock, launch, &obs, run, stopped);
    if old.last != s.last {
        db.log(e, run, "计划", "警告", &s.last)?;
    }
    if s.due > 0 && old.due == 0 && next != Some(Task::Backup) {
        db.log(e, run, "备份", "信息", "已到备份时间，等待正常关机")?;
    }
    if s != old {
        db.update(id, saved.revision, &s)?
    }
    let Some(task) = next else { return Ok(false) };
    db.log(
        e,
        run,
        task.group(),
        "信息",
        &format!("开始{}", task.name()),
    )?;
    event(
        "scheduled_begin",
        json!({"vm_id":id,"name":e.spec.name,"action":task.name()}),
    );
    let result = run_task(db, e, &mut s, &p, &obs, run, task);
    let level = if result.is_ok() { "信息" } else { "错误" };
    let (text, completed_run) = match result {
        Ok(outcome) => outcome,
        Err(why) => {
            if task == Task::Backup {
                s.attempts = s.attempts.saturating_add(1);
                if s.attempts >= 3 || why == "uac_cancelled" {
                    s.due = 0;
                    s.archived = clock.date;
                } else {
                    s.next_backup = Clock::read().now + 300
                }
            }
            (
                format!("{}失败 · {}", task.name(), code(&why)),
                run.to_owned(),
            )
        }
    };
    s.last = text;
    db.update(id, saved.revision, &s)?;
    db.log(e, &completed_run, task.group(), level, &s.last)?;
    event(
        "scheduled_result",
        json!({"vm_id":id,"ok":level=="信息","status":s.last}),
    );
    Ok(true)
}

pub(super) fn tick(
    launch: &str,
    only: Option<uuid::Uuid>,
    expected: Option<&str>,
) -> Result<(), String> {
    validate_launch(launch)?;
    batch::detach_pipes()?;
    let _guard = operations::queue_lock()?;
    let db = Store::open()?;
    let entries = catalog::catalog()?;
    let clock = Clock::read();
    let mut count = 0;
    let mut found = false;
    let mut error = None;
    for id in db.enabled()? {
        if only.is_some_and(|uuid| uuid.to_string() != id) {
            continue;
        }
        let mut targets = entries.iter().filter(|e| e.target.vm_id == id);
        let Some(e) = targets.next() else { continue };
        if targets.next().is_some() {
            return Err("vm_identity_changed".into());
        }
        found = true;
        match process(&db, e, expected, launch, clock) {
            Ok(true) => count += 1,
            Ok(false) => {}
            Err(e) => error = Some(e),
        }
    }
    if let Some(e) = error {
        return Err(e);
    }
    if only.is_some() && !found {
        return Err("vm_identity_changed".into());
    }
    event("schedule_complete", json!({"processed":count}));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use operations::Backup;
    #[test]
    fn owner_lifetime_uses_new_identity_and_exit_is_not_readiness() {
        let old = "000000000001";
        let new = "000000000002";
        for action in [Action::Start, Action::Local] {
            assert_eq!(journal_run(&action, Some(old), new), new);
        }
        assert_eq!(journal_run(&Action::Stop, Some(old), new), old);
        let mut audit = Audit {
            entry: Entry::legacy(Target {
                root: "unused".into(),
                vm_id: "fixture".into(),
            }),
            run: new.into(),
            category: "会话",
            title: "接管会话",
            owner: true,
            delete: false,
        };
        assert_eq!(audit.outcome(&Ok(())).1, "接管会话已结束");
        assert_eq!(audit.outcome(&Err("vm_failed".into())).0, "错误");
        audit.owner = false;
        audit.title = "停止并关机";
        assert_eq!(audit.outcome(&Ok(())).1, "停止并关机完成");
    }

    fn clock() -> Clock {
        Clock {
            date: 20261221,
            minute: 600,
            weekday: 1,
            now: 100,
            second: 0,
        }
    }
    fn obs(phase: Phase) -> Observation {
        Observation {
            phase,
            run: Some("000000000001".into()),
            offline_confirmed: true,
            proxy: String::new(),
            configured: true,
            proxy_ready: true,
            live: Value::Null,
        }
    }
    fn pick(p: &Plan, s: &mut State, c: Clock, phase: Phase, stop: bool) -> Option<Task> {
        decide(p, s, c, "desktop", &obs(phase), "000000000001", stop)
    }
    #[test]
    fn defaults_never_start_a_guest_and_each_launch_fires_only_once() {
        let mut s = State::default();
        assert_eq!(
            pick(&Plan::default(), &mut s, clock(), Phase::Idle, false),
            None
        );
        let p = Plan {
            startup: true,
            local: true,
            ..Default::default()
        };
        s.launch.clear();
        assert_eq!(
            pick(&p, &mut s, clock(), Phase::Idle, false),
            Some(Task::Start(true))
        );
        assert_eq!(pick(&p, &mut s, clock(), Phase::Idle, true), None);
    }
    #[test]
    fn operator_stop_and_replaced_session_cancel_retry() {
        let p = Plan {
            retries: 3,
            ..Default::default()
        };
        for stopped in [true, false] {
            let mut s = State::default();
            pick(&p, &mut s, clock(), Phase::Active, false);
            if !stopped {
                s.watch.as_mut().unwrap().run = "000000000002".into()
            }
            assert_eq!(pick(&p, &mut s, clock(), Phase::Idle, stopped), None);
            assert!(s.watch.is_none());
        }
    }
    #[test]
    fn previous_stop_does_not_block_a_new_planned_start_after_proxy_failure() {
        let p = Plan {
            retries: 2,
            ..Default::default()
        };
        let mut s = State::default();
        pick(&p, &mut s, clock(), Phase::Active, false);
        s.watch.as_mut().unwrap().previous_stop = true;
        assert_eq!(pick(&p, &mut s, clock(), Phase::Idle, true), None);
        assert_eq!(
            pick(
                &p,
                &mut s,
                Clock {
                    now: 116,
                    ..clock()
                },
                Phase::Idle,
                true
            ),
            Some(Task::Reconnect(false))
        );
    }
    #[test]
    fn owner_loss_retries_in_original_mode_with_a_hard_limit() {
        let p = Plan {
            retries: 1,
            ..Default::default()
        };
        let mut s = State::default();
        pick(&p, &mut s, clock(), Phase::Local, false);
        assert_eq!(pick(&p, &mut s, clock(), Phase::Recover, false), None);
        assert_eq!(
            pick(
                &p,
                &mut s,
                Clock {
                    now: 114,
                    ..clock()
                },
                Phase::Recover,
                false
            ),
            None
        );
        assert_eq!(
            pick(
                &p,
                &mut s,
                Clock {
                    now: 115,
                    ..clock()
                },
                Phase::Recover,
                false
            ),
            Some(Task::Reconnect(true))
        );
        assert_eq!(
            pick(
                &p,
                &mut s,
                Clock {
                    now: 120,
                    ..clock()
                },
                Phase::Recover,
                false
            ),
            None
        );
        assert!(s.watch.is_none());
    }
    #[test]
    fn backup_waits_across_midnight_and_cannot_power_off_a_busy_machine() {
        let p = Plan {
            backup: Some(Backup {
                folder: "unused".into(),
                keep: 1,
                minute: 600,
                weekday: Some(1),
            }),
            ..Default::default()
        };
        let mut s = State::default();
        assert_eq!(
            pick(
                &p,
                &mut s,
                Clock {
                    weekday: 0,
                    ..clock()
                },
                Phase::Idle,
                false
            ),
            None
        );
        assert_eq!(pick(&p, &mut s, clock(), Phase::Active, false), None);
        assert_eq!(s.due, clock().date);
        assert_eq!(
            pick(
                &p,
                &mut s,
                Clock {
                    weekday: 2,
                    minute: 5,
                    date: 20261222,
                    ..clock()
                },
                Phase::Idle,
                true
            ),
            Some(Task::Backup)
        );
    }
    #[test]
    fn daily_power_timers_do_not_repeat_in_the_same_minute() {
        let p = Plan {
            start: Some(600),
            stop: Some(660),
            ..Default::default()
        };
        let mut s = State::default();
        assert_eq!(
            pick(&p, &mut s, clock(), Phase::Idle, true),
            Some(Task::Start(false))
        );
        assert_eq!(pick(&p, &mut s, clock(), Phase::Idle, true), None);
        let t = Clock {
            minute: 660,
            ..clock()
        };
        assert_eq!(pick(&p, &mut s, t, Phase::Active, false), Some(Task::Stop));
        assert_eq!(pick(&p, &mut s, t, Phase::Active, false), None);
    }
}
