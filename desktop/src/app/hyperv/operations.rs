//! Per-user automation settings. The independent manager owns the clock.
mod logs;
mod panel;
use super::{Desktop, Reminder, Target, explanation};
use crate::app::theme::{
    ACCENT_SOFT, INK, MUTED, RADIUS_CARD, RADIUS_CONTROL, RULE, RUST, SURFACE, TEAL, app_rgb as rgb,
};
use gpui_kit::component::{
    Disableable as _, Sizable as _,
    button::{Button, ButtonVariants as _},
    input::{Input, InputState},
};
use gpui_kit::{prelude::*, *};
use std::path::PathBuf;
use std::time::{Duration, Instant};
use wsl_proxyctl::hyperv_desktop::{
    manager,
    operations::{Backup, Plan, Saved, Store, patrol::Snapshot},
};
use wsl_proxyctl::installer::components;

#[derive(Default)]
pub(super) struct Operations {
    draft: Option<Draft>,
    history: Option<logs::History>,
    last: Option<Instant>,
    checking: bool,
    current: Option<String>,
    failed: Option<String>,
    enabled: Vec<String>,
    state: Option<manager::Status>,
    hold: Option<std::fs::File>,
    report: Option<components::Report>,
    health: Snapshot,
    unavailable: Option<Instant>,
    alerted: bool,
    installing: bool,
    result: Option<(bool, String)>,
}
impl Operations {
    pub(super) fn working(&self) -> bool {
        self.current.is_some() || self.installing
    }
    pub(super) fn editing(&self) -> bool {
        self.draft.is_some() || self.working()
    }
}
struct HealthReport {
    state: manager::Status,
    enabled: Vec<String>,
    report: components::Report,
    health: Snapshot,
}
fn poll(connected: bool) -> Result<HealthReport, String> {
    let s = manager::ensure()?;
    let report = components::report(&s.root)?;
    let store = Store::open()?;
    let health = store.patrol()?;
    if connected
        && !manager::switching()
        && s.error.is_none()
        && health.at > 0
        && wsl_proxyctl::hyperv_desktop::operations::Clock::read()
            .now
            .abs_diff(health.at)
            < 20
    {
        components::acknowledge(&s.root, &s.build)?;
    }
    Ok(HealthReport {
        state: s,
        enabled: store.enabled()?,
        report,
        health,
    })
}

struct Draft {
    target: Target,
    run: String,
    revision: u64,
    plan: Plan,
    start: Entity<InputState>,
    stop: Entity<InputState>,
    folder: Entity<InputState>,
    at: Entity<InputState>,
    keep: Entity<InputState>,
    weekday: Option<u16>,
    backup: bool,
    error: Option<String>,
    last: String,
    latest: Option<PathBuf>,
    pending: bool,
}
fn time(n: u16) -> String {
    format!("{:02}:{:02}", n / 60, n % 60)
}
fn minute(s: &str) -> Result<Option<u16>, String> {
    let s = s.trim();
    if s.is_empty() {
        return Ok(None);
    }
    let bad = "请使用 24 小时制填写时间，例如 09:30。";
    let (h, m) = s.split_once(':').ok_or(bad)?;
    if h.len() != 2 || m.len() != 2 || !h.bytes().chain(m.bytes()).all(|b| b.is_ascii_digit()) {
        return Err(bad.into());
    }
    let h = h.parse::<u16>().map_err(|_| bad)?;
    let m = m.parse::<u16>().map_err(|_| bad)?;
    if h >= 24 || m >= 60 {
        return Err(bad.into());
    }
    Ok(Some(h * 60 + m))
}
impl Draft {
    fn load(
        target: Target,
        run: String,
        saved: Saved,
        w: &mut Window,
        cx: &mut Context<Desktop>,
    ) -> Self {
        let mut field = |s: String, hint: &'static str| {
            cx.new(|cx| InputState::new(w, cx).placeholder(hint).default_value(s))
        };
        let p = saved.plan;
        let b = p.backup.as_ref();
        Self {
            target,
            run,
            revision: saved.revision,
            start: field(p.start.map(time).unwrap_or_default(), "留空关闭"),
            stop: field(p.stop.map(time).unwrap_or_default(), "留空关闭"),
            folder: field(
                b.map(|v| v.folder.display().to_string())
                    .unwrap_or_default(),
                "选择已有的本地备份目录",
            ),
            at: field(time(b.map_or(120, |v| v.minute)), "HH:MM"),
            keep: field(b.map_or(3, |v| v.keep).to_string(), "1–30"),
            weekday: b.and_then(|v| v.weekday),
            backup: b.is_some(),
            error: None,
            last: saved.state.last,
            latest: saved.state.last_backup,
            pending: saved.state.due != 0,
            plan: p,
        }
    }
    fn collect(&self, cx: &App) -> Result<Plan, String> {
        let mut p = self.plan.clone();
        p.start = minute(&self.start.read(cx).value())?;
        p.stop = minute(&self.stop.read(cx).value())?;
        p.backup = if self.backup {
            Some(Backup {
                folder: self.folder.read(cx).value().trim().trim_matches('"').into(),
                minute: minute(&self.at.read(cx).value())?.ok_or("请填写备份时间。")?,
                weekday: self.weekday,
                keep: self
                    .keep
                    .read(cx)
                    .value()
                    .trim()
                    .parse()
                    .map_err(|_| "保留份数应为 1 到 30。")?,
            })
        } else {
            None
        };
        p.validate().map_err(|e| explanation(&e))?;
        Ok(p)
    }
}

impl Desktop {
    fn may_schedule(&self) -> bool {
        !self.exiting
            && !self.updater.busy()
            && self.confirmation.is_none()
            && !self.vm.ops.working()
            && self.vm.ops.draft.is_none()
            && !self.vm.batch.as_ref().is_some_and(|b| b.locked())
            && !self
                .vm
                .items
                .iter()
                .any(|m| m.pending.is_some() || m.saving || m.after.is_some() || m.editor.is_some())
    }
    fn schedule_error(&mut self, why: String, cx: &mut Context<Self>) {
        if self.vm.ops.failed.as_ref() != Some(&why) {
            self.reminder = Some(Reminder {
                warning: true,
                message: format!("Hyper-V 自动任务 · {}", explanation(&why)),
            });
            self.vm.ops.failed = Some(why);
            cx.notify();
        }
    }
    pub(super) fn tick_operations(&mut self, cx: &mut Context<Self>) {
        self.refresh_history_if_visible(cx);
        if super::super::backend::separate_updates() {
            return;
        }
        if self.may_schedule() {
            self.vm.ops.hold = None;
        } else if self.vm.ops.hold.is_none() {
            self.vm.ops.hold = manager::pause().ok();
        }
        if self.exiting
            || self.vm.ops.checking
            || self
                .vm
                .ops
                .last
                .is_some_and(|v| v.elapsed() < Duration::from_secs(3))
        {
            return;
        }
        self.vm.ops.last = Some(Instant::now());
        self.vm.ops.checking = true;
        let connected = self.status_valid;
        cx.spawn(async move |view, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { poll(connected) })
                .await;
            let _ = view.update(cx, |this, cx| {
                this.vm.ops.checking = false;
                let unavailable = result.as_ref().map_or(true, |r| {
                    r.health.at == 0
                        || wsl_proxyctl::hyperv_desktop::operations::Clock::read()
                            .now
                            .abs_diff(r.health.at)
                            > 20
                });
                if unavailable {
                    if this
                        .vm
                        .ops
                        .unavailable
                        .get_or_insert_with(Instant::now)
                        .elapsed()
                        >= Duration::from_secs(30)
                        && !this.vm.ops.alerted
                    {
                        this.vm.ops.alerted = true;
                        this.system_alert(&crate::app::alerts::Alert {
                            title: "Hyper-V 后台未就绪".into(),
                            text: "巡检结果持续不可用，请在设置中检查后台状态。".into(),
                        });
                    }
                } else {
                    this.vm.ops.unavailable = None;
                    this.vm.ops.alerted = false;
                }
                match result {
                    Err(e) => {
                        this.vm.ops.state = None;
                        this.vm.ops.current = None;
                        this.schedule_error(e, cx);
                        cx.notify();
                    }
                    Ok(HealthReport {
                        state: s,
                        enabled,
                        report,
                        health,
                    }) => {
                        let fresh = health.at != this.vm.ops.health.at;
                        if let Some(issue) = health
                            .issues
                            .iter()
                            .find(|item| !this.vm.ops.health.issues.contains(item))
                        {
                            this.reminder = Some(Reminder {
                                message: format!("Hyper-V 巡检 · {issue}"),
                                warning: true,
                            });
                        }
                        this.vm.ops.health = health;
                        let old = this.vm.ops.state.as_ref();
                        let changed = fresh
                            || old.is_none_or(|o| {
                                o.pid != s.pid
                                    || o.current != s.current
                                    || o.error != s.error
                                    || o.paused != s.paused
                            })
                            || this.vm.ops.report.as_ref() != Some(&report)
                            || this.vm.ops.enabled != enabled;
                        if let Some((_, ok, text)) = &s.last
                            && old.is_some_and(|p| p.last != s.last && p.instance == s.instance)
                        {
                            this.reminder = Some(Reminder {
                                warning: !*ok,
                                message: text.clone(),
                            });
                            for m in &mut this.vm.items {
                                m.last = None;
                                m.watch = None;
                            }
                            cx.notify();
                        }
                        this.vm.ops.enabled = enabled;
                        this.vm.ops.report = Some(report);
                        this.vm.ops.current = s.current.clone();
                        if let Some(e) = s.error.clone() {
                            this.schedule_error(e, cx)
                        } else {
                            this.vm.ops.failed = None;
                        }
                        this.vm.ops.state = Some(s);
                        if changed {
                            cx.notify()
                        }
                    }
                }
            });
        })
        .detach();
    }
    pub(super) fn edit_plan(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        if self.vm.editing() || self.vm.pending.is_some() || self.exiting {
            return;
        }
        let Some(t) = self.vm.target.clone() else {
            return;
        };
        let Some(run) = self.vm.sample.as_ref().and_then(|s| s.run.clone()) else {
            return;
        };
        match Store::open().and_then(|db| db.read(&t.vm_id)) {
            Ok(saved) => self.vm.ops.draft = Some(Draft::load(t, run, saved, w, cx)),
            Err(e) => self.vm_notice(explanation(&e), true),
        }
        cx.notify();
    }
    fn store_plan(&mut self, disable: bool, cx: &mut Context<Self>) {
        let Some(mut draft) = self.vm.ops.draft.take() else {
            return;
        };
        let result = (|| -> Result<bool, String> {
            if self.vm.target.as_ref() != Some(&draft.target) {
                return Err("虚拟机已经切换，请重新打开设置。".into());
            }
            let plan = if disable {
                Plan::default()
            } else {
                draft.collect(cx)?
            };
            let entry = draft.target.registered().map_err(|e| explanation(&e))?;
            let active = manager::inspect()
                .map_err(|e| explanation(&e))?
                .ok_or("独立后台未就绪，请稍后再保存。")?;
            Store::open()
                .and_then(|db| {
                    db.configure(&entry, &draft.run, draft.revision, &plan, &active.launch)
                })
                .map_err(|e| explanation(&e))?;
            Ok(plan.enabled())
        })();
        match result {
            Ok(enabled) => {
                self.vm.ops.last = None;
                self.vm_notice(
                    if enabled {
                        "自动任务已保存。可在 Hyper-V 日志中心查看执行结果。"
                    } else {
                        "此虚拟机的自动任务已关闭。"
                    },
                    false,
                )
            }
            Err(e) => {
                draft.error = Some(e);
                self.vm.ops.draft = Some(draft)
            }
        }
        cx.notify();
    }
    fn plan_folder(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        let Some(d) = &self.vm.ops.draft else { return };
        let field = d.folder.clone();
        let picker = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("选择定时备份目录".into()),
        });
        cx.spawn_in(w, async move |view, cx| {
            let Ok(Ok(Some(paths))) = picker.await else {
                return;
            };
            let _ = view.update_in(cx, |this, w, cx| {
                if this
                    .vm
                    .ops
                    .draft
                    .as_ref()
                    .is_some_and(|d| d.folder == field)
                    && let Some(path) = paths.first()
                {
                    field.update(cx, |f, cx| f.set_value(path.display().to_string(), w, cx));
                }
            });
        })
        .detach();
    }

    pub(super) fn operation_status(&self) -> Option<Div> {
        let vm = &self.vm;
        let active = vm
            .target
            .as_ref()
            .is_some_and(|t| vm.ops.enabled.contains(&t.vm_id));
        let version = vm
            .sample
            .as_ref()
            .and_then(|s| s.live["component"].as_str());
        if !active && vm.ops.current.is_none() && version.is_none() {
            return None;
        }
        Some(
            div()
                .flex()
                .items_center()
                .flex_wrap()
                .text_sm()
                .gap_2()
                .when(active, |d| {
                    d.child(div().text_color(rgb(TEAL)).child("自动任务已启用"))
                })
                .when_some(vm.ops.current.clone(), |d, s| {
                    d.child(div().text_color(rgb(TEAL)).child(s))
                })
                .when_some(version, |d, version| {
                    let next = vm.ops.report.as_ref().is_some_and(|r| r.hyperv != version);
                    let text = if next {
                        format!("本次 {version} · 下次启动使用新版")
                    } else {
                        format!("本次 {version}")
                    };
                    d.child(div().text_color(rgb(MUTED)).child(text))
                }),
        )
    }
    pub(super) fn plan_panel(&self, cx: &Context<Self>) -> Option<Div> {
        let d = self.vm.ops.draft.as_ref()?;
        let p = &d.plan;
        let line = || {
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap_2()
                .text_sm()
                .min_w_0()
        };
        let title = |s: &'static str| div().font_weight(FontWeight::SEMIBOLD).text_sm().child(s);
        let subtle = |s: &str| div().text_sm().text_color(rgb(MUTED)).child(s.to_owned());
        let toggle = |i: usize, on: bool, a: &'static str, b: &'static str| {
            let button = Button::new(("plan-toggle", i))
                .label(if on { a } else { b })
                .small()
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(d) = &mut this.vm.ops.draft {
                        match i {
                            0 => d.plan.startup = !on,
                            1 => d.plan.local = !on,
                            _ => d.backup = !on,
                        }
                        d.error = None;
                        cx.notify()
                    }
                }));
            if on {
                button.primary()
            } else {
                button.outline()
            }
        };
        let mut recovery = line().child("中断后恢复");
        for i in 0..=5usize {
            let b = Button::new(("plan-retries", i))
                .small()
                .label(if i == 0 {
                    "关闭".to_string()
                } else {
                    format!("{i} 次")
                })
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(d) = &mut this.vm.ops.draft {
                        d.plan.retries = i as u8;
                        cx.notify()
                    }
                }));
            recovery = recovery.child(if usize::from(p.retries) == i {
                b.primary()
            } else {
                b.outline()
            });
        }
        let group = || {
            div()
                .flex()
                .flex_col()
                .gap_2()
                .p_3()
                .rounded(px(RADIUS_CONTROL))
                .bg(rgb(ACCENT_SOFT))
                .min_w_0()
        };
        let input = |f: &Entity<InputState>, width| div().w(px(width)).child(Input::new(f).small());
        let power = group()
            .child(title("启动与异常恢复"))
            .child(
                line()
                    .child(toggle(0, p.startup, "随后台启动 · 开", "随后台启动 · 关"))
                    .child("启动模式")
                    .child(toggle(1, p.local, "仅本地", "启动接管")),
            )
            .child(
                line()
                    .child("每日启动")
                    .child(input(&d.start, 105.))
                    .child("每日关机")
                    .child(input(&d.stop, 105.)),
            )
            .child(subtle(
                "时间用 HH:MM，留空关闭。定时关机会中断正在进行的客机任务。",
            ))
            .child(recovery)
            .child(subtle(
                "仅恢复异常中断的会话，保持原联网模式。手动关机后等待下一次启动计划。",
            ));
        let mut backup = group().child(line().child(title("定时冷备份")).child(toggle(
            2,
            d.backup,
            "备份已启用",
            "启用备份",
        )));
        if d.backup {
            let mut week = line().child("周期");
            for (i, name) in [
                "每天", "周一", "周二", "周三", "周四", "周五", "周六", "周日",
            ]
            .into_iter()
            .enumerate()
            {
                let day = (i != 0).then_some((i % 7) as u16);
                let b = Button::new(("plan-week", i))
                    .small()
                    .label(name)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(d) = &mut this.vm.ops.draft {
                            d.weekday = day;
                            cx.notify()
                        }
                    }));
                week = week.child(if d.weekday == day {
                    b.primary()
                } else {
                    b.outline()
                })
            }
            backup = backup
                .child(week)
                .child(
                    line()
                        .child("时间")
                        .child(input(&d.at, 100.))
                        .child("保留")
                        .child(input(&d.keep, 68.))
                        .child("份（1–30）"),
                )
                .child(
                    line()
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .child(Input::new(&d.folder).small()),
                        )
                        .child(
                            Button::new("plan-path")
                                .small()
                                .outline()
                                .label("选择目录")
                                .on_click(cx.listener(|this, _, w, cx| this.plan_folder(w, cx))),
                        ),
                )
                .child(subtle(
                    "运行中会等到关机。新备份校验成功后，仅轮换同目录中本机的自动备份。",
                ));
        }
        if d.pending {
            backup = backup.child(subtle("已有备份等待关机或重试。"))
        }
        if let Some(path) = &d.latest {
            let path = path.clone();
            backup = backup.child(
                line().child(
                    Button::new("plan-reveal")
                        .small()
                        .outline()
                        .label("定位上次备份")
                        .on_click(cx.listener(move |_, _, _, cx| cx.reveal_path(&path))),
                ),
            );
        }
        let mut content = div()
            .flex()
            .flex_col()
            .gap_3()
            .min_w_0()
            .child(subtle(if self.autostart_enabled {
                "按 Windows 本地时间执行。已启用登录自启。退出桌面后，独立后台继续执行计划。"
            } else {
                "按 Windows 本地时间执行。退出桌面后仍执行。未启用登录自启，下次登录请先打开桌面。"
            }))
            .child(power)
            .child(backup);
        if !d.last.is_empty() {
            content = content.child(subtle(&format!("最近状态　{}", d.last)))
        }
        let actions = line()
            .flex_shrink_0()
            .child(
                Button::new("plan-save")
                    .small()
                    .primary()
                    .label("保存计划")
                    .on_click(cx.listener(|this, _, _, cx| this.store_plan(false, cx))),
            )
            .child(
                Button::new("plan-cancel")
                    .small()
                    .outline()
                    .label("取消")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.vm.ops.draft = None;
                        cx.notify()
                    })),
            )
            .child(
                Button::new("plan-clear")
                    .small()
                    .outline()
                    .label("关闭全部自动任务")
                    .tooltip("仅关闭当前虚拟机的计划，已有备份全部保留")
                    .on_click(cx.listener(|this, _, _, cx| this.store_plan(true, cx))),
            );
        Some(
            div()
                .flex()
                .flex_col()
                .min_w_0()
                .min_h_0()
                .h_full()
                .gap_3()
                .p_3()
                .bg(rgb(SURFACE))
                .border_1()
                .border_color(rgb(RULE))
                .rounded(px(RADIUS_CARD))
                .text_color(rgb(INK))
                .child(
                    div()
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(format!("自动任务 · {}", self.vm.name)),
                )
                .child(
                    div()
                        .id("plan-scroll")
                        .overflow_y_scroll()
                        .flex_1()
                        .min_h_0()
                        .min_w_0()
                        .child(content),
                )
                .when_some(d.error.clone(), |v, e| {
                    v.child(div().text_color(rgb(RUST)).text_sm().child(e))
                })
                .child(actions),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::{minute, time};
    #[test]
    fn optional_windows_local_time_is_round_trippable() {
        assert_eq!(minute("").unwrap(), None);
        for n in 0..1440 {
            assert_eq!(minute(&time(n)).unwrap(), Some(n));
        }
        for bad in ["24:00", "-1:30", "00:60", "30", "9:3", "10.30", "a1:30"] {
            assert!(minute(bad).is_err())
        }
    }
}
