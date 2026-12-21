//! Independent VM journal, including runs of machines since removed.
use super::*;
use crate::app::{model::Page, theme::AMBER};
use gpui_kit::component::input::InputEvent;
use std::path::Path;
use wsl_proxyctl::hyperv_desktop::operations::{Log, export};

const GROUPS: [&str; 8] = [
    "全部事件",
    "会话",
    "网络",
    "计划",
    "备份",
    "管理",
    "巡检",
    "升级",
];
const LEVELS: [&str; 4] = ["全部级别", "信息", "警告", "错误"];
pub(super) struct History {
    rows: Vec<Log>,
    id: Option<String>,
    group: usize,
    level: usize,
    search: Entity<InputState>,
    _listener: Subscription,
    limit: usize,
    last: Option<Instant>,
    loading: bool,
    notice: Option<(bool, String)>,
}
impl History {
    fn matches(&self, cx: &App) -> Vec<&Log> {
        let q = self.search.read(cx).value();
        self.rows
            .iter()
            .filter(|r| {
                r.matches(
                    self.id.as_deref(),
                    (self.group != 0).then_some(GROUPS[self.group]),
                    (self.level != 0).then_some(LEVELS[self.level]),
                    q.trim(),
                )
            })
            .collect()
    }
}
impl Desktop {
    pub(crate) fn show_hyperv_logs(
        &mut self,
        only_vm: bool,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let search =
            cx.new(|cx| InputState::new(w, cx).placeholder("查找机器名、会话、事件或错误码"));
        let listener = cx.subscribe(&search, |this, _, e, cx| {
            if matches!(e, InputEvent::Change) {
                if let Some(h) = &mut this.vm.ops.history {
                    h.limit = 60
                }
                cx.notify();
            }
        });
        let id = self
            .vm
            .target
            .as_ref()
            .filter(|_| only_vm)
            .map(|t| t.vm_id.clone());
        self.vm.ops.history = Some(History {
            rows: vec![],
            id,
            group: 0,
            level: 0,
            search,
            _listener: listener,
            limit: 60,
            last: None,
            loading: false,
            notice: None,
        });
        self.open_page(Page::Logs, cx);
        self.refresh_history_if_visible(cx);
    }
    pub(super) fn refresh_history_if_visible(&mut self, cx: &mut Context<Self>) {
        let Some(h) = &mut self.vm.ops.history else {
            return;
        };
        if self.page != Page::Logs
            || h.loading
            || h.last.is_some_and(|t| t.elapsed() < Duration::from_secs(4))
        {
            return;
        }
        let marker = h.search.clone();
        h.loading = true;
        cx.spawn(async move |view, cx| {
            let result = cx
                .background_executor()
                .spawn(async { Store::open()?.history() })
                .await;
            let _ = view.update(cx, |this, cx| {
                let Some(h) = &mut this.vm.ops.history else {
                    return;
                };
                if h.search != marker {
                    return;
                }
                h.loading = false;
                h.last = Some(Instant::now());
                match result {
                    Ok(rows) => h.rows = rows,
                    Err(e) => h.notice = Some((true, explanation(&e).into())),
                }
                cx.notify();
            });
        })
        .detach();
    }
    fn export_history(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        let Some(h) = &self.vm.ops.history else {
            return;
        };
        let marker = h.search.clone();
        let rows: Vec<_> = h.matches(cx).into_iter().cloned().collect();
        if rows.is_empty() {
            return;
        }
        let picker = cx.prompt_for_new_path(Path::new("."), Some("Hyper-V-logs.txt"));
        cx.spawn_in(w, async move |view, cx| {
            let Ok(Ok(Some(path))) = picker.await else {
                return;
            };
            let result = cx
                .background_executor()
                .spawn(async move {
                    export(&path, &rows.iter().collect::<Vec<_>>())
                        .map(|_| format!("已导出 {} 条 · {}", rows.len(), path.display()))
                })
                .await;
            let _ = view.update(cx, |this, cx| {
                if let Some(h) = &mut this.vm.ops.history
                    && h.search == marker
                {
                    h.notice = Some(match result {
                        Ok(msg) => (false, msg),
                        Err(e) => (true, explanation(&e).into()),
                    });
                    cx.notify();
                }
            });
        })
        .detach();
    }
    pub(crate) fn hyperv_logs(&self, w: &Window, cx: &Context<Self>) -> Option<Div> {
        let h = self.vm.ops.history.as_ref()?;
        let matches = h.matches(cx);
        let line = || {
            div()
                .flex()
                .gap_2()
                .items_center()
                .flex_wrap()
                .min_w_0()
                .text_sm()
        };
        let header = line()
            .child(
                div()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("Hyper-V 日志中心"),
            )
            .child(div().flex_1().text_color(rgb(MUTED)).child(format!(
                "匹配 {} 条 · 按 Windows 本地时间倒序",
                matches.len()
            )))
            .child(
                Button::new("hv-history-wsl")
                    .small()
                    .outline()
                    .label("WSL 日志")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.vm.ops.history = None;
                        this.open_page(Page::Logs, cx)
                    })),
            );
        let mut machines = line();
        let mut ids = vec![(None, "全部虚拟机".to_string())];
        for m in self.vm.rows() {
            if let Some(t) = &m.target {
                ids.push((Some(t.vm_id.clone()), m.name.clone()))
            }
        }
        if let Some(id) = &h.id
            && !ids.iter().any(|(v, _)| v.as_ref() == Some(id))
        {
            ids.push((Some(id.clone()), "已移除的虚拟机".into()))
        }
        for (i, (id, label)) in ids.into_iter().enumerate() {
            let selected = h.id == id;
            let b = Button::new(("history-vm", i))
                .small()
                .label(label)
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(h) = &mut this.vm.ops.history {
                        h.id = id.clone();
                        h.limit = 60;
                        cx.notify()
                    }
                }));
            machines = machines.child(if selected { b.primary() } else { b.outline() });
        }
        let mut filters = line();
        for (which, items) in [GROUPS.as_slice(), LEVELS.as_slice()]
            .into_iter()
            .enumerate()
        {
            let mut buttons = line();
            for (i, &name) in items.iter().enumerate() {
                let selected = if which == 0 {
                    h.group == i
                } else {
                    h.level == i
                };
                let b = Button::new(("history-filter", which * 10 + i))
                    .small()
                    .label(name)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(h) = &mut this.vm.ops.history {
                            if which == 0 {
                                h.group = i
                            } else {
                                h.level = i
                            }
                            h.limit = 60;
                            cx.notify()
                        }
                    }));
                buttons = buttons.child(if selected { b.primary() } else { b.ghost() });
            }
            filters = filters.child(buttons);
        }
        let controls = line()
            .child(
                div()
                    .min_w_0()
                    .flex_1()
                    .child(Input::new(&h.search).small()),
            )
            .child(
                Button::new("history-refresh")
                    .small()
                    .outline()
                    .label("刷新")
                    .disabled(h.loading)
                    .on_click(cx.listener(|this, _, _, cx| {
                        if let Some(h) = &mut this.vm.ops.history {
                            h.last = None;
                            h.notice = None;
                        }
                        this.refresh_history_if_visible(cx)
                    })),
            )
            .child(
                Button::new("history-export")
                    .small()
                    .outline()
                    .label("导出筛选结果")
                    .disabled(matches.is_empty())
                    .on_click(cx.listener(|this, _, w, cx| this.export_history(w, cx))),
            );
        let mut list = div().flex().flex_col().min_w_0().gap_1();
        if matches.is_empty() {
            list = list.child(
                div()
                    .py_3()
                    .text_sm()
                    .text_color(rgb(MUTED))
                    .child(if h.loading {
                        "正在读取…"
                    } else {
                        "没有匹配的记录。"
                    }),
            )
        }
        for r in matches.iter().take(h.limit) {
            let color = match r.level.as_str() {
                "错误" => RUST,
                "警告" => AMBER,
                _ => TEAL,
            };
            let meta = format!("{}　{}　{}　{}", r.time, r.name, r.group, r.run);
            list = list.child(
                div()
                    .py_2()
                    .border_b_1()
                    .border_color(rgb(RULE))
                    .text_sm()
                    .child(
                        line()
                            .child(div().text_color(rgb(color)).child(r.level.clone()))
                            .child(div().text_color(rgb(MUTED)).child(meta)),
                    )
                    .child(div().mt_1().child(r.text.clone())),
            );
        }
        if matches.len() > h.limit {
            list = list.child(
                Button::new("history-more")
                    .small()
                    .outline()
                    .label("加载更多")
                    .on_click(cx.listener(|this, _, _, cx| {
                        if let Some(h) = &mut this.vm.ops.history {
                            h.limit += 60;
                            cx.notify()
                        }
                    })),
            );
        }
        Some(
            div()
                .flex()
                .flex_col()
                .min_w_0()
                .p_3()
                .gap_2()
                .bg(rgb(SURFACE))
                .border_1()
                .border_color(rgb(RULE))
                .rounded(px(RADIUS_CARD))
                .child(header)
                .child(machines)
                .child(filters)
                .child(controls)
                .when_some(h.notice.clone(), |d, (bad, s)| {
                    d.child(
                        div()
                            .text_sm()
                            .text_color(rgb(if bad { RUST } else { TEAL }))
                            .child(s),
                    )
                })
                .child(
                    div()
                        .id("hyperv-journal-list")
                        .overflow_y_scroll()
                        .h((w.viewport_size().height - px(310.)).max(px(230.)))
                        .child(list),
                ),
        )
    }
}
