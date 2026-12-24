//! Session-bound tools share the row worker queue and never block the GPUI thread.
use super::{Desktop, Event, MessageDialog, Phase, Target, editor::field, explanation};
use crate::app::{
    backend,
    components::{AlertTone, alert},
    theme::{MUTED, TEAL, app_rgb as rgb},
    views::card,
};
use gpui_kit::component::{
    Disableable as _, Sizable as _, WindowExt as _,
    button::{Button, ButtonVariants as _},
    input::InputState,
};
use gpui_kit::{prelude::*, *};
use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader},
    os::windows::process::CommandExt,
    path::Path,
    process::{Command, Stdio},
    sync::mpsc::Sender,
};
use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Task {
    Upload,
    Download,
    Diagnose,
    Repair,
    Ubuntu,
}
impl Task {
    fn allowed(self, phase: Phase) -> bool {
        match self {
            Self::Upload | Self::Download => matches!(phase, Phase::Local | Phase::Active),
            Self::Repair | Self::Ubuntu => phase == Phase::Active,
            Self::Diagnose => matches!(
                phase,
                Phase::Idle | Phase::Local | Phase::Active | Phase::Unconfirmed | Phase::Recover
            ),
        }
    }
    fn verb(self) -> &'static str {
        match self {
            Self::Diagnose => "diagnose",
            Self::Repair => "repair",
            Self::Ubuntu => "optimize-ubuntu",
            _ => "transfer",
        }
    }
    fn progress(self) -> &'static str {
        match self {
            Self::Upload => "正在发送到虚拟机…",
            Self::Download => "正在接收到 Windows…",
            Self::Diagnose => "正在核对本机与客机网络状态…",
            Self::Repair => "正在恢复这台虚拟机的 DNS 和转发规则，并复查出口…",
            Self::Ubuntu => "正在提交 Ubuntu 优化任务…",
        }
    }
}

pub(super) struct Transfer {
    task: Task,
    target: Target,
    run: String,
    windows: Entity<InputState>,
    guest: Entity<InputState>,
}

pub(super) struct Diagnosis {
    run: String,
    phase: Phase,
    value: Value,
}

pub(super) enum Outcome {
    File(String),
    Network(Diagnosis),
    UbuntuQueued(String),
}

struct Request {
    task: Task,
    target: Target,
    run: String,
    phase: Phase,
    data: Option<Value>,
}
impl Request {
    fn command(&self, exe: &Path) -> Command {
        let mut cmd = Command::new(exe);
        cmd.args(["hyperv", "--root"])
            .arg(&self.target.root)
            .args([
                "--expected-vm",
                &self.target.vm_id,
                "--expected-run",
                &self.run,
                self.task.verb(),
            ])
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        cmd
    }
    fn execute(self, tx: &Sender<Event>) -> Result<Outcome, &'static str> {
        let bad = "未收到本次会话的完整结果，请核对虚拟机状态。";
        let mut child = self
            .command(&backend::hyperv_controller()?)
            .spawn()
            .map_err(|_| "无法启动虚拟机控制器。")?;
        if let (Some(data), Some(pipe)) = (&self.data, child.stdin.take()) {
            let _ = serde_json::to_writer(pipe, data);
        }
        let mut error = bad;
        let mut answer = None;
        for l in BufReader::new(child.stdout.take().ok_or(bad)?)
            .lines()
            .map_while(Result::ok)
        {
            let Ok(v) = serde_json::from_str::<Value>(&l) else {
                continue;
            };
            if v["code"] == "hyperv" {
                error = explanation(v["message"].as_str().unwrap_or_default());
                continue;
            }
            let r = &v["result"];
            if v["step"] == "transferring" {
                if let Some(n) = r["bytes"].as_u64() {
                    let _ = tx.send(Event::Bytes(n));
                }
                continue;
            }
            if r["vm_id"] != self.target.vm_id || r["run"] != self.run {
                continue;
            }
            match self.task {
                Task::Download | Task::Upload
                    if v["step"] == "transferred" && r["sha256_verified"] == true =>
                {
                    if let (Some(files), Some(dirs), Some(n), Some(dst)) = (
                        r["files"].as_u64(),
                        r["folders"].as_u64(),
                        r["bytes"].as_u64(),
                        r["destination"].as_str(),
                    ) {
                        answer = Some(Outcome::File(format!(
                            "已校验 {files} 个文件、{dirs} 个目录，共 {n} 字节。已保存至 {dst}"
                        )));
                    }
                }
                Task::Ubuntu if v["step"] == "ubuntu_queued" => {
                    answer = Some(Outcome::UbuntuQueued(self.run.clone()));
                }
                Task::Diagnose if v["step"] == "diagnosed" => answer = self.report(&r["report"]),
                Task::Repair if v["step"] == "repair_checked" && r["report"]["repair"] == true => {
                    answer = self.report(&r["report"])
                }
                _ => {}
            }
        }
        if !child.wait().is_ok_and(|s| s.success()) {
            return Err(error);
        }
        answer.ok_or(error)
    }
    fn report(&self, value: &Value) -> Option<Outcome> {
        let phase = match value["phase"].as_str()? {
            "active" => Phase::Active,
            "idle" => Phase::Idle,
            "local" => Phase::Local,
            "recover" => Phase::Recover,
            "unconfirmed" => Phase::Unconfirmed,
            _ => return None,
        };
        (phase == self.phase).then(|| {
            Outcome::Network(Diagnosis {
                phase,
                run: self.run.clone(),
                value: value.clone(),
            })
        })
    }
}

impl Desktop {
    fn utility_ready(&self) -> bool {
        !self.exiting
            && self.confirmation.is_none()
            && !self.vm.saving
            && self.vm.pending.is_none()
            && !self.vm.unavailable
    }

    fn utility_request(&self, task: Task) -> Option<Request> {
        if !self.utility_ready() {
            return None;
        }
        let sample = self.vm.sample.as_ref()?;
        let run = sample
            .run
            .clone()
            .filter(|s| wsl_proxyctl::hyperv_desktop::run_id(s))?;
        if !task.allowed(sample.phase)
            || (task == Task::Ubuntu && sample.live["ubuntu_setup"]["available"] != true)
        {
            return None;
        }
        Some(Request {
            task,
            target: self.vm.target.clone()?,
            run,
            phase: sample.phase,
            data: None,
        })
    }
    fn run_utility(&mut self, request: Request, cx: &mut Context<Self>) {
        let task = request.task;
        if self.utility_request(task).is_none_or(|now| {
            now.target != request.target || now.run != request.run || now.phase != request.phase
        }) {
            self.vm_notice("会话已切换，请重新打开操作面板。", true);
            cx.notify();
            return;
        }
        let tx = self.vm.tx.clone();
        let thread = std::thread::Builder::new()
            .name("hyperv-tools".into())
            .spawn(move || {
                let result = request.execute(&tx);
                let _ = tx.send(Event::Utility(result));
            });
        if thread.is_ok() {
            self.vm.saving = true;
            self.vm.message = Some((false, task.progress().into()));
            if matches!(task, Task::Diagnose | Task::Repair) {
                self.vm.diagnosis = None;
            }
        } else {
            self.vm_notice("无法启动操作线程。", true)
        }
        cx.notify()
    }
    pub(super) fn finish_utility(&mut self, result: Result<Outcome, &'static str>) {
        self.vm.saving = false;
        self.vm.last = None;
        match result {
            Err(e) => self.vm_notice(e, true),
            Ok(Outcome::File(msg)) => {
                self.vm.editor = None;
                self.vm_notice(msg, false);
            }
            Ok(Outcome::UbuntuQueued(run)) => {
                if self
                    .vm
                    .sample
                    .as_ref()
                    .is_some_and(|s| s.run.as_ref() == Some(&run))
                {
                    self.vm.message = None;
                } else {
                    self.vm_notice("会话已变化，请在虚拟机详情中查看优化进度。", true);
                }
            }
            Ok(Outcome::Network(d)) => {
                if self
                    .vm
                    .sample
                    .as_ref()
                    .is_some_and(|s| s.phase == d.phase && s.run.as_ref() == Some(&d.run))
                {
                    self.vm.message = None;
                    self.vm.diagnosis = Some(d);
                } else {
                    self.vm_notice("会话已变化，请重新诊断。", true);
                }
            }
        }
    }

    fn confirm_tool(&mut self, task: Task, window: &mut Window, cx: &mut Context<Self>) {
        let Some(request) = self.utility_request(task) else {
            return;
        };
        let view = cx.entity().clone();
        let (id, title, confirm, description) = match task {
            Task::Repair => (
                "hyperv-network-repair",
                format!("修复 {} 的网络", self.vm.name),
                "确认修复",
                "仅使用这台虚拟机已保存的 sudo 账号恢复 DNS 路由、刷新缓存和接管规则，重新协商 UDP 并核对出口。连接可能短暂中断，断网保护保持启用。",
            ),
            Task::Ubuntu => (
                "hyperv-ubuntu-setup",
                format!("优化 {} 的 Ubuntu", self.vm.name),
                "开始优化",
                "使用虚拟机的 sudo 账号安装集成和命令行工具。支持 HvSocket 的 GNOME 桌面会配置增强会话。启用 GPU-P 时，GNOME 桌面改用软件渲染，应用仍可使用核显。桌面版会配置 Ghostty 和 Fcitx5 + 雾凇拼音，保留个人词库，设 Chrome 为默认浏览器后卸载 Firefox。请先关闭 Firefox 并保持接管。完成后注销并重新登录 Ubuntu 以应用桌面设置。无桌面系统跳过图形组件。",
            ),
            _ => return,
        };
        let dialog = MessageDialog::confirm(id, title, confirm, move |_, cx| {
            view.update(cx, |this, cx| {
                this.run_utility(
                    Request {
                        task,
                        target: request.target.clone(),
                        run: request.run.clone(),
                        phase: request.phase,
                        data: None,
                    },
                    cx,
                )
            });
        });
        window.open_dialog(cx, move |d, _, cx| {
            dialog.render(d, div().text_sm().child(description), cx)
        })
    }

    pub(super) fn can_use_tool(&self, task: Task) -> bool {
        self.utility_request(task).is_some()
    }

    pub(super) fn open_vm_tool(&mut self, task: Task, w: &mut Window, cx: &mut Context<Self>) {
        match task {
            Task::Upload | Task::Download => self.open_transfer(task, w, cx),
            Task::Diagnose => {
                if let Some(request) = self.utility_request(task) {
                    self.run_utility(request, cx);
                }
            }
            Task::Repair | Task::Ubuntu => self.confirm_tool(task, w, cx),
        }
    }

    pub(super) fn diagnosis_panel(&self) -> Option<Div> {
        let d = self.vm.diagnosis.as_ref()?;
        let sample = self.vm.sample.as_ref()?;
        if self.vm.unavailable
            || sample.run.as_ref() != Some(&d.run)
            || self.vm.phase() != Some(d.phase)
        {
            return None;
        }
        let (failed, message) = describe(&d.value);
        Some(if failed {
            div().child(alert("vm-network-diagnosis", AlertTone::Warning, message))
        } else {
            div().text_sm().text_color(rgb(TEAL)).child(message)
        })
    }

    fn open_transfer(&mut self, task: Task, w: &mut Window, cx: &mut Context<Self>) {
        let Some(r) = self.utility_request(task) else {
            return;
        };
        self.fill_vm(None, false, w, cx);
        let windows =
            cx.new(|cx| InputState::new(w, cx).placeholder("浏览或粘贴 Windows 完整路径"));
        let guest = cx.new(|cx| InputState::new(w, cx).placeholder("~/文件名 或 /绝对路径"));
        if task == Task::Upload {
            guest.update(cx, |s, cx| s.set_value("~", w, cx));
        }
        if let Some(f) = self.vm.editor.as_mut() {
            f.transfer = Some(Transfer {
                task,
                target: r.target,
                run: r.run,
                windows,
                guest,
            });
        }
        cx.notify()
    }
    fn pick_transfer(&mut self, dir: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(f) = self.vm.editor.as_ref().and_then(|f| f.transfer.as_ref()) else {
            return;
        };
        let field = f.windows.clone();
        let picker = cx.prompt_for_paths(PathPromptOptions {
            files: !dir,
            directories: dir,
            multiple: false,
            prompt: Some(
                if dir {
                    "选择 Windows 目录"
                } else {
                    "选择要发送的文件"
                }
                .into(),
            ),
        });
        cx.spawn_in(window, async move |view, cx| {
            let choice = picker.await;
            let _ = view.update_in(cx, |this, w, cx| {
                if this.vm.saving
                    || !this
                        .vm
                        .editor
                        .as_ref()
                        .and_then(|e| e.transfer.as_ref())
                        .is_some_and(|d| d.windows == field)
                {
                    return;
                }
                match choice {
                    Ok(Ok(Some(paths))) => {
                        if let Some(p) = paths.first() {
                            field.update(cx, |v, cx| v.set_value(p.display().to_string(), w, cx));
                            this.vm.message = None;
                        }
                    }
                    Ok(Ok(None)) => return,
                    _ => this.vm_notice("选择器未能打开，请直接输入 Windows 路径。", true),
                }
                cx.notify()
            });
        })
        .detach();
    }

    fn transfer_request(&self, cx: &App) -> Result<Request, &'static str> {
        let changed = "当前会话已变化，请关闭面板重新打开。";
        let d = self
            .vm
            .editor
            .as_ref()
            .and_then(|e| e.transfer.as_ref())
            .ok_or(changed)?;
        let mut request = self.utility_request(d.task).ok_or(changed)?;
        if request.target != d.target || request.run != d.run {
            return Err(changed);
        }
        let windows = d
            .windows
            .read(cx)
            .value()
            .trim()
            .trim_matches('"')
            .to_string();
        let guest = d.guest.read(cx).value().to_string();
        if !Path::new(&windows).is_absolute() {
            return Err("请选择文件或目录，或填写 Windows 完整路径。");
        }
        if !(matches!(guest.as_str(), "~" | ".")
            || guest.starts_with("~/")
            || guest.starts_with('/'))
        {
            return Err("虚拟机路径请使用 ~、~/文件名或 / 开头的绝对路径。");
        }
        let direction = if d.task == Task::Upload {
            "upload"
        } else {
            "download"
        };
        request.data = Some(json!({"direction":direction,"windows":windows,"guest":guest}));
        Ok(request)
    }
    pub(super) fn transfer_form(&self, d: &Transfer, cx: &Context<Self>) -> Div {
        let upload = d.task == Task::Upload;
        let busy = self.vm.saving;
        let mut tabs = div().flex().gap_2();
        for (task, id, label) in [
            (Task::Upload, "vm-send", "Windows → 虚拟机"),
            (Task::Download, "vm-receive", "虚拟机 → Windows"),
        ] {
            let button = Button::new(id)
                .small()
                .label(label)
                .disabled(busy)
                .on_click(cx.listener(move |this, _, w, cx| {
                    if let Some(d) = this.vm.editor.as_ref().and_then(|f| f.transfer.as_ref())
                        && d.task != task
                    {
                        this.open_transfer(task, w, cx)
                    }
                }));
            tabs = tabs.child(if d.task == task {
                button.primary()
            } else {
                button.outline()
            });
        }
        let mut windows = div().flex().items_end().gap_2().child(field(
            if upload {
                "Windows 文件或文件夹"
            } else {
                "Windows 接收目录"
            },
            &d.windows,
            false,
            busy,
        ));
        if upload {
            windows = windows.child(
                Button::new("file-browse")
                    .outline()
                    .disabled(busy)
                    .label("选文件")
                    .on_click(cx.listener(|this, _, w, cx| this.pick_transfer(false, w, cx))),
            );
        }
        windows = windows.child(
            Button::new("folder-browse")
                .outline()
                .disabled(busy)
                .label("选目录")
                .on_click(cx.listener(|this, _, w, cx| this.pick_transfer(true, w, cx))),
        );
        let guest = field(
            if upload {
                "虚拟机接收目录"
            } else {
                "虚拟机文件或文件夹"
            },
            &d.guest,
            false,
            busy,
        );
        let panel = div().flex().flex_col().gap_3().min_w_0().child(tabs).child(
            div()
                .text_sm()
                .child(format!("当前虚拟机 · {}", self.vm.name)),
        );
        let mut panel = if upload {
            panel.child(windows).child(guest)
        } else {
            panel.child(guest).child(windows)
        };
        panel=panel.child(div().text_sm().text_color(rgb(MUTED)).child("~ 表示登录用户的主目录。接收目录须已存在，传输保留原名，不覆盖同名文件或目录。暂不支持符号链接。"));
        if let Some((warn, text)) = &self.vm.message {
            panel = if *warn {
                panel.child(alert("transfer-error", AlertTone::Error, text.clone()))
            } else {
                panel.child(div().text_sm().child(text.clone()))
            }
        }
        panel = panel.child(
            div()
                .flex()
                .justify_end()
                .gap_2()
                .child(
                    Button::new("transfer-cancel")
                        .outline()
                        .disabled(busy)
                        .label("取消")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.vm.editor = None;
                            this.vm.message = None;
                            cx.notify()
                        })),
                )
                .child(
                    Button::new("transfer-submit")
                        .primary()
                        .disabled(busy)
                        .label(if busy {
                            "传输中…"
                        } else if upload {
                            "发送到虚拟机"
                        } else {
                            "接收到 Windows"
                        })
                        .on_click(
                            cx.listener(|this, _, _, cx| match this.transfer_request(cx) {
                                Ok(request) => this.run_utility(request, cx),
                                Err(e) => {
                                    this.vm_notice(e, true);
                                    cx.notify()
                                }
                            }),
                        ),
                ),
        );
        card(
            "文件传输",
            "使用这台虚拟机的终端通道，在断网模式下也能传输。",
            panel,
        )
        .flex_shrink_0()
    }
}

fn describe(v: &Value) -> (bool, String) {
    let flag = |name: &str| if v[name] == true { "正常" } else { "异常" };
    match v["phase"].as_str() {
        Some("idle") => {
            let ok = ["material", "account", "ingress", "proxy"]
                .iter()
                .all(|&k| v[k] == true);
            let proxy = if v["proxy"] == true {
                "已配置"
            } else {
                "需检查配置"
            };
            (
                !ok,
                format!(
                    "离线诊断 · 登记{}，账号{}，住宅代理{proxy}，专用入口{}。尚未启动客机，未验证公网出口。",
                    flag("material"),
                    flag("account"),
                    flag("ingress")
                ),
            )
        }
        Some("local") if v["isolated"] == true && v["login"] == true => (
            false,
            "本地模式 · 客机已确认隔离，终端已就绪。无外网符合预期，未发起公网探测。".into(),
        ),
        Some("recover") => (
            true,
            "接管进程已退出，隔离状态待确认。可用一键修复恢复隔离并关机，确认后再启动。".into(),
        ),
        Some("active")
            if v["rechecking"] == true || v["isolation"]["dns"]["rechecking"] == true =>
        {
            (
                true,
                "业务已暂停，正在重新核验住宅 DNS 和公网出口。核验通过后自动恢复。".into(),
            )
        }
        Some("active") => {
            let ok = v["passed"] == true;
            let title = match (v["repair"] == true, ok) {
                (true, true) => "修复复查通过",
                (true, false) => "修复后仍有异常",
                (false, true) => "诊断通过",
                _ => "检测到网络异常",
            };
            let route = if v["resolver_before"] == false && v["resolver"] == true {
                "已恢复"
            } else {
                flag("resolver")
            };
            let dns = |key: &str| {
                if v[key] == true {
                    format!("{} ms", v[format!("{key}_ms")].as_u64().unwrap_or(0))
                } else {
                    "失败".into()
                }
            };
            let code = v["https"]
                .as_u64()
                .map(|s| s.to_string())
                .unwrap_or_else(|| "未通过".into());
            let exit = if v["exit"] == true {
                "一致"
            } else {
                "未确认"
            };
            let udp = if v["udp"] == true {
                "已协商"
            } else {
                "未协商，已阻断"
            };
            let isolation = &v["isolation"];
            let detail = if isolation["enforced"] == true {
                let d = &isolation["dns"];
                format!(
                    " 本次会话住宅 DNS 成功 {} 次，白名单 DNS 成功 {} 次，保护期间拒绝 {} 次。",
                    d["chain_ok"], d["allowlist_ok"], d["closed"]
                )
            } else {
                " 本次未确认住宅代理隔离策略。".into()
            };
            let hint = if ok {
                ""
            } else if v["resolver"] != true {
                " 请检查终端和 sudo 账号，或执行一键修复。"
            } else {
                " 请检查住宅代理和上游可用性。"
            };
            (
                !ok,
                format!(
                    "{title} · 客机保护{}，DNS 路由{route}。UDP DNS {}，TCP DNS {}，HTTPS {code}，住宅出口{exit}。普通 UDP {udp}。{detail}{hint}",
                    flag("guard"),
                    dns("dns_udp"),
                    dns("dns_tcp")
                ),
            )
        }
        _ => (
            true,
            "未取得有效的会话心跳，无法确认网络状态。请检查这台虚拟机的接管进程。".into(),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::{Phase, Request, Target, Task, describe, json};
    #[test]
    fn tools_never_connect_offline_guests_or_repair_an_unconfirmed_session() {
        for phase in [
            Phase::Idle,
            Phase::Starting,
            Phase::Stopping,
            Phase::Verifying,
            Phase::Local,
            Phase::Recover,
            Phase::Unconfirmed,
            Phase::DeletePending,
        ] {
            assert!(!Task::Repair.allowed(phase));
            assert!(!Task::Ubuntu.allowed(phase));
            assert_eq!(Task::Download.allowed(phase), phase == Phase::Local);
        }
        assert!(Task::Repair.allowed(Phase::Active));
        assert!(Task::Ubuntu.allowed(Phase::Active));
        assert!(Task::Upload.allowed(Phase::Active));
        let r = Request {
            target: Target {
                root: r"D:\VMs\test".into(),
                vm_id: "00000000-0000-4000-8000-000000000001".into(),
            },
            task: Task::Upload,
            phase: Phase::Local,
            run: "012345abcdef".into(),
            data: Some(json!({"guest":"~/test"})),
        };
        let cmd = r.command(std::path::Path::new("controller.exe"));
        assert_eq!(
            cmd.get_args().collect::<Vec<_>>(),
            [
                "hyperv",
                "--root",
                r"D:\VMs\test",
                "--expected-vm",
                &r.target.vm_id,
                "--expected-run",
                "012345abcdef",
                "transfer"
            ]
        );
    }
    #[test]
    fn labels_separate_expected_isolation_from_unverified_networks() {
        assert!(!describe(&json!({"phase":"local","login":true,"isolated":true})).0);
        assert!(describe(&json!({"phase":"unconfirmed"})).0);
        let (bad, msg) = describe(
            &json!({"phase":"active","passed":true,"guard":true,"dns_udp":true,"dns_tcp":true,"exit":true,"resolver":true,"https":200,"udp":false}),
        );
        assert!(!bad && msg.contains("已阻断") && msg.contains("出口一致"));
    }
}
