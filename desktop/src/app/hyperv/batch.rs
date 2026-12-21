//! A reviewed plan binds immutable VM identities and session generations.
//! Keeping selection and results separate prevents a row refresh from
//! redirecting operations or changing the proxy-to-VM mapping.
use super::{Desktop, Machine, Phase, explanation};
use crate::app::{
    components::{bytes, rate},
    theme::{
        ACCENT_SOFT, INK, MUTED, RADIUS_CARD, RADIUS_CONTROL, RULE, RUST, SURFACE, TEAL,
        app_rgb as rgb,
    },
};
use gpui_kit::component::{
    Disableable as _, Sizable as _,
    button::{Button, ButtonVariants as _},
    input::{Input, InputState, Textarea, TextareaState},
};
use gpui_kit::{prelude::*, *};
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    io::{BufRead, BufReader},
    os::windows::process::CommandExt,
    path::PathBuf,
    process::{Command, Stdio},
    sync::mpsc::{self, Receiver, Sender},
};
use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;
use wsl_proxyctl::hyperv_desktop::catalog;

const ACTIONS: [(&str, &str); 6] = [
    ("start", "启动接管"),
    ("local", "本地启动"),
    ("stop", "停止并关机"),
    ("diagnose", "诊断"),
    ("clone", "克隆"),
    ("set-proxy", "配置住宅代理"),
];

#[derive(Default)]
struct Row {
    label: String,
    id: String,
    result: Option<bool>,
    status: String,
}
pub(super) struct Panel {
    pub(super) selected: HashSet<String>,
    action: usize,
    copies: usize,
    folder: Entity<InputState>,
    proxies: Entity<TextareaState>,
    plan: Option<Value>,
    rows: Vec<Row>,
    channel: Option<Receiver<Value>>,
    message: Option<(bool, String)>,
}

fn clone_name(source: &str, used: &mut HashSet<String>) -> String {
    // Catalog names are ASCII. Leave room for the suffix on long names.
    let base = source.chars().take(24).collect::<String>();
    for i in 1.. {
        let name = format!("{base}-Copy-{i:02}");
        if used.insert(name.to_ascii_lowercase()) {
            return name;
        }
    }
    unreachable!()
}

fn parse_list(text: &str, count: usize) -> Result<Vec<Value>, String> {
    let list = wsl_proxyctl::hyperv_desktop::residences::parse_lines(text)?
        .into_iter()
        .map(|line| json!(line))
        .collect::<Vec<_>>();
    if list.len() != count {
        return Err(format!(
            "已选择 {count} 台，导入 {} 行。每台需要一行代理。",
            list.len()
        ));
    }
    Ok(list)
}

fn eligible(vm: &Machine, action: &str) -> bool {
    vm.target.is_some()
        && vm.pending.is_none()
        && !vm.saving
        && !vm.unavailable
        && vm.sample.as_ref().is_some_and(|s| {
            s.run.is_some()
                && match action {
                    "stop" => matches!(s.phase, Phase::Local | Phase::Active),
                    "diagnose" => matches!(s.phase, Phase::Idle | Phase::Local | Phase::Active),
                    "start" => s.phase == Phase::Idle && s.proxy_ready && s.configured,
                    _ => s.phase == Phase::Idle && s.configured,
                }
        })
}

impl Panel {
    pub(super) fn busy(&self) -> bool {
        self.channel.is_some()
    }
    pub(super) fn locked(&self) -> bool {
        self.busy() || self.plan.is_some()
    }
    fn reset(&mut self) {
        self.plan = None;
        self.rows.clear();
        self.message = None;
    }
    fn prepare(&mut self, machines: &[Machine], cx: &App) -> Result<(), String> {
        let action = ACTIONS[self.action].0;
        let selected: Vec<_> = machines
            .iter()
            .filter(|m| {
                m.target
                    .as_ref()
                    .is_some_and(|t| self.selected.contains(&t.vm_id))
            })
            .collect();
        if selected.is_empty() || selected.len() != self.selected.len() {
            return Err("请选择有效的虚拟机。".into());
        }
        let proxies = if action == "set-proxy" {
            parse_list(&self.proxies.read(cx).value(), selected.len())?
        } else {
            Vec::new()
        };
        let copies = if action == "clone" { self.copies } else { 1 };
        if action == "clone"
            && machines.len() + copies * selected.len() > usize::from(catalog::MAX_SLOT)
        {
            return Err("副本数超过可用虚拟机名额。".into());
        }
        let parent = self
            .folder
            .read(cx)
            .value()
            .trim()
            .trim_matches('"')
            .to_string();
        let mut used = machines
            .iter()
            .map(|v| v.name.to_ascii_lowercase())
            .collect();
        let mut jobs = Vec::new();
        let mut rows = Vec::new();
        for (i, m) in selected.iter().enumerate() {
            if !eligible(m, action) {
                return Err(format!(
                    "{} 目前无法执行「{}」，请核对电源、代理与任务状态。",
                    m.name, ACTIONS[self.action].1
                ));
            }
            let t = m.target.as_ref().ok_or("未登记虚拟机")?;
            let run = m
                .sample
                .as_ref()
                .and_then(|s| s.run.as_deref())
                .ok_or("缺少会话编号")?;
            for _ in 0..copies {
                let mut label = m.name.clone();
                let data = match action {
                    "clone" => {
                        let name = clone_name(&m.name, &mut used);
                        let mut spec = m.spec.clone().ok_or("未读取源配置")?;
                        spec.name = name.clone();
                        let folder = (!parent.is_empty()).then(|| PathBuf::from(&parent));
                        let dest =
                            catalog::machine_root(&catalog::pool()?, 1, &spec, folder.as_deref())
                                .map_err(|e| explanation(&e))?;
                        let path = if folder.is_some() {
                            dest.display().to_string()
                        } else {
                            format!("{name} · 默认位置")
                        };
                        label = format!("{} → {path}", m.name);
                        json!({"name":name,"install_parent":folder})
                    }
                    "set-proxy" => {
                        let revision = t
                            .profile()
                            .map_err(|e| explanation(&e))?
                            .ok_or("需要先保存账号。")?
                            .revision;
                        let p = &proxies[i];
                        label = format!(
                            "{} → {}  {}:{}  ·  {}",
                            m.name,
                            p["protocol"].as_str().unwrap_or_default(),
                            p["ip"].as_str().unwrap_or_default(),
                            p["port"],
                            p["username"].as_str().unwrap_or_default()
                        );
                        json!({"revision":revision,"residential":p})
                    }
                    _ => Value::Null,
                };
                jobs.push(json!({"vm_id":t.vm_id,"run":run,"data":data}));
                rows.push(Row {
                    label,
                    id: t.vm_id.clone(),
                    ..Default::default()
                });
            }
        }
        self.rows = rows;
        self.plan = Some(json!({"action":action,"jobs":jobs}));
        Ok(())
    }
    fn accept(&mut self, v: &Value) {
        let r = &v["result"];
        if let Some(i) = r["index"].as_u64()
            && let Some(row) = self.rows.get_mut(i as usize)
            && row.result.is_none()
        {
            match v["step"].as_str() {
                Some("batch_progress") => row.status = progress(r),
                Some("batch_item") if r["vm_id"] == row.id => {
                    row.result = r["ok"].as_bool();
                    row.status = if row.result == Some(true) {
                        match r["result"]["phase"].as_str() {
                            Some("active") if r["result"]["passed"] == true => {
                                "隔离、DNS、HTTPS、出口通过".into()
                            }
                            Some("local") if r["result"]["isolated"] == true => {
                                "本地隔离通过".into()
                            }
                            Some("idle") => "离线检查通过".into(),
                            _ => "已完成".into(),
                        }
                    } else {
                        explanation(r["error"].as_str().unwrap_or_default()).into()
                    };
                }
                _ => {}
            }
        }
    }
}
fn progress(r: &Value) -> String {
    match r["step"].as_str() {
        Some("copying") => {
            let n = r["copied"].as_u64().unwrap_or(0);
            let total = r["bytes"].as_u64().unwrap_or(0).max(1);
            return format!("复制 {}% · {}", n.saturating_mul(100) / total, bytes(n));
        }
        Some("checking_copy") => "校验磁盘并初始化副本",
        Some("policy") => "检查住宅代理",
        Some("login") => "终端已就绪",
        Some("ready") => "核验公网出口",
        Some("udp_probe") => "检查 UDP",
        Some("checking") => "校验代理配置",
        _ => "执行中",
    }
    .into()
}

fn execute(exe: PathBuf, data: Value, tx: Sender<Value>) -> Result<(), &'static str> {
    let mut child = Command::new(exe)
        .arg("hyperv")
        .arg("--root")
        .arg(catalog::pool().map_err(|_| "无法定位存储目录")?)
        .arg("batch")
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| "无法启动批量管理进程")?;
    if let Some(input) = child.stdin.take() {
        let _ = serde_json::to_writer(input, &data);
    }
    let count = data["jobs"].as_array().map_or(0, Vec::len);
    drop(data);
    let mut result = Err("批量回执不完整，请逐台核实状态。");
    if let Some(pipe) = child.stdout.take() {
        for line in BufReader::new(pipe).lines().map_while(Result::ok) {
            let Ok(v) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if v["code"] == "hyperv" {
                result = Err(explanation(v["message"].as_str().unwrap_or_default()))
            }
            if v["step"] == "batch_complete" && v["result"]["count"] == count {
                result = Ok(())
            }
            let _ = tx.send(v);
        }
    }
    if !child.wait().is_ok_and(|code| code.success()) && result.is_ok() {
        return Err("未确认控制器执行结果。");
    }
    result
}

impl Desktop {
    pub(crate) fn open_batch(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        if self.vm.editing()
            || self.vm.count() == 0
            || self.environment_editor.is_some()
            || self.environment_task.is_some()
            || self.confirmation.is_some()
            || self.exiting
            || self
                .vm
                .items
                .iter()
                .any(|m| m.saving || m.pending.is_some() || m.after.is_some())
        {
            return;
        }
        self.vm.selected = true;
        self.vm.batch = Some(Panel {
            selected: HashSet::new(),
            action: 0,
            copies: 1,
            folder: cx.new(|cx| InputState::new(w, cx).placeholder("留空使用默认安装目录")),
            proxies: cx.new(|cx| {
                TextareaState::new(w, cx)
                    .rows(3)
                    .placeholder("每台一行，按下方列表从上到下分配")
            }),
            plan: None,
            rows: vec![],
            message: None,
            channel: None,
        });
        cx.notify();
    }
    fn preview_batch(&mut self, cx: &mut Context<Self>) {
        let Some(mut p) = self.vm.batch.take() else {
            return;
        };
        if !p.locked() {
            p.reset();
            if let Err(e) = p.prepare(&self.vm.items, cx) {
                p.message = Some((true, e));
            }
        }
        self.vm.batch = Some(p);
        cx.notify();
    }
    fn submit_batch(&mut self, cx: &mut Context<Self>) {
        let Some(p) = &mut self.vm.batch else { return };
        if p.busy() || self.exiting {
            return;
        }
        let Some(plan) = p.plan.take() else { return };
        let (tx, rx) = mpsc::channel();
        let work = super::super::backend::hyperv_controller().and_then(|exe| {
            std::thread::Builder::new()
                .name("hyperv-batch".into())
                .spawn(move || {
                    let result = execute(exe, plan, tx.clone());
                    let _ = tx.send(json!({"finished":true,"error":result.err()}));
                })
                .map_err(|_| "无法启动批量管理线程。")
        });
        match work {
            Ok(_) => {
                p.channel = Some(rx);
                for r in &mut p.rows {
                    r.status = "等待执行".into();
                }
            }
            Err(e) => p.message = Some((true, e.into())),
        }
        cx.notify();
    }
    pub(super) fn poll_batch(&mut self, cx: &mut Context<Self>) {
        let Some(p) = &mut self.vm.batch else { return };
        let Some(rx) = p.channel.take() else { return };
        loop {
            match rx.try_recv() {
                Ok(v) if v["finished"] != true => {
                    p.accept(&v);
                    cx.notify();
                }
                Err(mpsc::TryRecvError::Empty) => {
                    p.channel = Some(rx);
                    break;
                }
                item => {
                    let error = item.as_ref().ok().and_then(|v| v["error"].as_str());
                    let mut ok = 0;
                    for r in &mut p.rows {
                        match r.result {
                            Some(true) => ok += 1,
                            None => {
                                r.status = error.unwrap_or("未收到回执，请核实当前状态。").into();
                                r.result = Some(false);
                            }
                            _ => {}
                        }
                    }
                    let count = p.rows.len();
                    p.message = Some((
                        ok < count || error.is_some(),
                        format!(
                            "{}完成 · 成功 {ok} / {count}  {}",
                            ACTIONS[p.action].1,
                            error.unwrap_or_default()
                        ),
                    ));
                    for m in &mut self.vm.items {
                        m.watch = None;
                        m.last = None;
                        m.details = None;
                    }
                    self.vm.rescan();
                    cx.notify();
                    break;
                }
            }
        }
    }

    fn choose_batch_path(&mut self, folder: bool, w: &mut Window, cx: &mut Context<Self>) {
        let Some(p) = &self.vm.batch else { return };
        let marker = p.folder.clone();
        let picker = cx.prompt_for_paths(PathPromptOptions {
            files: !folder,
            directories: folder,
            multiple: false,
            prompt: Some(
                if folder {
                    "选择克隆安装目录"
                } else {
                    "导入 UTF-8 代理列表"
                }
                .into(),
            ),
        });
        cx.spawn_in(w, async move |view, cx| {
            let Ok(Ok(Some(paths))) = picker.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            let value = cx
                .background_executor()
                .spawn(async move {
                    if folder {
                        return Some(path.display().to_string());
                    }
                    super::residences::read_file(&path)
                })
                .await;
            let _ = view.update_in(cx, |this, w, cx| {
                let Some(p) = &mut this.vm.batch else { return };
                if p.folder != marker || p.locked() {
                    return;
                }
                p.reset();
                match value {
                    Some(v) if folder => p.folder.update(cx, |f, cx| f.set_value(v, w, cx)),
                    Some(v) => p.proxies.update(cx, |f, cx| f.set_value(v, w, cx)),
                    None => {
                        p.message = Some((true, "请使用不超过 128 KiB 的 UTF-8 文本文件。".into()))
                    }
                }
                cx.notify()
            });
        })
        .detach();
    }
    pub(super) fn batch_panel(&self, p: &Panel, cx: &Context<Self>) -> Div {
        let locked = p.locked();
        let action = ACTIONS[p.action].0;
        let head = div()
            .flex()
            .items_center()
            .gap_2()
            .child(
                div()
                    .flex_1()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("Hyper-V 批量管理"),
            )
            .child(
                Button::new("hv-batch-close")
                    .small()
                    .outline()
                    .label("返回详情")
                    .disabled(p.busy())
                    .on_click(cx.listener(|this, _, _, cx| {
                        if !this.vm.batch.as_ref().is_some_and(Panel::busy) {
                            this.vm.batch = None;
                            this.vm.rescan();
                            cx.notify()
                        }
                    })),
            );
        let mut actions = div().flex().gap_2().flex_wrap();
        for (i, &(_, label)) in ACTIONS.iter().enumerate() {
            let b = Button::new(("hv-op", i))
                .small()
                .label(label)
                .disabled(locked)
                .accessibility_label(format!("批量{label}"))
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(p) = &mut this.vm.batch
                        && !p.locked()
                    {
                        p.reset();
                        p.action = i;
                        cx.notify()
                    }
                }));
            actions = actions.child(if i == p.action {
                b.primary()
            } else {
                b.outline()
            });
        }
        let mut body = div()
            .flex()
            .flex_col()
            .gap_2()
            .min_w_0()
            .text_sm()
            .child(actions);
        if !locked && action == "clone" {
            let mut opts = div().flex().gap_2().items_center().child("每台克隆");
            for (i, n) in [1usize, 2, 3, 4].into_iter().enumerate() {
                let b = Button::new(("hv-copy-count", i))
                    .small()
                    .label(format!("{n} 份"))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(p) = &mut this.vm.batch
                            && !p.locked()
                        {
                            p.reset();
                            p.copies = n;
                            cx.notify()
                        }
                    }));
                opts = opts.child(if p.copies == n {
                    b.primary()
                } else {
                    b.outline()
                });
            }
            body = body.child(opts).child(
                div()
                    .flex()
                    .gap_2()
                    .items_center()
                    .child(div().flex_1().min_w_0().child(Input::new(&p.folder)))
                    .child(
                        Button::new("hv-batch-folder")
                            .small()
                            .outline()
                            .label("选择目录")
                            .on_click(
                                cx.listener(|this, _, w, cx| this.choose_batch_path(true, w, cx)),
                            ),
                    ),
            );
        }
        if !locked && action == "set-proxy" {
            body = body
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .gap_2()
                        .items_center()
                        .child(
                            Button::new("hv-batch-import")
                                .small()
                                .outline()
                                .label("导入文本文件")
                                .on_click(cx.listener(|this, _, w, cx| {
                                    this.choose_batch_path(false, w, cx)
                                })),
                        )
                        .child(
                            div().text_color(rgb(MUTED)).child(
                                "服务器:端口:账号:密码　默认 SOCKS5，HTTP 请加 http:// 前缀",
                            ),
                        ),
                )
                .child(Textarea::new(&p.proxies));
        }
        let hint = match action {
            "stop" => "关机会中断终端和客机任务，请先保存文件。",
            "local" => "逐台启动，仅允许本地登录，网络保持隔离。",
            "clone" => "请选已关机的源机。复制系统、账号和代理，副本使用独立网络和密钥。",
            "set-proxy" => "仅更新已关机虚拟机的住宅代理。请核对每台机器和对应的账号。",
            "diagnose" => "运行中的虚拟机会检查当前网络，关机状态只检查离线配置。",
            _ => "同时只启动 1 台。上一台确认就绪后，再检查下一台的内存和磁盘空间。",
        };
        body = body.child(div().text_color(rgb(MUTED)).child(hint));
        if let Some((warn, msg)) = &p.message {
            body = body.child(
                div()
                    .text_color(rgb(if *warn { RUST } else { TEAL }))
                    .child(msg.clone()),
            )
        }
        if !p.rows.is_empty() {
            for r in &p.rows {
                body = body.child(
                    div()
                        .flex()
                        .flex_wrap()
                        .gap_2()
                        .justify_between()
                        .child(r.label.clone())
                        .child(
                            div()
                                .text_color(rgb(match r.result {
                                    Some(true) => TEAL,
                                    Some(false) => RUST,
                                    _ => MUTED,
                                }))
                                .child(r.status.clone()),
                        ),
                );
            }
        }
        let valid: HashSet<_> = self
            .vm
            .items
            .iter()
            .filter(|m| eligible(m, action))
            .filter_map(|m| m.target.as_ref().map(|t| t.vm_id.clone()))
            .collect();
        let all = !valid.is_empty() && p.selected == valid;
        body = body.child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(
                    Button::new("hv-select-eligible")
                        .small()
                        .outline()
                        .disabled(locked || (valid.is_empty() && p.selected.is_empty()))
                        .label(if all || valid.is_empty() {
                            "清空选择"
                        } else {
                            "全选可用"
                        })
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if let Some(p) = &mut this.vm.batch
                                && !p.locked()
                            {
                                p.reset();
                                p.selected = if all { HashSet::new() } else { valid.clone() };
                                cx.notify()
                            }
                        })),
                )
                .child(
                    div()
                        .text_color(rgb(MUTED))
                        .child(format!("已选 {} 台", p.selected.len())),
                ),
        );
        for (i, m) in self.vm.items.iter().enumerate() {
            let Some(t) = &m.target else { continue };
            let id = t.vm_id.clone();
            let selected = p.selected.contains(&id);
            let toggle = Button::new(("hv-select", i))
                .small()
                .label(if selected { "已选" } else { "选择" })
                .accessibility_label(format!("选择虚拟机 {}", m.name))
                .disabled(locked || (!selected && !eligible(m, action)))
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(p) = &mut this.vm.batch
                        && !p.locked()
                    {
                        p.reset();
                        if !p.selected.remove(&id) {
                            p.selected.insert(id.clone());
                        }
                        cx.notify();
                    }
                }));
            let mut item = div()
                .flex()
                .flex_col()
                .gap_1()
                .min_w_0()
                .p_2()
                .rounded(px(RADIUS_CONTROL))
                .border_1()
                .border_color(rgb(RULE))
                .bg(rgb(if selected { ACCENT_SOFT } else { SURFACE }))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .flex_wrap()
                        .child(if selected {
                            toggle.primary()
                        } else {
                            toggle.outline()
                        })
                        .child(
                            div()
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(m.name.clone()),
                        )
                        .child(m.badge()),
                );
            if m.running() || m.local() {
                let [cpu, mem, disk] = m.meters();
                item = item.child(
                    div()
                        .text_color(rgb(MUTED))
                        .child(format!("CPU {cpu}　内存 {mem}　根分区可用 {disk}")),
                );
            }
            if let Some(live) = m.live() {
                let tr = &live["traffic"];
                let sum = tr["tx_bytes"]
                    .as_u64()
                    .unwrap_or_default()
                    .saturating_add(tr["rx_bytes"].as_u64().unwrap_or_default());
                item = item.child(div().text_color(rgb(MUTED)).child(format!(
                        "↑ {}　↓ {}　累计 {}　出口 {} · {}　{}",
                        rate(&tr["tx_bytes_per_sec"]),
                        rate(&tr["rx_bytes_per_sec"]),
                        bytes(sum),
                        live["exit_ip"].as_str().unwrap_or("—"),
                        live["country"].as_str().unwrap_or("—"),
                        live["exit_ms"]
                            .as_u64()
                            .map(|n| format!("{n} ms"))
                            .unwrap_or_else(|| "待复查".into())
                    )));
            }
            body = body.child(item);
        }
        let mut foot = div()
            .flex()
            .items_center()
            .gap_2()
            .flex_wrap()
            .flex_shrink_0();
        if p.plan.is_some() {
            let confirm = Button::new("hv-batch-submit")
                .small()
                .label(format!("确认{} · {} 项", ACTIONS[p.action].1, p.rows.len()))
                .on_click(cx.listener(|this, _, _, cx| this.submit_batch(cx)));
            foot = foot
                .child(if matches!(action, "stop" | "set-proxy") {
                    confirm.danger()
                } else {
                    confirm.primary()
                })
                .child(
                    Button::new("hv-batch-back")
                        .small()
                        .outline()
                        .label("返回修改")
                        .on_click(cx.listener(|this, _, _, cx| {
                            if let Some(p) = &mut this.vm.batch
                                && !p.busy()
                            {
                                p.reset();
                                cx.notify()
                            }
                        })),
                );
        } else if p.busy() {
            let done = p.rows.iter().filter(|r| r.result.is_some()).count();
            foot = foot.child(format!(
                "正在执行{}　已返回 {done} / {} 项",
                ACTIONS[p.action].1,
                p.rows.len()
            ));
        } else {
            foot = foot.child(
                Button::new("hv-batch-review")
                    .small()
                    .primary()
                    .disabled(p.selected.is_empty())
                    .label(format!(
                        "预览{} · {} 台",
                        ACTIONS[p.action].1,
                        p.selected.len()
                    ))
                    .on_click(cx.listener(|this, _, _, cx| this.preview_batch(cx))),
            );
        }
        div()
            .flex()
            .flex_col()
            .gap_3()
            .p_3()
            .min_w_0()
            .min_h_0()
            .h_full()
            .text_color(rgb(INK))
            .border_1()
            .border_color(rgb(RULE))
            .rounded(px(RADIUS_CARD))
            .bg(rgb(SURFACE))
            .child(head)
            .child(self.vm.host_strip())
            .child(
                div()
                    .id("hv-batch-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .child(body),
            )
            .child(foot)
    }
}

#[cfg(test)]
mod tests {
    use super::{HashSet, clone_name, json, parse_list, progress};
    #[test]
    fn proxy_lines_remain_ordered_and_passwords_may_contain_colons() {
        let v = parse_list(
            "\u{feff}a.invalid:1080:test:one:two\r\n\r\nhttp://b.invalid:8080:sample:more",
            2,
        )
        .unwrap();
        assert_eq!(v[0]["password"], "one:two");
        assert_eq!(v[0]["protocol"], "socks5");
        assert_eq!(v[1]["protocol"], "http");
        assert_eq!(v[1]["port"], 8080);
        for bad in [
            "a.invalid:0:test:more",
            "a.invalid:80::more",
            "a.invalid:80:user:",
            "socks4://a.invalid:80:user:more",
            "a.invalid:70000:user:more",
        ] {
            assert!(parse_list(bad, 1).is_err())
        }
        assert!(parse_list("a.invalid:80:test:pw", 2).is_err());
        assert!(parse_list("a.invalid:80:test:pw\nb.invalid:81:test:pw", 1).is_err());
    }
    #[test]
    fn auto_names_are_distinct_and_fit_hyperv_registration() {
        let mut names = HashSet::from(["source-copy-01".to_owned()]);
        assert_eq!(clone_name("Source", &mut names), "Source-Copy-02");
        assert_eq!(clone_name("Source", &mut names), "Source-Copy-03");
        assert_eq!(clone_name(&"a".repeat(32), &mut names).len(), 32);
        assert_eq!(
            progress(&json!({"step":"copying","copied":500,"bytes":1000})),
            "复制 50% · 500 B"
        );
    }
}
