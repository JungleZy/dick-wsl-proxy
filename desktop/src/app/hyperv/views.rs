mod actions;
use super::{Action, Desktop, Machine, Phase};
use crate::app::{
    components::{AlertTone, alert, badge, bytes, design_icon, icon, rate, truncated},
    theme::{
        ACCENT, ACCENT_SOFT, AMBER, DANGER_BG, HOVER, INK, MUTED, PRIMARY, RADIUS_CARD,
        RADIUS_CONTROL, RULE, RUST, SELECTED_BG, SUCCESS_BG, SURFACE, SURFACE_SOFT, TEAL,
        WARNING_BG, app_rgb as rgb,
    },
    views::{info_cell, key_value, section_rule},
};
use gpui_kit::component::{
    Disableable as _, Sizable as _,
    button::{Button, ButtonVariants as _},
};
use gpui_kit::{prelude::*, *};

fn phase_badge(phase: Option<Phase>, label: impl Into<SharedString>, rechecking: bool) -> Div {
    let (ink, bg) = match phase {
        Some(Phase::Idle) => (MUTED, SURFACE_SOFT),
        Some(Phase::Active) if !rechecking => (TEAL, SUCCESS_BG),
        Some(Phase::Recover | Phase::Unconfirmed | Phase::DeletePending) | None => {
            (RUST, DANGER_BG)
        }
        _ => (AMBER, WARNING_BG),
    };
    badge(label, ink, bg)
}

impl super::Fleet {
    pub(super) fn host_strip(&self) -> Div {
        let (host, disk) = self.host();
        let cpu = host
            .cpu
            .map(|v| format!("{v}%"))
            .unwrap_or_else(|| "—".into());
        let pair = |item: Option<(u64, u64)>| {
            item.map(|(a, b)| format!("{} / {}", bytes(a), bytes(b)))
                .unwrap_or_else(|| "—".into())
        };
        let mut row = div()
            .grid()
            .grid_cols(3)
            .gap_2()
            .min_w_0()
            .child(info_cell("Windows CPU", cpu))
            .child(info_cell("宿主可用 / 总内存", pair(host.memory)));
        if self.batch.is_some() {
            row = row.child(info_cell(
                "正在运行 / 已登记",
                format!(
                    "{} / {}",
                    self.rows().filter(|v| v.running() || v.local()).count(),
                    self.count()
                ),
            ));
        } else {
            row = row.child(info_cell("安装盘可用 / 总量", pair(disk)));
        }
        row.p_3().bg(rgb(SURFACE_SOFT)).rounded(px(RADIUS_CONTROL))
    }
    pub(crate) fn fleet_badge(&self) -> Div {
        let (phase, label) = self.headline();
        phase_badge(phase, label, self.rows().any(Machine::rechecking))
    }
}

impl Machine {
    pub(super) fn meters(&self) -> [String; 3] {
        let missing = if self.running() || self.local() {
            "等待采样"
        } else {
            "启动后读取"
        };
        let Some(v) = self
            .sample
            .as_ref()
            .filter(|_| self.running() || self.local())
            .map(|s| &s.live["resources"])
        else {
            return std::array::from_fn(|_| missing.to_owned());
        };
        let pair = |a: &str, b: &str| {
            v[a].as_u64()
                .zip(v[b].as_u64())
                .map(|(a, b)| format!("{} / {}", bytes(a), bytes(b)))
                .unwrap_or_else(|| missing.into())
        };
        [
            v["cpu"]
                .as_u64()
                .map(|n| format!("{n}%"))
                .unwrap_or_else(|| missing.into()),
            pair("memory_used", "memory_total"),
            pair("disk_free", "disk_total"),
        ]
    }
    fn ubuntu_status(&self) -> Option<Div> {
        let live = self.live().and_then(|v| v.get("ubuntu_setup"));
        let state = live.or_else(|| self.details.as_ref()?.ubuntu_setup.as_ref())?;
        let edition = match state["edition"].as_str() {
            Some("desktop") => "Ubuntu 桌面版",
            Some("headless") => "Ubuntu 无桌面版",
            _ => "Ubuntu",
        };
        let step = match state["step"].as_str() {
            Some("packages") => "软件源和命令行工具",
            Some("integration") => "Hyper-V 集成工具",
            Some("gpu_desktop") => "GPU-P 桌面渲染与应用加速",
            Some("display") => "GNOME 增强会话与动态分辨率",
            Some("display_ready") => "增强会话服务已就绪",
            Some("terminal") => "Ghostty 和字体",
            Some("pinyin") => "Fcitx5 + 雾凇拼音",
            Some("chrome") => "Chrome 安装",
            Some("defaults") => "默认浏览器设置",
            Some("firefox") => "Firefox 卸载",
            Some("complete") => "完成确认",
            _ => "连接客机和检查系统",
        };
        let (color, text) = match state["status"].as_str()? {
            "pending" => (
                MUTED,
                "Ubuntu 优化已安排，首次接管成功后开始下载。".to_owned(),
            ),
            "running" if live.is_some() => {
                (TEAL, format!("{edition} 优化中 · {step}。请保持接管。"))
            }
            "done" => {
                let mut message = format!("{edition} · 优化已完成。");
                if state["gpu_desktop"] == true
                    && self.sample.as_ref().is_some_and(|s| {
                        s.run.is_some() && s.run.as_deref() == state["run"].as_str()
                    })
                {
                    message.push_str(
                        "GPU-P 桌面设置已更新。若已登录，请保存工作、注销后重新登录 Ubuntu。",
                    );
                }
                if state["enhanced"] == true {
                    message.push_str(
                        "在控制台选择“查看 → 增强会话”，登录后拖动窗口边角可调整分辨率。",
                    );
                }
                (MUTED, message)
            }
            "running" | "interrupted" => (
                AMBER,
                format!("{edition} 上次优化中断，接管后可从“更多”重试。"),
            ),
            "failed" => (
                AMBER,
                format!(
                    "{edition} 优化未完成 · {step}。{}",
                    match state["step"].as_str() {
                        Some("gpu_desktop") =>
                            "请检查 GPU-P 驱动和客机日志 /var/log/wpl-ubuntu-setup.log，再从“更多”重试。",
                        Some("display") =>
                            "可继续使用基本会话。请检查远程登录服务是否已被占用，或从“更多”重试。",
                        Some("firefox") => "请先关闭 Firefox，再从“更多”重试。",
                        Some("pinyin") =>
                            "请检查软件源和 GitHub 下载是否可用，再从“更多”重试。详情见 /var/log/wpl-ubuntu-setup.log。",
                        Some("connect") => "请检查登录和 sudo 密码，再从“更多”重试。",
                        _ => "可从“更多”重试，客机日志见 /var/log/wpl-ubuntu-setup.log。",
                    }
                ),
            ),
            _ => return None,
        };
        Some(div().text_sm().text_color(rgb(color)).child(text))
    }

    fn system_value(&self, key: &str) -> Option<&str> {
        self.sample
            .as_ref()
            .filter(|_| self.running() || self.local())
            .and_then(|s| s.live["system"][key].as_str())
    }
    pub(super) fn zone(&self) -> (&'static str, String) {
        if self.running() {
            let zone = self
                .live()
                .and_then(|l| l["timezone"].as_str())
                .unwrap_or("本次未上报");
            return ("时区 · 住宅出口", zone.to_owned());
        }
        if self.local()
            && let Some(zone) = self.system_value("local_zone")
        {
            return ("时区 · 本地启动", zone.to_owned());
        }
        if let Some(zone) = self.details.as_ref().and_then(|d| d.last_zone.clone()) {
            return ("上次同步时区", zone);
        }
        (
            "时区",
            if self.local() {
                "本地启动未同步"
            } else if self.local_start() {
                "未配置代理"
            } else {
                "接管时同步"
            }
            .to_string(),
        )
    }
    pub(super) fn badge(&self) -> Div {
        phase_badge(self.phase(), self.label(), self.rechecking())
    }
    fn facts(&self) -> (&'static str, &'static str) {
        match self.phase() {
            Some(Phase::Idle) if self.sample.as_ref().is_some_and(|s| s.offline_confirmed) => {
                ("上次确认已关机", "上次确认网卡已断开")
            }
            Some(Phase::Local) => ("运行中", "网卡已断开 · 仅本地"),
            Some(Phase::Active) if self.rechecking() => ("运行中", "业务网络已隔离 · 自动重试"),
            Some(Phase::Active) => ("运行中", "专用网卡 · 客机保护正常"),
            Some(Phase::Recover | Phase::Unconfirmed) => ("待核实", "隔离未确认，请检查"),
            Some(Phase::Starting) => ("正在启动", "等待隔离和出口核验"),
            Some(Phase::Stopping) => ("正在关闭", "等待网卡断开确认"),
            Some(Phase::Verifying) => ("运行中", "正在测试断网保护"),
            _ => ("未核实", "未核实"),
        }
    }
}

impl Desktop {
    fn vm_action(&self, index: usize, id: &'static str, full: bool, cx: &Context<Self>) -> Button {
        let vm = &self.vm.items[index];
        let name = &vm.name;
        let action = vm.main_action();
        let title = match action {
            Some(Action::Start) if vm.sample.as_ref().is_some_and(|s| !s.configured) => "配置账号",
            Some(Action::Start) if vm.local_start() => "本地启动",
            Some(Action::Start) if !full => "启动",
            Some(Action::Stop) if !full => "关机",
            Some(Action::Recover) if !full => "恢复",
            Some(a) => a.title(),
            None if vm.pending == Some(Action::Preflight) => "预检中",
            None if vm.pending == Some(Action::Probe) => "复查中",
            None if vm.deleting() => "删除中",
            None if vm.phase() == Some(Phase::DeletePending) => "待清理",
            None => "等待",
        };
        let b = Button::new((id, index))
            .small()
            .label(title)
            .accessibility_label(format!("Hyper-V {name} {title}"))
            .disabled(
                action.is_none()
                    || self.vm.editing()
                    || self.exiting
                    || self.confirmation.is_some(),
            )
            .on_click(cx.listener(move |this, _, window, cx| {
                cx.stop_propagation();
                if let Some(action) = action
                    && this.focus_vm(index, cx)
                {
                    this.vm_prompt(action, None, window, cx);
                }
            }));
        if action == Some(Action::Start) {
            b.primary()
        } else {
            b.outline()
        }
    }

    pub(crate) fn vm_tile(&self, index: usize, home: bool, cx: &Context<Self>) -> Stateful<Div> {
        let vm = &self.vm.items[index];
        let name = &vm.name;
        let selected = !home
            && self.vm.selected
            && self.vm.index == index
            && !self.vm.editor.as_ref().is_some_and(|e| e.creating());
        let id = if home { "hyperv-home" } else { "hyperv-row" };
        let label = if home {
            "hyperv-home-button"
        } else {
            "hyperv-row-button"
        };
        let bg = if selected {
            SELECTED_BG
        } else if vm.running() {
            ACCENT_SOFT
        } else {
            SURFACE_SOFT
        };
        let row = div()
            .id((id, index))
            .role(Role::Button)
            .aria_label(format!("查看 Hyper-V 虚拟机 {name}"))
            .focusable()
            .tab_stop(true)
            .on_click(cx.listener(move |this, _, _, cx| this.select_vm(index, cx)))
            .on_key_down(cx.listener(move |this, e: &KeyDownEvent, _, cx| {
                if matches!(e.keystroke.key.as_str(), "enter" | "space") {
                    this.select_vm(index, cx);
                }
            }))
            .flex()
            .flex_col()
            .flex_shrink_0()
            .justify_between()
            .p_3()
            .gap_1()
            .bg(rgb(bg))
            .border_1()
            .border_color(rgb(if selected { PRIMARY } else { RULE }))
            .rounded(px(if home { RADIUS_CONTROL } else { RADIUS_CARD }))
            .focus_visible(|style| style.border_color(rgb(ACCENT)))
            .hover(|style| style.bg(rgb(HOVER)))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .min_w_0()
                    .child(design_icon("environment", 16., PRIMARY))
                    .child(
                        truncated("hyperv-name", name.clone())
                            .text_sm()
                            .text_color(rgb(INK))
                            .flex_1(),
                    )
                    .when(!home && vm.running(), |line| {
                        line.child(div().text_sm().text_color(rgb(MUTED)).child("Hyper-V"))
                    }),
            );
        if home {
            row.w(px(216.))
                .h_full()
                .child(
                    truncated(
                        "hyperv-subtitle",
                        format!(
                            "Hyper-V · {}",
                            vm.sample.as_ref().map_or("已登记", |s| s.proxy.as_str())
                        ),
                    )
                    .text_sm()
                    .text_color(rgb(MUTED)),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(vm.badge())
                        .child(self.vm_power_actions(index, label, false, cx)),
                )
        } else {
            row.child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .when(!vm.running(), |line| {
                        line.child(div().text_sm().text_color(rgb(MUTED)).child("Hyper-V"))
                    })
                    .child(vm.badge())
                    .child(div().flex_1())
                    .child(self.vm_power_actions(index, label, false, cx)),
            )
        }
    }

    pub(crate) fn vm_detail(&self, cx: &Context<Self>) -> Div {
        if let Some(form) = self.plan_panel(cx) {
            return form;
        }
        if let Some(batch) = &self.vm.batch {
            return self.batch_panel(batch, cx);
        }
        if let Some(form) = &self.vm.editor {
            return self.vm_editor(form, cx);
        }
        let vm = &self.vm;
        let (power, isolation) = vm.facts();
        let id = vm.target.as_ref().map_or("未读取", |t| t.vm_id.as_str());
        let run = vm
            .sample
            .as_ref()
            .and_then(|s| s.run.as_deref())
            .unwrap_or("暂无");
        let header = div()
            .flex()
            .flex_wrap()
            .gap_2()
            .items_center()
            .min_w_0()
            .flex_shrink_0()
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_w(px(144.))
                    .items_center()
                    .flex_wrap()
                    .gap_2()
                    .child(design_icon("environment", 20., ACCENT))
                    .child(
                        truncated("vm-name", vm.name.clone())
                            .text_sm()
                            .font_weight(FontWeight::SEMIBOLD),
                    )
                    .child(badge("Hyper-V", PRIMARY, ACCENT_SOFT))
                    .child(vm.badge()),
            )
            .child(self.vm_detail_actions(cx));
        let frame = |body: Div| {
            div()
                .flex()
                .flex_col()
                .gap_3()
                .p_3()
                .bg(rgb(SURFACE))
                .border_1()
                .border_color(rgb(RULE))
                .rounded(px(RADIUS_CARD))
                .h_full()
                .min_h_0()
                .min_w_0()
                .child(header)
                .child(
                    div()
                        .id(("hyperv-detail-scroll", self.vm.index))
                        .overflow_y_scroll()
                        .flex_1()
                        .min_h_0()
                        .min_w_0()
                        .child(body),
                )
        };
        let location = vm
            .target
            .as_ref()
            .map(|t| t.root.clone())
            .unwrap_or_default();
        let mut body = div()
            .flex()
            .flex_col()
            .gap_3()
            .min_w_0()
            .child(vm.host_strip())
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(div().text_sm().text_color(rgb(MUTED)).child("安装位置"))
                    .child(
                        truncated("vm-location", location.display().to_string())
                            .flex_1()
                            .text_sm()
                            .font_family(crate::app::theme::MONO_FONT),
                    )
                    .child(
                        Button::new("vm-open-location")
                            .icon(icon("icons/folder.svg"))
                            .ghost()
                            .compact()
                            .accessibility_label("打开安装位置")
                            .tooltip("打开安装位置")
                            .disabled(vm.target.is_none() || vm.unavailable || vm.deleting())
                            .on_click(cx.listener(move |_, _, _, cx| cx.reveal_path(&location))),
                    ),
            )
            .when_some(self.operation_status(), |body, status| body.child(status));
        if vm.unavailable && vm.message.is_none() {
            body = body.child(alert(
                "hyperv-reg-error",
                AlertTone::Error,
                "无法读取虚拟机登记信息，请核对本机登记目录。",
            ));
        }
        if let Some((error, text)) = &vm.message {
            body = if *error {
                body.child(alert("hyperv-error", AlertTone::Error, text.clone()))
            } else {
                body.child(div().text_sm().text_color(rgb(TEAL)).child(text.clone()))
            };
        }
        if let Some(panel) = self.diagnosis_panel() {
            body = body.child(panel);
        }
        if vm.deleting() || vm.phase() == Some(Phase::DeletePending) {
            let hint = if vm.deleting() {
                "正在核实虚拟机和专属资源，请确认 Windows 管理员授权。"
            } else {
                "上次删除未完成，部分数据可能已经清除。请点击“继续删除”清理剩余资源。"
            };
            return frame(
                body.child(alert("hyperv-deleting", AlertTone::Warning, hint))
                    .child(key_value("VMId", id.to_owned())),
            );
        }
        if matches!(vm.phase(), Some(Phase::Recover | Phase::Unconfirmed)) {
            body = body.child(alert(
                "hyperv-uncertain",
                AlertTone::Warning,
                "无法确认隔离，请优先停止或恢复这台虚拟机。",
            ));
        }
        if vm.phase() == Some(Phase::Starting) {
            body = body.child(div().text_sm().text_color(rgb(MUTED)).child(
                if vm.local_start() || vm.pending == Some(Action::Local) {
                    "等待管理员授权和客机配对。"
                } else {
                    "等待管理员授权、客机配对和出口检查。"
                },
            ));
        }
        let spec = vm.spec.as_ref();
        let details = vm.details.as_ref();
        let login = details.and_then(|d| d.username.clone()).unwrap_or_else(|| {
            if vm.sample.as_ref().is_some_and(|s| s.configured) {
                "未读取"
            } else {
                "未设置"
            }
            .to_owned()
        });
        let (zone_label, zone) = vm.zone();
        let unknown = if vm.running() || vm.local() {
            "本次未上报"
        } else {
            "启动后读取"
        };
        let kernel = vm.system_value("kernel").unwrap_or(unknown);
        let file_size = details
            .and_then(|d| d.disk_bytes)
            .map(bytes)
            .unwrap_or_else(|| "未读取".into());
        let grid = || div().grid().grid_cols(3).gap_3().min_w_0();
        let [cpu, memory, disk] = vm.meters();
        body = body.child(
            section_rule().child(
                grid()
                    .child(info_cell("客机 CPU 使用率", cpu))
                    .child(info_cell("已用 / 总内存", memory))
                    .child(info_cell("根分区可用 / 总量", disk)),
            ),
        );
        let system = grid()
            .child(info_cell("电源", power))
            .child(info_cell("登录用户", login))
            .child(info_cell(zone_label, zone))
            .child(info_cell(
                "处理器",
                spec.map_or_else(|| "—".into(), |s| format!("{} 核", s.cpus)),
            ))
            .child(info_cell(
                "内存配置",
                spec.map_or_else(|| "—".into(), super::memory_summary),
            ))
            .child(info_cell(
                "动态磁盘上限",
                spec.map_or_else(|| "—".into(), |s| format!("{} GiB", s.disk_gb)),
            ))
            .child(info_cell(
                "发行版",
                vm.system_value("distribution")
                    .unwrap_or("Ubuntu")
                    .to_owned(),
            ))
            .child(info_cell(
                "架构",
                vm.system_value("architecture")
                    .unwrap_or("x86_64")
                    .to_owned(),
            ))
            .child(info_cell("Linux 内核", kernel.to_owned()))
            .child(info_cell("磁盘文件大小", file_size))
            .child(info_cell(
                "终端",
                if vm.local() || vm.live().is_some_and(|v| v["login"] == true) {
                    "密钥登录就绪"
                } else {
                    "未连接"
                },
            ))
            .child(info_cell("客机专用地址", vm.guest.clone()));
        body = body.child(section_rule().child(system));
        if let Some(status) = vm.ubuntu_status() {
            body = body.child(status);
        }
        body = body
            .child(network_section(vm, isolation))
            .child(
                section_rule()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(key_value("VMId", id.to_owned()))
                    .child(key_value("会话编号", run.to_owned())),
            )
            .child(div().text_sm().text_color(rgb(MUTED)).child(if vm.local() {
                "本地启动保持断网，不改时区。关机后可重新接管。"
            } else if vm.running() {
                "接管时以住宅出口为准同步时区。停止接管会关闭虚拟机，请先保存工作。"
            } else {
                "接管时自动同步住宅出口时区。终端使用专用密钥，控制台和 sudo 使用登录密码。"
            }));
        frame(body)
    }
}

fn network_section(vm: &Machine, isolation: &'static str) -> Div {
    let waiting = vm.rechecking();
    let proxy = vm.sample.as_ref().map_or("未读取", |s| s.proxy.as_str());
    let details = vm.details.as_ref();
    let grid = || div().grid().grid_cols(3).gap_3().min_w_0();
    let mode = match vm.phase() {
        Some(Phase::Local) => "仅本地",
        Some(Phase::Active) if waiting => "断网重试中",
        Some(Phase::Active) => "出口已核验",
        Some(Phase::Idle) if vm.local_start() => "未配置代理",
        Some(Phase::Idle) => "接管时同步时区",
        _ => vm.label(),
    };
    let mut network = section_rule()
        .flex()
        .flex_col()
        .gap_3()
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    div()
                        .text_sm()
                        .font_weight(FontWeight::SEMIBOLD)
                        .child("网络接管"),
                )
                .child(phase_badge(vm.phase(), mode, waiting)),
        )
        .child(
            grid()
                .child(info_cell("住宅代理", proxy.to_owned()))
                .child(info_cell(
                    "专用入口",
                    if vm.local() {
                        "未启用".to_owned()
                    } else {
                        vm.ingress.clone()
                    },
                ))
                .child(info_cell("网络隔离", isolation)),
        );
    if vm.sample.as_ref().is_some_and(|s| s.proxy_ready) {
        let mut account = div().flex().flex_col().min_w_0();
        if let Some(saved) = details.and_then(|d| d.proxy.as_ref()) {
            account = account
                .child(key_value("代理服务器", saved.server.clone()))
                .child(key_value("代理用户名", saved.username.clone()))
                .child(key_value("代理密码", saved.password.clone()));
        } else {
            account = account.child(div().text_sm().text_color(rgb(MUTED)).child(
                if details.is_none() {
                    "正在读取住宅代理…"
                } else {
                    "无法读取住宅代理，请检查这台虚拟机的账号与代理配置。"
                },
            ));
        }
        if vm.live().is_none() {
            account = account.child(key_value(
                "住宅链路",
                if vm.local() {
                    "本地启动，未启用"
                } else if vm.phase() == Some(Phase::Idle) {
                    "启动接管时自动选择"
                } else {
                    "尚未确认"
                },
            ));
        }
        network = network.child(account);
    }
    if let Some(live) = vm.live() {
        if waiting {
            let reason = match live["exit_issue"].as_str() {
                Some("vm_guest_dns_udp_unavailable") => "UDP DNS 核验失败",
                Some("vm_guest_dns_tcp_unavailable") => "TCP DNS 核验失败",
                Some("vm_guest_exit_changed") => "公网出口与原住宅 IP 不符",
                Some("vm_guest_exit_unavailable") => "住宅 HTTPS 出口暂不可达",
                _ => "住宅网络正在复核",
            };
            network = network.child(div().text_sm().text_color(rgb(AMBER)).child(format!(
                "{reason}。虚拟机保持运行，业务网络已隔离。DNS 和原住宅出口核验通过后自动恢复。"
            )));
        }
        let counters = &live["counters"];
        let n = |k: &str| counters[k].as_u64().unwrap_or(0);
        let traffic = &live["traffic"];
        let path = match live["residential_path"].as_str() {
            Some("direct") => "直连住宅端点",
            Some("first_hop") => "经宿主代理",
            _ => "本次未上报",
        };
        network = network.child(
            grid()
                .child(info_cell(
                    if waiting {
                        "待核验的原出口 IP"
                    } else {
                        "公网出口 IP"
                    },
                    live["exit_ip"].as_str().unwrap_or("未上报").to_owned(),
                ))
                .child(info_cell(
                    "出口地区 / 时区",
                    format!(
                        "{} · {}",
                        live["country"]
                            .as_str()
                            .filter(|s| !s.is_empty())
                            .unwrap_or("—"),
                        live["timezone"].as_str().unwrap_or("—")
                    ),
                ))
                .child(info_cell(
                    "出口核验耗时",
                    live["exit_ms"]
                        .as_u64()
                        .map(|n| format!("{n} ms"))
                        .unwrap_or_else(|| "待复查".into()),
                ))
                .child(info_cell("住宅链路", path))
                .child(info_cell(
                    "出口核验",
                    match live["exit_retry"].as_u64().unwrap_or(0) {
                        0 => format!("{} 次一致", live["exit_checks"]),
                        attempt => match live["exit_retry_secs"].as_u64() {
                            Some(0) => format!("第 {attempt} 次复核中"),
                            Some(seconds) => format!("{seconds} 秒后第 {attempt} 次重试"),
                            None => format!("等待第 {attempt} 次重试"),
                        },
                    },
                ))
                .child(info_cell(
                    "普通 UDP",
                    if !waiting && live["udp"] == true {
                        "经代理"
                    } else {
                        "已阻断"
                    },
                ))
                .child(info_cell(
                    "HTTPS",
                    if waiting {
                        "已暂停".into()
                    } else {
                        live["https"].to_string()
                    },
                ))
                .child(info_cell(
                    "DNS 延迟",
                    if waiting {
                        "待复核".into()
                    } else {
                        format!("{} ms", live["dns_ms"])
                    },
                ))
                .child(info_cell("活动 TCP", live["active_tcp"].to_string())),
        );
        if let Some(guard) = live.get("isolation") {
            let dns = &guard["dns"];
            let state = if guard["enforced"] != true {
                "隔离异常"
            } else if dns["rechecking"] == true {
                "暂停业务，正在复核"
            } else {
                "住宅代理 + 白名单"
            };
            let ratio = |v: &serde_json::Value, key: &str| {
                format!("{} / {}", v[format!("{key}_ok")], v[key])
            };
            network = network.child(
                grid()
                    .child(info_cell("隔离策略", state))
                    .child(info_cell("住宅 DNS 成功 / 尝试", ratio(dns, "chain")))
                    .child(info_cell("白名单 DNS 成功 / 尝试", ratio(dns, "allowlist")))
                    .child(info_cell(
                        "白名单 TCP 成功 / 尝试",
                        ratio(guard, "allowlist_tcp"),
                    ))
                    .child(info_cell("保护期间拒绝 DNS", dns["closed"].to_string()))
                    .child(info_cell(
                        "拦截未授权直连",
                        guard["denied_direct"]
                            .as_u64()
                            .unwrap_or(0)
                            .saturating_add(dns["denied_direct"].as_u64().unwrap_or(0))
                            .to_string(),
                    )),
            );
        }
        let transfer = grid()
            .child(info_cell(
                "累计上传",
                bytes(traffic["tx_bytes"].as_u64().unwrap_or(0)),
            ))
            .child(info_cell(
                "累计下载",
                bytes(traffic["rx_bytes"].as_u64().unwrap_or(0)),
            ))
            .child(info_cell(
                "住宅连接",
                if live["exit_retry"].as_u64().unwrap_or(0) == 0 {
                    "已连接"
                } else {
                    "重试中"
                },
            ))
            .child(info_cell("上传速率", rate(&traffic["tx_bytes_per_sec"])))
            .child(info_cell("下载速率", rate(&traffic["rx_bytes_per_sec"])))
            .child(info_cell(
                "本次总流量",
                bytes(
                    traffic["tx_bytes"]
                        .as_u64()
                        .unwrap_or(0)
                        .saturating_add(traffic["rx_bytes"].as_u64().unwrap_or(0)),
                ),
            ))
            .child(info_cell(
                "业务代理 / 直连尝试",
                format!(
                    "{} / {}",
                    n("chain_tcp") + n("chain_udp"),
                    n("direct_tcp") + n("direct_udp")
                ),
            ))
            .child(info_cell(
                "DNS 请求",
                (n("dns_tcp") + n("dns_udp")).to_string(),
            ))
            .child(info_cell(
                "已拒绝",
                (n("rejected_tcp") + n("rejected_udp")).to_string(),
            ));
        network = network.child(section_rule().child(transfer));
    }
    network
}
