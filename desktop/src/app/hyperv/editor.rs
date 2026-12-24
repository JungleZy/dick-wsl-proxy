//! Hyper-V drafts only exist while the associated detail pane is open.
use super::{Desktop, Event, Phase, ResultMsg, Target, explanation, vmconnect};
use crate::app::{
    components::{AlertTone, alert},
    theme::{INK, MUTED, app_rgb as rgb},
    views::card,
};
use gpui_kit::component::{
    Disableable as _, Sizable as _,
    button::{Button, ButtonVariants as _},
    checkbox::Checkbox,
    input::{Input, InputContentType, InputEvent, InputState},
};
use gpui_kit::{prelude::*, *};
use serde_json::{Value, json};
use std::{
    io::Write,
    os::windows::process::CommandExt,
    process::{Command, Stdio},
};
use windows_sys::Win32::System::Threading::{CREATE_NEW_CONSOLE, CREATE_NO_WINDOW};
use wsl_proxyctl::hyperv_desktop::catalog::{DynamicMemory, Spec};
mod existing;
mod management;
pub(super) use management::Operation;

struct NewMachine {
    name: Entity<InputState>,
    install: Entity<InputState>,
    preview: Vec<Subscription>,
    image: Entity<InputState>,
    cpus: Entity<InputState>,
    disk: Entity<InputState>,
    optimize_ubuntu: bool,
}

fn path_input(field: &Entity<InputState>, cx: &App) -> String {
    field.read(cx).value().trim().trim_matches('"').to_owned()
}

fn location_hint(name: &str, parent: &str) -> String {
    if parent.is_empty() {
        return r"默认安装到 %LOCALAPPDATA%\WSLProxyLab-HyperV\machines 下的独立目录。".into();
    }
    let base = std::path::Path::new(parent);
    if !base.is_absolute() {
        return "请填写本地磁盘的绝对路径，或点击「选择目录」。".into();
    }
    if name.is_empty() || name.contains(['\\', '/', ':']) {
        return "会在所选文件夹内新建与虚拟机同名的目录。".into();
    }
    format!("将新建 {}，不会覆盖已有目录。", base.join(name).display())
}
pub(super) struct Editor {
    pub(super) transfer: Option<super::utilities::Transfer>,
    existing: Option<existing::Existing>,
    operation: Option<management::Draft>,
    new_machine: Option<NewMachine>,
    memory: MemoryFields,
    revision: u64,
    fixed: bool,
    readonly: bool,
    username: Entity<InputState>,
    password: Entity<InputState>,
    pub(super) proxy: super::residences::Fields,
    pub(super) picking: bool,
}

struct MemoryFields {
    gpu_p: bool,
    previous_gpu: bool,
    startup: Entity<InputState>,
    enabled: bool,
    minimum: Entity<InputState>,
    maximum: Entity<InputState>,
}

impl MemoryFields {
    fn startup_gb(&self, cx: &App) -> u8 {
        self.startup.read(cx).value().trim().parse().unwrap_or(0)
    }

    fn limits(&self, cx: &App) -> Option<DynamicMemory> {
        self.enabled.then(|| DynamicMemory {
            min_gb: self.minimum.read(cx).value().trim().parse().unwrap_or(0),
            max_gb: self.maximum.read(cx).value().trim().parse().unwrap_or(0),
        })
    }

    fn gpu_control(&self, disabled: bool, cx: &Context<Desktop>) -> Div {
        div().flex().flex_col().gap_1()
            .child(Checkbox::new("vm-gpu-p")
                .label("启用 GPU-P 图形加速（实验性）")
                .checked(self.gpu_p)
                .disabled(disabled)
                .on_click(cx.listener(|this, checked, _, cx| {
                    if let Some(editor) = this.vm.editor.as_mut() {
                        editor.memory.gpu_p = *checked;
                        cx.notify();
                    }
                })))
            .child(div().text_sm().text_color(rgb(MUTED)).child(if self.gpu_p {
                "需要受支持的 Intel 核显和本机 WSL 内核。GNOME 桌面使用软件渲染，Chrome 和支持加速的应用使用核显。首次启动会断网准备驱动并重启，关闭后使用 Ubuntu 原生内核。"
            } else {
                "使用 Ubuntu 原生内核。虚拟机安全启动保持关闭。"
            }))
    }

    fn controls(&self, disabled: bool, cx: &Context<Desktop>) -> Div {
        div()
            .flex()
            .gap_3()
            .items_center()
            .min_w_0()
            .child(
                Checkbox::new("vm-dynamic-memory")
                    .label("启用动态内存")
                    .checked(self.enabled)
                    .disabled(disabled)
                    .on_click(cx.listener(|this, checked, _, cx| {
                        if let Some(editor) = this.vm.editor.as_mut() {
                            editor.memory.enabled = *checked;
                            cx.notify();
                        }
                    })),
            )
            .when(self.enabled, |row| {
                row.child(field("最小内存（GiB）", &self.minimum, false, disabled))
                    .child(field("最大内存（GiB）", &self.maximum, false, disabled))
            })
            .when(!self.enabled, |row| {
                row.child(
                    div()
                        .text_sm()
                        .text_color(rgb(MUTED))
                        .child("启用后，Hyper-V 会按需调整虚拟机的内存。"),
                )
            })
    }
}

impl Editor {
    pub(super) fn copying(&self) -> bool {
        self.operation
            .as_ref()
            .is_some_and(|o| matches!(o.mode, Operation::Clone | Operation::Restore))
    }
    pub(super) fn creating(&self) -> bool {
        self.new_machine.is_some()
    }
}

pub(super) fn field(
    label: &'static str,
    state: &Entity<InputState>,
    secret: bool,
    disabled: bool,
) -> Div {
    let mut input = Input::new(state).disabled(disabled);
    if secret {
        input = input
            .content_type(InputContentType::NewPassword)
            .mask_toggle();
    }
    div()
        .flex()
        .flex_col()
        .flex_1()
        .min_w_0()
        .gap_1()
        .child(div().text_sm().text_color(rgb(INK)).child(label))
        .child(input)
}

fn write_settings(t: &Target, run: Option<&str>, data: &Value) -> ResultMsg {
    let exe = super::super::backend::hyperv_controller()?;
    let mut cmd = Command::new(exe);
    cmd.arg("hyperv")
        .arg("--root")
        .arg(&t.root)
        .arg("--expected-vm")
        .arg(&t.vm_id);
    if let Some(run) = run {
        cmd.arg("--expected-run").arg(run);
    }
    let mut child = cmd
        .arg("configure")
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| "无法启动配置进程。")?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = serde_json::to_writer(&mut stdin, data);
        let _ = stdin.flush();
    }
    let out = child.wait_with_output().map_err(|_| "保存结果未确认。")?;
    let reply: Value =
        serde_json::from_slice(&out.stdout).map_err(|_| "没有收到有效的配置结果。")?;
    if out.status.success() && reply["step"] == "configured" && reply["result"]["saved"] == true {
        Ok(())
    } else {
        Err(explanation(reply["message"].as_str().unwrap_or_default()))
    }
}

impl Desktop {
    pub(crate) fn new_vm(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.environment_editor.is_some()
            || self.vm.editing()
            || self.vm.deleting()
            || self.vm.items.iter().any(|m| m.after.is_some())
            || self.environment_task.is_some()
            || self.confirmation.is_some()
        {
            return;
        }
        self.vm.selected = true;
        self.fill_vm(None, true, window, cx);
    }
    pub(super) fn edit_vm(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.vm.deleting() || self.vm.phase() == Some(Phase::DeletePending) {
            return;
        }
        let Some(t) = self.vm.target.clone() else {
            return;
        };
        let profile = match t.profile() {
            Ok(Some(p)) => Some(p),
            Ok(None) if !self.vm.sample.as_ref().is_some_and(|s| s.configured) => None,
            _ => {
                self.vm_notice(explanation("vm_database_error"), true);
                cx.notify();
                return;
            }
        };
        self.fill_vm(profile.as_ref(), false, window, cx);
        let run = self.vm.sample.as_ref().and_then(|s| s.run.clone());
        let spec = self.vm.spec.clone();
        if let Some(f) = self.vm.editor.as_mut() {
            let saved = profile.as_ref().and_then(|_| f.account_data(cx).ok());
            f.existing = Some(existing::Existing::new(t, run, spec, saved, window, cx));
        }
    }
    pub(super) fn fill_vm(
        &mut self,
        old: Option<&wsl_proxyctl::hyperv_desktop::settings::Profile>,
        create: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let r = old.map_or(&Value::Null, |p| &p.residential);
        let mut input = |text: &str, hint: &'static str, secret: bool| {
            let field = cx.new(|cx| InputState::new(window, cx).placeholder(hint));
            field.update(cx, |state, cx| {
                state.set_value(text.to_string(), window, cx);
                if secret {
                    state.set_masked(true, window, cx);
                }
            });
            field
        };
        let spec = self.vm.spec.as_ref().filter(|_| !create);
        let gpu_p = !create
            && self
                .vm
                .target
                .as_ref()
                .is_some_and(|t| t.gpu_p().unwrap_or(false));
        let startup = spec.map_or(4, |s| s.memory_gb);
        let dynamic = spec.and_then(|s| s.dynamic_memory);
        let limits = dynamic.unwrap_or(DynamicMemory {
            min_gb: 2,
            max_gb: startup.saturating_mul(2).min(32),
        });
        self.vm.editor = Some(Editor {
            transfer: None,
            existing: None,
            operation: None,
            new_machine: create.then(|| {
                let name = (1..=99)
                    .map(|i| format!("Ubuntu-Desktop-{i:02}"))
                    .find(|n| !self.vm.rows().any(|m| m.name.eq_ignore_ascii_case(n)))
                    .unwrap_or_default();
                let iso = r"D:\hyper-v\ubuntu-26.04.1-desktop-amd64.iso";
                NewMachine {
                    name: input(&name, "虚拟机名称", false),
                    install: input("", "留空使用默认目录，或选择存放虚拟机的文件夹", false),
                    preview: Vec::new(),
                    image: input(
                        if std::path::Path::new(iso).is_file() {
                            iso
                        } else {
                            ""
                        },
                        "Ubuntu 26.04.1 Desktop amd64 ISO 的完整路径",
                        false,
                    ),
                    cpus: input("2", "1–16", false),
                    disk: input("32", "32–512", false),
                    optimize_ubuntu: true,
                }
            }),
            memory: MemoryFields {
                gpu_p,
                previous_gpu: gpu_p,
                startup: input(&startup.to_string(), "4–32", false),
                enabled: dynamic.is_some(),
                minimum: input(&limits.min_gb.to_string(), "1 至启动内存", false),
                maximum: input(&limits.max_gb.to_string(), "启动内存至 32", false),
            },
            revision: old.map_or(0, |p| p.revision),
            fixed: old
                .is_some_and(|p| self.vm.target.as_ref().is_some_and(|t| t.username_fixed(p))),
            readonly: !create && self.vm.phase() != Some(Phase::Idle),
            username: input(old.map_or("dev", |p| &p.username), "Linux 用户名", false),
            password: input(old.map_or("", |p| &p.password), "留空自动生成", true),
            proxy: super::residences::Fields::new(r, window, cx),
            picking: false,
        });
        if let Some(n) = self.vm.editor.as_mut().and_then(|e| e.new_machine.as_mut()) {
            for input in [&n.name, &n.install] {
                n.preview.push(cx.subscribe(input, |_, _, event, cx| {
                    if matches!(event, InputEvent::Change) {
                        cx.notify()
                    }
                }));
            }
        }
        self.vm.message = None;
        cx.notify();
    }

    fn pick_vm_path(&mut self, iso: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(n) = self.vm.editor.as_ref().and_then(|e| e.new_machine.as_ref()) else {
            return;
        };
        let field = if iso { &n.image } else { &n.install }.clone();
        let image = iso
            && self
                .vm
                .editor
                .as_ref()
                .is_some_and(|f| f.operation.is_none());
        let picker = cx.prompt_for_paths(PathPromptOptions {
            files: image,
            directories: !image,
            multiple: false,
            prompt: Some(
                if image {
                    "选择 Ubuntu 安装镜像"
                } else if iso {
                    "选择 Hyper-V 备份目录"
                } else {
                    "选择 Hyper-V 安装目录"
                }
                .into(),
            ),
        });
        cx.spawn_in(window, async move |view, cx| {
            let result = picker.await;
            let _ = view.update_in(cx, |this, window, cx| {
                let Some(active) = this.vm.editor.as_ref().and_then(|e| e.new_machine.as_ref())
                else {
                    return;
                };
                let current = if iso { &active.image } else { &active.install };
                if this.vm.saving || current != &field {
                    return;
                }
                match result {
                    Ok(Ok(Some(paths))) => {
                        if let Some(path) = paths.first() {
                            field.update(cx, |f, cx| {
                                f.set_value(path.to_string_lossy().into_owned(), window, cx)
                            });
                            this.vm.message = None;
                        }
                    }
                    Ok(Ok(None)) => return,
                    _ => this.vm_notice("无法打开选择器，请直接填写完整路径。", true),
                }
                cx.notify()
            });
        })
        .detach();
    }

    fn submit_vm(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        let Some(f) = self.vm.editor.as_ref() else {
            return;
        };
        if (f.new_machine.is_none() && self.vm.phase() != Some(Phase::Idle))
            || self.vm.saving
            || self.exiting
            || self.vm.pending.is_some()
            || f.readonly
        {
            return;
        }
        let data = match f.account_data(cx) {
            Ok(data) => data,
            Err(msg) => {
                self.vm_notice(msg, true);
                cx.notify();
                return;
            }
        };
        if let Some(fields) = &f.new_machine {
            let txt = |e: &Entity<InputState>| e.read(cx).value().to_string();
            let name = txt(&fields.name).trim().to_owned();
            let spec = Spec {
                name,
                cpus: txt(&fields.cpus).trim().parse().unwrap_or(0),
                memory_gb: f.memory.startup_gb(cx),
                dynamic_memory: f.memory.limits(cx),
                disk_gb: txt(&fields.disk).trim().parse().unwrap_or(0),
            };
            let image = path_input(&fields.image, cx);
            let folder = path_input(&fields.install, cx);
            let install_parent = (!folder.is_empty()).then_some(std::path::Path::new(&folder));
            let issue = spec.validate().err().or_else(|| {
                if self
                    .vm
                    .rows()
                    .any(|v| v.name.eq_ignore_ascii_case(&spec.name))
                {
                    Some("vm_duplicate_name".into())
                } else if let Some(parent) = install_parent
                    && !parent.is_absolute()
                {
                    Some("vm_location_invalid".into())
                } else if !std::path::Path::new(&image).is_file() {
                    Some("vm_image_read".into())
                } else {
                    None
                }
            });
            if let Some(msg) = issue {
                self.vm_notice(explanation(&msg), true);
                cx.notify();
                return;
            }
            self.create_vm(
                json!({"spec":spec,"account":data,"image":image,"install_parent":install_parent,
                    "gpu_p":f.memory.gpu_p, "optimize_ubuntu":fields.optimize_ubuntu}),
                cx,
            );
            return;
        }
        self.submit_existing(data, w, cx);
    }

    pub(super) fn vm_terminal(&mut self, cx: &mut Context<Self>) {
        let Some(t) = self.vm.target.as_ref() else {
            return;
        };
        let launch = || -> ResultMsg {
            if t.registered().is_err()
                || !t.observe().is_ok_and(|s| {
                    matches!(s.phase, Phase::Active | Phase::Local)
                        && s.live["login"] == true
                        && s.run == self.vm.sample.as_ref().and_then(|v| v.run.clone())
                })
            {
                return Err("虚拟机会话已变化，请重新确认。");
            }
            let ssh = vmconnect()
                .ok_or("找不到系统目录。")?
                .with_file_name("OpenSSH")
                .join("ssh.exe");
            let cfg = t
                .terminal_dir()
                .map_err(|_| "无法读取登录配置。")?
                .join("ssh_config");
            if !cfg.is_file() {
                return Err("请先配置登录账号。");
            }
            Command::new(ssh)
                .arg("-F")
                .arg(cfg)
                .arg("hv0")
                .creation_flags(CREATE_NEW_CONSOLE)
                .spawn()
                .map_err(|_| "无法打开 Windows OpenSSH。")?;
            Ok(())
        };
        if let Err(message) = launch() {
            self.vm_notice(message, true);
        }
        cx.notify();
    }

    pub(super) fn vm_editor(&self, f: &Editor, cx: &Context<Self>) -> Div {
        if let Some(d) = &f.transfer {
            return self.transfer_form(d, cx);
        }
        if let (Some(op), Some(fields)) = (&f.operation, &f.new_machine) {
            return self.management_form(op, fields, cx);
        }
        let create = f.new_machine.is_some();
        let ro = f.readonly || (!create && self.vm.phase() != Some(Phase::Idle));
        let disabled = ro || self.vm.saving;
        if f.picking && !disabled {
            return self.residence_picker(cx);
        }
        let mut panel = div()
            .flex()
            .flex_col()
            .gap_2()
            .min_w_0()
            .when_some(f.existing.as_ref(), |panel, edit| {
                panel.children(edit.hardware_fields(&f.memory, disabled, cx))
            })
            .when_some(f.new_machine.as_ref(), |panel, n| {
                panel
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_sm()
                                    .text_color(rgb(MUTED))
                                    .child("已有虚拟机备份？可直接从备份创建新机。"),
                            )
                            .child(
                                Button::new("vm-restore-existing")
                                    .small()
                                    .outline()
                                    .label("从备份恢复")
                                    .disabled(disabled)
                                    .on_click(cx.listener(|this, _, w, cx| {
                                        this.manage_vm(Operation::Restore, w, cx)
                                    })),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .gap_3()
                            .child(field("虚拟机名称", &n.name, false, disabled))
                            .child(field("处理器（核）", &n.cpus, false, disabled))
                            .child(field("启动内存（GiB）", &f.memory.startup, false, disabled))
                            .child(field("动态磁盘（GB）", &n.disk, false, disabled)),
                    )
                    .child(f.memory.controls(disabled, cx))
                    .child(f.memory.gpu_control(disabled, cx))
                    .child(
                        div()
                            .flex()
                            .gap_2()
                            .items_end()
                            .child(field(
                                "本地安装镜像 · Ubuntu 26.04.1 Desktop amd64",
                                &n.image,
                                false,
                                disabled,
                            ))
                            .child(
                                Button::new("vm-choose-iso")
                                    .label("选择镜像")
                                    .outline()
                                    .disabled(disabled)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.pick_vm_path(true, window, cx)
                                    })),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .gap_2()
                            .items_end()
                            .child(field("安装位置", &n.install, false, disabled))
                            .child(
                                Button::new("vm-choose-location")
                                    .label("选择目录")
                                    .outline()
                                    .disabled(disabled)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.pick_vm_path(false, window, cx)
                                    })),
                            ),
                    )
                    .child(div().text_sm().text_color(rgb(MUTED)).child(location_hint(
                        n.name.read(cx).value().trim(),
                        &path_input(&n.install, cx),
                    )))
                    .child(
                        Checkbox::new("vm-optimize-ubuntu")
                            .label("首次接管后自动优化 Ubuntu")
                            .checked(n.optimize_ubuntu)
                            .disabled(disabled)
                            .on_click(cx.listener(|this, checked, _, cx| {
                                if let Some(draft) = this.vm.editor.as_mut().and_then(|e| e.new_machine.as_mut()) {
                                    draft.optimize_ubuntu = *checked;
                                    cx.notify();
                                }
                            })),
                    )
                    .child(div().text_sm().text_color(rgb(MUTED)).child(if n.optimize_ubuntu {
                        "安装 Hyper-V 集成和命令行工具。Ubuntu GNOME 桌面支持增强会话和动态分辨率。桌面版默认使用 Fcitx5 + 雾凇拼音，还会配置 Ghostty，设 Chrome 为默认浏览器后卸载 Firefox。无桌面系统跳过图形组件。下载沿用接管规则。"
                    } else {
                        "保持原始软件配置。接管后也可以从“更多”中选择“优化 Ubuntu”。"
                    }))
            })
            .child(
                div()
                    .flex()
                    .gap_3()
                    .child(field("登录用户名", &f.username, false, disabled || f.fixed))
                    .child(field("登录密码", &f.password, true, disabled)),
            )
            .child(div().text_sm().text_color(rgb(MUTED)).child(if f.fixed {
                "用户名已绑定主目录。控制台登录和 sudo 使用此密码，终端使用专用密钥。"
            } else {
                "密码留空会自动生成，保存后可点眼睛查看。首次登录配置生效后，用户名固定。"
            }))
            .child(self.residential_fields(&f.proxy, true, disabled, cx))
            .child(div().text_sm().text_color(rgb(MUTED)).child(if ro {
                "运行中仅供查看。保存好工作，关闭这台虚拟机后可以修改。"
            } else {
                "接管时会自动同步住宅出口时区。代理留空时只能本地启动，网卡保持断开，时区不变。"
            }));
        if let Some((true, msg)) = &self.vm.message {
            panel = panel.child(alert("vm-editor-error", AlertTone::Error, msg.clone()));
        } else if self.vm.saving
            && let Some((false, msg)) = &self.vm.message
        {
            panel = panel.child(div().text_sm().text_color(rgb(INK)).child(msg.clone()));
        }
        panel = panel.child(
            div()
                .flex()
                .justify_end()
                .gap_2()
                .child(
                    Button::new("vm-config-cancel")
                        .outline()
                        .label(if ro { "返回" } else { "取消" })
                        .disabled(self.vm.saving)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.vm.editor = None;
                            this.vm.message = None;
                            cx.notify();
                        })),
                )
                .when(!ro, |row| {
                    row.child(
                        Button::new("vm-config-save")
                            .primary()
                            .disabled(disabled)
                            .label(if create && self.vm.saving {
                                "安装中"
                            } else if create {
                                "创建虚拟机"
                            } else if self.vm.saving {
                                "正在保存"
                            } else {
                                "保存"
                            })
                            .on_click(cx.listener(|this, _, w, cx| this.submit_vm(w, cx))),
                    )
                }),
        );
        if create {
            card(
                "新建 Hyper-V 虚拟机",
                "使用独立磁盘，安装期间网卡断开。管理员授权后开始安装，完成后自动关机。",
                panel,
            )
        } else {
            card(
                if ro {
                    "查看虚拟机"
                } else {
                    "编辑虚拟机"
                },
                "硬件、登录账号与住宅代理",
                panel,
            )
        }
        .flex_shrink_0()
    }
}
