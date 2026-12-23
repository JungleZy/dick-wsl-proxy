//! Offline operations share the existing per-machine editor and worker queue.
use super::{
    AlertTone, Desktop, Event, MUTED, NewMachine, Phase, Target, alert, card, explanation, field,
    location_hint, path_input, rgb,
};
use gpui_kit::component::{
    Disableable as _,
    button::{Button, ButtonVariants as _},
};
use gpui_kit::{prelude::*, *};
use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader},
    os::windows::process::CommandExt,
    process::{Command, Stdio},
};
use wsl_proxyctl::hyperv_desktop::{
    catalog::{self, Spec},
    run_id,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(in super::super) enum Operation {
    Backup,
    Clone,
    Restore,
}
#[derive(Clone, Copy, Eq, PartialEq)]
enum Job {
    Resize,
    Manage(Operation),
}
impl Job {
    fn verb(self) -> &'static str {
        match self {
            Self::Resize => "resize",
            Self::Manage(Operation::Backup) => "backup",
            Self::Manage(Operation::Clone) => "clone",
            Self::Manage(Operation::Restore) => "restore",
        }
    }
}
impl Operation {
    pub(in super::super) fn title(self) -> &'static str {
        match self {
            Self::Backup => "备份",
            Self::Clone => "克隆",
            Self::Restore => "从备份恢复",
        }
    }
    fn detail(self) -> &'static str {
        match self {
            Self::Backup => {
                "将独立磁盘、登录账号和代理配置备份至新目录。请保留整个目录，在当前 Windows 账户下恢复。"
            }
            Self::Clone => {
                "复制系统、文件、账号和代理配置。副本会在断网状态下生成独立的密钥和网络配置。"
            }
            Self::Restore => {
                "选择含 backup.json 的备份目录。恢复会新建虚拟机，原机和备份都将保留。请先关闭原机。"
            }
        }
    }
}
pub(super) struct Draft {
    pub(super) mode: Operation,
    source: Option<(Target, String, Spec)>,
}
struct Request {
    mode: Job,
    identity: Option<(Target, String)>,
    input: Value,
}
fn management_command(
    exe: &std::path::Path,
    mode: Job,
    identity: Option<(Target, String)>,
) -> Result<Command, &'static str> {
    let mut cmd = Command::new(exe);
    cmd.args(["hyperv", "--root"]);
    match identity {
        Some((target, run)) if mode != Job::Manage(Operation::Restore) && run_id(&run) => {
            cmd.arg(target.root)
                .arg("--expected-vm")
                .arg(target.vm_id)
                .arg("--expected-run")
                .arg(run);
        }
        None if mode == Job::Manage(Operation::Restore) => {
            cmd.arg(catalog::pool().map_err(|_| "无法读取虚拟机目录。")?);
        }
        _ => return Err("虚拟机状态已变化，请重新打开操作面板。"),
    }
    cmd.arg(mode.verb());
    Ok(cmd)
}
fn run(request: Request, tx: &std::sync::mpsc::Sender<Event>) -> Result<Event, &'static str> {
    let mode = request.mode;
    let mut child = management_command(
        &crate::app::backend::hyperv_controller()?,
        mode,
        request.identity,
    )?
    .creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW)
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(Stdio::null())
    .spawn()
    .map_err(|_| "无法启动虚拟机管理任务。")?;
    if let Some(stdin) = child.stdin.take() {
        let _ = serde_json::to_writer(stdin, &request.input);
    }
    let mut answer = None;
    let mut error = "操作未完成，请检查虚拟机状态。";
    let mut step = String::new();
    for line in BufReader::new(child.stdout.take().ok_or(error)?)
        .lines()
        .map_while(Result::ok)
    {
        let Ok(v) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let label = v["step"].as_str().unwrap_or_default();
        if v["code"] == "hyperv" {
            error = explanation(v["message"].as_str().unwrap_or_default());
            continue;
        }
        if step == label {
            continue;
        }
        step = label.to_string();
        let progress = match label {
            "copying" => "正在复制独立磁盘，请保持源机关闭…",
            "checking_copy" => "正在逐字节核对磁盘副本的 SHA-256…",
            "personalizing" => "正在断网初始化新机，请确认管理员授权…",
            "growing" => "正在扩展客机根分区，请确认管理员授权…",
            "created" | "resized" | "backed_up" => {
                answer = Some(v);
                continue;
            }
            _ => continue,
        };
        let _ = tx.send(Event::Progress(progress));
    }
    if !child.wait().is_ok_and(|s| s.success()) {
        return Err(error);
    }
    let v = answer.ok_or(error)?;
    let value = &v["result"];
    match mode {
        Job::Resize if v["step"] == "resized" => Ok(Event::Maintenance(Ok(
            "资源配置已更新并核验，虚拟机已关机。".into(),
        ))),
        Job::Manage(Operation::Backup) if v["step"] == "backed_up" && value["verified"] == true => {
            let dir = value["directory"].as_str().ok_or(error)?;
            Ok(Event::Maintenance(Ok(format!("备份已校验，保存在 {dir}"))))
        }
        Job::Manage(Operation::Clone | Operation::Restore) if v["step"] == "created" => {
            let id = value["vm_id"].as_str().ok_or(error)?;
            let found = catalog::catalog()
                .ok()
                .and_then(|list| list.into_iter().find(|e| e.target.vm_id == id));
            Ok(Event::Created(Ok((found, true))))
        }
        _ => Err(error),
    }
}

pub(super) fn resize(
    target: Target,
    run_id: String,
    before: Spec,
    after: Spec,
    gpu_p: Option<bool>,
    tx: &std::sync::mpsc::Sender<Event>,
) -> Result<Event, &'static str> {
    run(
        Request {
            mode: Job::Resize,
            identity: Some((target, run_id)),
            input: json!({"before":before,"after":after,"gpu_p":gpu_p}),
        },
        tx,
    )
}

impl Desktop {
    pub(in super::super) fn manage_vm(
        &mut self,
        mode: Operation,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.vm.saving
            || self.vm.pending.is_some()
            || self.exiting
            || self.confirmation.is_some()
        {
            return;
        }
        let source = if mode == Operation::Restore {
            None
        } else {
            let Some(t) = self.vm.target.clone() else {
                return;
            };
            let Some(original) = self.vm.spec.clone() else {
                return;
            };
            let Some(run) = self.vm.sample.as_ref().and_then(|s| s.run.clone()) else {
                return;
            };
            if self.vm.phase() != Some(Phase::Idle) {
                return;
            }
            Some((t, run, original))
        };
        let mut name = if mode == Operation::Restore {
            "Ubuntu-Restored".to_owned()
        } else {
            self.vm.name.clone()
        };
        if mode == Operation::Clone {
            name.truncate(24);
            name.push_str("-Copy");
        }
        if matches!(mode, Operation::Restore | Operation::Clone) {
            let base = name.clone();
            for n in 2..=65 {
                if !self.vm.rows().any(|v| v.name.eq_ignore_ascii_case(&name)) {
                    break;
                }
                name = format!("{base}-{n}");
            }
        }
        self.fill_vm(None, true, window, cx);
        let Some(form) = self.vm.editor.as_mut() else {
            return;
        };
        if let Some(n) = form.new_machine.as_mut() {
            n.name.update(cx, |f, cx| f.set_value(name, window, cx));
            n.image = cx.new(|cx| {
                super::InputState::new(window, cx).placeholder("请选择备份文件夹或填写完整路径")
            });
        }
        form.operation = Some(Draft { mode, source });
        cx.notify();
    }

    fn management_request(&self, cx: &App) -> Result<Request, &'static str> {
        let editor = self.vm.editor.as_ref().ok_or("请重新打开面板。")?;
        let d = editor.operation.as_ref().ok_or("请选择操作。")?;
        let n = editor.new_machine.as_ref().ok_or("请重新填写。")?;
        let mode = d.mode;
        let identity = if let Some((t, run, before)) = &d.source {
            if self.vm.target.as_ref() != Some(t)
                || self.vm.phase() != Some(Phase::Idle)
                || self.vm.sample.as_ref().and_then(|s| s.run.as_ref()) != Some(run)
                || self.vm.spec.as_ref() != Some(before)
            {
                return Err("机器状态或配置已变化，请取消后重新选择。");
            }
            Some((t.clone(), run.clone()))
        } else {
            None
        };
        let backup = path_input(&n.image, cx);
        let dir = path_input(&n.install, cx);
        let name = n.name.read(cx).value().trim().to_owned();
        if matches!(mode, Operation::Backup | Operation::Restore)
            && !std::path::Path::new(&backup).is_absolute()
        {
            return Err("请选择本地备份文件夹。");
        }
        let input = match mode {
            Operation::Backup => json!({"directory":backup}),
            Operation::Clone | Operation::Restore => {
                let spec = Spec {
                    name,
                    cpus: 2,
                    memory_gb: 4,
                    dynamic_memory: None,
                    disk_gb: 32,
                };
                spec.validate().map_err(|s| explanation(&s))?;
                if self
                    .vm
                    .rows()
                    .any(|m| m.name.eq_ignore_ascii_case(&spec.name))
                {
                    return Err(explanation("vm_duplicate_name"));
                }
                let parent = (!dir.is_empty()).then_some(std::path::Path::new(&dir));
                catalog::machine_root(
                    &catalog::pool().map_err(|_| "无法定位虚拟机目录。")?,
                    1,
                    &spec,
                    parent,
                )
                .map_err(|s| explanation(&s))?;
                let dest = json!({"name":spec.name,"install_parent":parent});
                if mode == Operation::Clone {
                    dest
                } else {
                    json!({"backup":backup,"destination":dest})
                }
            }
        };
        Ok(Request {
            mode: Job::Manage(mode),
            identity,
            input,
        })
    }

    fn submit_management(&mut self, cx: &mut Context<Self>) {
        if self.vm.saving || self.exiting || self.vm.pending.is_some() {
            return;
        }
        let request = match self.management_request(cx) {
            Ok(request) => request,
            Err(error) => {
                self.vm_notice(error, true);
                cx.notify();
                return;
            }
        };
        let tx = self.vm.tx.clone();
        let scheduled = std::thread::Builder::new()
            .name("hyperv-maintenance".into())
            .spawn(move || {
                let result = run(request, &tx).unwrap_or_else(|e| Event::Maintenance(Err(e)));
                let _ = tx.send(result);
            });
        if scheduled.is_ok() {
            self.vm.saving = true;
            self.vm.message = Some((false, "正在核对离线状态，请留意管理员授权窗口…".into()));
        } else {
            self.vm_notice("无法启动操作线程。", true);
        }
        cx.notify();
    }

    pub(super) fn management_form(&self, d: &Draft, n: &NewMachine, cx: &Context<Self>) -> Div {
        let disabled = self.vm.saving;
        let mut panel = div().flex().flex_col().min_w_0().gap_3();
        if let Some((_, _, spec)) = &d.source {
            panel = panel.child(div().text_sm().child(format!(
                "{}   ·   {} 核   ·   内存{}   ·   {} GB 磁盘",
                spec.name,
                spec.cpus,
                super::super::memory_summary(spec),
                spec.disk_gb
            )));
        }
        if matches!(d.mode, Operation::Backup | Operation::Restore) {
            let label = if d.mode == Operation::Backup {
                "备份保存位置（自动新建子目录）"
            } else {
                "备份来源（包含 backup.json）"
            };
            panel = panel.child(
                div()
                    .flex()
                    .items_end()
                    .gap_2()
                    .child(field(label, &n.image, false, disabled))
                    .child(
                        Button::new("vm-pick-backup")
                            .outline()
                            .disabled(disabled)
                            .label("选择目录")
                            .on_click(cx.listener(|this, _, w, cx| this.pick_vm_path(true, w, cx))),
                    ),
            );
        }
        if matches!(d.mode, Operation::Clone | Operation::Restore) {
            panel = panel
                .child(field("新虚拟机名称", &n.name, false, disabled))
                .child(
                    div()
                        .flex()
                        .items_end()
                        .gap_2()
                        .child(field("安装位置（可选）", &n.install, false, disabled))
                        .child(
                            Button::new("vm-copy-location")
                                .outline()
                                .disabled(disabled)
                                .label("选择目录")
                                .on_click(
                                    cx.listener(|this, _, w, cx| this.pick_vm_path(false, w, cx)),
                                ),
                        ),
                )
                .child(div().text_sm().text_color(rgb(MUTED)).child(location_hint(
                    n.name.read(cx).value().trim(),
                    &path_input(&n.install, cx),
                )))
                .child(div().text_sm().text_color(rgb(MUTED)).child(
                    "新机继承登录账号和住宅代理。若需要不同出口，请在接管前修改新机的代理。",
                ));
        }
        if let Some((warning, text)) = &self.vm.message {
            panel = if *warning {
                panel.child(alert("vm-management-alert", AlertTone::Error, text.clone()))
            } else {
                panel.child(div().text_sm().child(text.clone()))
            };
        }
        let submit = match d.mode {
            Operation::Clone => "创建克隆",
            Operation::Backup => "开始备份",
            Operation::Restore => "恢复为新机",
        };
        panel = panel.child(
            div()
                .flex()
                .justify_end()
                .gap_2()
                .child(
                    Button::new("vm-maintenance-cancel")
                        .outline()
                        .disabled(disabled)
                        .label("取消")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.vm.editor = None;
                            this.vm.message = None;
                            cx.notify();
                        })),
                )
                .child(
                    Button::new("vm-maintenance-apply")
                        .primary()
                        .disabled(disabled)
                        .label(if disabled { "执行中…" } else { submit })
                        .on_click(cx.listener(|this, _, _, cx| this.submit_management(cx))),
                ),
        );
        card(d.mode.title(), d.mode.detail(), panel).flex_shrink_0()
    }
}

#[cfg(test)]
mod tests {
    use super::{Job, Operation, Target, catalog, management_command};
    #[test]
    fn maintenance_binds_to_the_current_vm_except_restore() {
        let exe = std::path::Path::new("controller.exe");
        let vm = Target {
            root: r"D:\VirtualMachines\Test-Guest".into(),
            vm_id: "03717a7c-791d-4dd1-9804-f14de3b188ed".into(),
        };
        let identity = Some((vm.clone(), "012345abcdef".to_owned()));
        for mode in [
            Job::Resize,
            Job::Manage(Operation::Backup),
            Job::Manage(Operation::Clone),
        ] {
            assert!(management_command(exe, mode, None).is_err());
            assert!(management_command(exe, mode, Some((vm.clone(), "bad".into()))).is_err());
            let cmd = management_command(exe, mode, identity.clone()).unwrap();
            assert_eq!(
                cmd.get_args().collect::<Vec<_>>(),
                [
                    "hyperv",
                    "--root",
                    vm.root.to_str().unwrap(),
                    "--expected-vm",
                    &vm.vm_id,
                    "--expected-run",
                    "012345abcdef",
                    mode.verb()
                ]
            );
        }
        let restore = Job::Manage(Operation::Restore);
        assert!(management_command(exe, restore, identity).is_err());
        let cmd = management_command(exe, restore, None).unwrap();
        assert_eq!(
            cmd.get_args().collect::<Vec<_>>(),
            [
                "hyperv",
                "--root",
                catalog::pool().unwrap().to_str().unwrap(),
                "restore"
            ]
        );
    }
}
