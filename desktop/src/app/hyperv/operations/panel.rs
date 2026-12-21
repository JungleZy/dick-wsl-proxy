//! Local, independently selected releases. The existing online updater
//! remains responsible for unattended full-package upgrades.
use super::*;
use crate::app::{backend, tray};

impl Desktop {
    fn component_blocked(&self, cx: &App) -> bool {
        self.management_locked()
            || self.target_ops.active()
            || self.exiting
            || self.updater.busy()
            || self.confirmation.is_some()
            || self.vm.editing()
            || self.environment_editor.is_some()
            || self
                .vm
                .items
                .iter()
                .any(|m| m.pending.is_some() || m.saving || m.after.is_some() || m.editor.is_some())
            || self.drafts_before_leaving(cx).pages().is_some()
    }
    pub(crate) fn detach_desktop(&mut self, cx: &mut Context<Self>) {
        if self.component_blocked(cx) {
            self.fail("请先保存编辑内容并等待当前操作结束，再退出桌面。", cx);
            return;
        }
        if !backend::separate_updates() && self.vm.ops.state.is_none() {
            self.fail("尚未连接独立后台，请稍后再试。", cx);
            return;
        }
        self.exiting = true;
        if !tray::quit_application() {
            cx.quit()
        }
    }
    fn choose_component(
        &mut self,
        role: &'static str,
        title: &'static str,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.component_blocked(cx) {
            return;
        }
        let picker = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(format!("选择完整解压目录并更新{title}").into()),
        });
        cx.spawn_in(w, async move |view, cx| {
            let Ok(Ok(Some(paths))) = picker.await else {
                return;
            };
            let Some(source) = paths.into_iter().next() else {
                return;
            };
            if !view
                .update(cx, |this, cx| {
                    if this.component_blocked(cx) {
                        this.fail("当前状态有变化，请重新选择组件。", cx);
                        return false;
                    }
                    this.vm.ops.installing = true;
                    this.vm.ops.result = None;
                    cx.notify();
                    true
                })
                .unwrap_or(false)
            {
                return;
            }
            let result = cx
                .background_executor()
                .spawn(async move {
                    let root = wsl_proxyctl::paths::data_dir()?;
                    components::select(&root, role, &source)
                })
                .await;
            let _ = view.update(cx, |this, cx| {
                this.vm.ops.installing = false;
                this.vm.ops.last = None;
                this.vm.ops.result = Some(match result {
                    Ok(id) => {
                        let note = match role {
                            "desktop" => "退出桌面并从原入口重新打开后生效。",
                            "hyperv" => "新会话使用所选版本，运行中的虚拟机保持现状。",
                            "hyperv-idle" => {
                                "所有 Hyper-V 环境空闲后自动应用。当前构建无需重复安装。"
                            }
                            _ => "所有 WSL 会话空闲后切换，保留接管中的会话。",
                        };
                        (true, format!("{title}已选择 {}。{note}", &id[..12]))
                    }
                    Err(e) => (false, format!("{title}没有更新。{e}")),
                });
                cx.notify()
            });
        })
        .detach();
    }

    pub(crate) fn component_panel(&self, cx: &Context<Self>) -> Div {
        let ops = &self.vm.ops;
        let disabled = self.component_blocked(cx);
        let line = || {
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap_2()
                .flex_wrap()
                .min_w_0()
        };
        let text = |s: String| div().text_sm().text_color(rgb(MUTED)).child(s);
        let running = ops.state.as_ref().map_or_else(
            || "连接中".to_owned(),
            |s| {
                let status = if s.error.is_some() {
                    "需要检查"
                } else if s.current.is_some() {
                    "执行中"
                } else if s.paused {
                    "等待操作结束"
                } else {
                    "运行中"
                };
                format!("{status} · PID {} · {}", s.pid, s.build)
            },
        );
        let mut panel = div()
            .flex()
            .flex_col()
            .gap_2()
            .p_3()
            .rounded(px(RADIUS_CARD))
            .border_1()
            .border_color(rgb(RULE))
            .child(
                line()
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("独立后台与组件"),
                    )
                    .child(
                        Button::new("components-detach")
                            .small()
                            .outline()
                            .label("退出桌面，保留后台")
                            .disabled(disabled || ops.state.is_none())
                            .on_click(cx.listener(|this, _, _, cx| this.detach_desktop(cx))),
                    ),
            )
            .child(text(format!("自动任务后台　{running}")));
        if let Some(e) = &ops.failed {
            panel = panel.child(div().text_sm().text_color(rgb(RUST)).child(explanation(e)));
        }
        if let Some(r) = &ops.report {
            for (i, (role, title, build, next)) in [
                ("desktop", "桌面", &r.desktop, r.next_desktop.as_ref()),
                ("hyperv", "Hyper-V", &r.hyperv, None),
                ("wsl", "WSL 后台", &r.wsl, r.next_wsl.as_ref()),
            ]
            .into_iter()
            .enumerate()
            {
                let note = next
                    .map(|v| {
                        format!(
                            "　→ {v}（{}）",
                            if role == "wsl" {
                                "待空闲"
                            } else {
                                "待重开"
                            }
                        )
                    })
                    .unwrap_or_default();
                panel = panel.child(
                    line().child(text(format!("{title}　{build}{note}"))).child(
                        Button::new(("component-pick", i))
                            .small()
                            .outline()
                            .disabled(disabled)
                            .label(format!("更新 {title}"))
                            .tooltip("选择完整解压的 Windows 发布包，仅更新这一项")
                            .on_click(cx.listener(move |this, _, w, cx| {
                                this.choose_component(role, title, w, cx)
                            })),
                    ),
                );
            }
        }
        let queued = ops.report.as_ref().and_then(|r| r.next_hyperv.clone());
        let label = queued
            .as_ref()
            .map_or("Hyper-V 空闲时更新".to_owned(), |_| {
                "取消排队".to_owned()
            });
        let note = queued.as_ref().map_or(
            "选择完整解压目录。Hyper-V 可立即更新，也可等所有虚拟机关机。".to_owned(),
            |id| format!("Hyper-V　{} 等待全部虚拟机空闲", &id[..12]),
        );
        panel = panel.child(
            line().child(text(note)).child(
                Button::new("hyperv-queue")
                    .small()
                    .outline()
                    .disabled(disabled)
                    .label(label)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        if let Some(expected) = &queued {
                            if this.component_blocked(cx) {
                                return;
                            }
                            let result = wsl_proxyctl::paths::data_dir()
                                .and_then(|p| components::cancel_queued(&p, expected));
                            this.vm.ops.result = Some(match result {
                                Ok(()) => (true, "已取消排队。".into()),
                                Err(e) => (false, e),
                            });
                            this.vm.ops.last = None;
                            cx.notify();
                        } else {
                            this.choose_component("hyperv-idle", "Hyper-V", window, cx)
                        }
                    })),
            ),
        );
        panel = panel.child(text(
            "桌面重开后生效。运行中的会话沿用原版本，WSL 在空闲后交接。".into(),
        ));
        let h = &ops.health;
        let stale = ops.unavailable.is_some() || h.at == 0;
        let summary = if stale {
            "巡检等待连接".into()
        } else {
            format!(
                "{}　共 {} 台 · 在线 {} 台 · {} 项异常",
                h.time,
                h.total,
                h.online,
                h.issues.len()
            )
        };
        let heading = div()
            .flex()
            .items_center()
            .gap_2()
            .child(
                Button::new("patrol-now")
                    .small()
                    .outline()
                    .label("立即巡检")
                    .disabled(ops.state.is_none())
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.vm.ops.result = Some(match manager::request_patrol() {
                            Ok(()) => (true, "已请求巡检，请查看最近巡检时间。".into()),
                            Err(e) => (false, explanation(&e).into()),
                        });
                        this.vm.ops.last = None;
                        cx.notify()
                    })),
            )
            .child(
                Button::new("patrol-history")
                    .small()
                    .outline()
                    .label("巡检与升级日志")
                    .on_click(
                        cx.listener(|this, _, window, cx| this.show_hyperv_logs(false, window, cx)),
                    ),
            );
        panel = panel
            .child(
                line()
                    .mt_1()
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("后台健康巡检"),
                    )
                    .child(heading),
            )
            .child(
                div()
                    .text_sm()
                    .text_color(rgb(if stale || !h.issues.is_empty() {
                        RUST
                    } else {
                        TEAL
                    }))
                    .child(summary),
            );
        for item in h.issues.iter().take(3) {
            panel = panel.child(div().text_sm().text_color(rgb(RUST)).child(item.clone()))
        }
        if !h.last.is_empty() {
            panel = panel.child(text(format!("最近升级　{}", h.last)))
        }
        let notify = if !self.system_notifications {
            "系统通知已关闭"
        } else if h.delivery.is_empty() {
            "系统通知已开启"
        } else {
            &h.delivery
        };
        panel = panel.child(text(format!("每 5 秒巡检 · {notify} · 退出桌面后继续运行")));
        if ops.installing {
            panel = panel.child(text("正在核对文件并安装组件…".into()))
        }
        if let Some((ok, message)) = &ops.result {
            panel = panel.child(
                div()
                    .text_sm()
                    .text_color(rgb(if *ok { TEAL } else { RUST }))
                    .child(message.clone()),
            );
        }
        panel
    }
}
