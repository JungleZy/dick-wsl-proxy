use super::*;
use crate::app::{
    components::{badge, truncated},
    theme::{
        ACCENT_SOFT, INK, MUTED, RADIUS_CARD, RADIUS_CONTROL, RULE, RUST, SURFACE, SURFACE_SOFT,
        TEAL, app_rgb as rgb,
    },
    views::{card, elapsed_label, info_cell, section_rule},
};
use gpui_kit::component::{
    Disableable as _, Sizable as _,
    button::{Button, ButtonVariants as _},
    input::Textarea,
};

fn row() -> Div {
    div().flex().items_center().gap_2().min_w_0()
}
fn col() -> Div {
    div().flex().flex_col().gap_3().min_w_0()
}
fn note(t: impl Into<SharedString>) -> Div {
    div().text_sm().text_color(rgb(MUTED)).child(t.into())
}
fn group() -> Div {
    col()
        .p_3()
        .bg(rgb(SURFACE))
        .rounded(px(RADIUS_CARD))
        .border_1()
        .border_color(rgb(RULE))
}
fn cells(values: &[(&'static str, String)]) -> Div {
    row().children(
        values
            .iter()
            .map(|(key, v)| info_cell(key, v.clone()).flex_1()),
    )
}

impl Panel {
    pub(super) fn report(&self, line: &Line) -> Option<Div> {
        if self.running.as_ref().is_some_and(|(l, _)| l == line) {
            return Some(
                note("正在检测代理连接、认证、HTTPS 出口与普通 UDP…")
                    .p_3()
                    .bg(rgb(SURFACE_SOFT))
                    .rounded(px(RADIUS_CONTROL)),
            );
        }
        let (_, r, at) = self.results.iter().find(|(l, _, _)| l == line)?;
        let (summary, bad) = probe::outcome(r);
        let value = |k: &str| {
            r[k].as_str()
                .filter(|s| !s.is_empty())
                .unwrap_or("—")
                .to_string()
        };
        let ms = |k: &str| {
            r[k].as_u64()
                .map_or_else(|| "—".to_string(), |n| format!("{n} ms"))
        };
        let path = match r["path"].as_str() {
            Some("direct") => "直连住宅代理",
            Some("first_hop") => "经前置代理",
            _ => "—",
        };
        Some(
            col()
                .p_3()
                .bg(rgb(SURFACE_SOFT))
                .rounded(px(RADIUS_CONTROL))
                .child(
                    row()
                        .justify_between()
                        .child(
                            div()
                                .text_sm()
                                .text_color(rgb(if bad { RUST } else { TEAL }))
                                .child(summary),
                        )
                        .child(note(elapsed_label(*at, "检测"))),
                )
                .when(r["path"].is_string(), |d| {
                    d.child(cells(&[
                        ("公网出口", value("ip")),
                        ("国家或地区", value("country")),
                        ("时区", value("timezone")),
                    ]))
                    .child(cells(&[
                        ("连接路径", path.into()),
                        ("连接与认证", ms("connect_ms")),
                        ("出口核验", ms("exit_ms")),
                    ]))
                    .child(
                        row()
                            .child(note("普通 UDP"))
                            .child(div().text_sm().child(probe::udp(r))),
                    )
                }),
        )
    }
}

impl Desktop {
    fn current_fields(&mut self, vm: bool) -> Option<&mut Fields> {
        if vm {
            return self.vm.editor.as_mut().map(|e| &mut e.proxy);
        }
        match &mut self.vm.lines.draft {
            Some(Draft::One { fields, .. }) => Some(fields),
            _ => None,
        }
    }
    pub(in crate::app::hyperv) fn residential_fields(
        &self,
        f: &Fields,
        vm: bool,
        disabled: bool,
        cx: &Context<Self>,
    ) -> Div {
        let line = f.line(cx).ok();
        let tools = row()
            .child(div().text_sm().child("住宅代理"))
            .children(
                [("SOCKS5", false), ("HTTP", true)]
                    .into_iter()
                    .map(|(label, http)| {
                        let b = Button::new(label)
                            .small()
                            .label(label)
                            .disabled(disabled)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let Some(f) = this.current_fields(vm) {
                                    f.http = http
                                }
                                cx.notify()
                            }));
                        if f.http == http {
                            b.primary()
                        } else {
                            b.outline()
                        }
                    }),
            )
            .child(div().flex_1())
            .when(vm && !disabled, |d| {
                d.child(
                    Button::new("choose-line")
                        .small()
                        .outline()
                        .label("从代理库选择")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.vm.lines.refresh();
                            if let Some(editor) = this.vm.editor.as_mut() {
                                editor.picking = true;
                            }
                            cx.notify()
                        })),
                )
            })
            .when(!disabled, |d| {
                d.child(
                    Button::new("probe-draft")
                        .small()
                        .outline()
                        .label("检测")
                        .disabled(self.vm.lines.running.is_some() || line.is_none())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if let Some(line) =
                                this.current_fields(vm).and_then(|f| f.line(cx).ok())
                            {
                                this.vm.lines.check(line);
                            }
                            cx.notify()
                        })),
                )
            });
        col()
            .gap_2()
            .child(tools)
            .child(
                row()
                    .gap_3()
                    .child(field("服务器地址", &f.ip, false, disabled))
                    .child(field("服务器端口", &f.port, false, disabled)),
            )
            .child(
                row()
                    .gap_3()
                    .child(field("代理用户名", &f.user, false, disabled))
                    .child(field("代理密码", &f.password, true, disabled)),
            )
            .children(
                line.as_ref()
                    .filter(|_| !disabled)
                    .and_then(|l| self.vm.lines.report(l)),
            )
    }
    fn line_rows(&self, pick: bool, cx: &Context<Self>) -> Div {
        let panel = &self.vm.lines;
        let mut rows = col().gap_1();
        for (i, item) in panel.rows().iter().enumerate() {
            let active = !pick && panel.selected == i && !panel.editing();
            let expected = item.clone();
            let busy = panel.running.as_ref().is_some_and(|(v, _)| v == &item.line);
            let id = if pick {
                "pick-residence"
            } else {
                "select-residence"
            };
            rows = rows.child(
                col()
                    .gap_1()
                    .p_2()
                    .rounded(px(RADIUS_CONTROL))
                    .border_1()
                    .border_color(rgb(if active { TEAL } else { RULE }))
                    .bg(rgb(if active { ACCENT_SOFT } else { SURFACE_SOFT }))
                    .child(
                        row()
                            .child(
                                truncated(("residence-title", i), item.name.clone())
                                    .flex_1()
                                    .text_sm()
                                    .font_weight(FontWeight::SEMIBOLD),
                            )
                            .when(busy, |d| d.child(note("检测中"))),
                    )
                    .child(
                        truncated(
                            ("residence-address", i),
                            format!("{} · {}", item.line.label(), item.line.username),
                        )
                        .text_sm()
                        .text_color(rgb(MUTED)),
                    )
                    .id((id, i))
                    .role(Role::Button)
                    .aria_label(format!(
                        "{}住宅代理 {}",
                        if pick { "选用" } else { "查看" },
                        item.name
                    ))
                    .when(!panel.editing() || pick, |d| {
                        d.cursor_pointer()
                            .hover(|s| s.border_color(rgb(TEAL)))
                            .on_click(cx.listener(move |this, _, w, cx| {
                                if this.vm.lines.rows().get(i) != Some(&expected) {
                                    return;
                                }
                                if pick {
                                    if let Some(e) = this.vm.editor.as_mut().filter(|e| e.picking) {
                                        e.proxy = Fields::new(&json!(expected.line), w, cx);
                                        e.picking = false;
                                        this.vm.message = None;
                                    }
                                } else if !this.vm.lines.editing() {
                                    this.vm.lines.selected = i;
                                    this.vm.lines.message = None;
                                }
                                cx.notify()
                            }))
                    }),
            );
        }
        if panel.rows().is_empty() {
            rows = rows.child(note("代理库为空，可在左侧「代理」页添加或导入。"));
        }
        rows
    }
    pub(in crate::app::hyperv) fn residence_picker(&self, cx: &Context<Self>) -> Div {
        let body = col()
            .child(
                row()
                    .justify_between()
                    .child(note("选择后填入表单，保存虚拟机时才会生效。"))
                    .child(
                        Button::new("close-picker")
                            .small()
                            .outline()
                            .label("返回编辑")
                            .on_click(cx.listener(|this, _, _, cx| {
                                if let Some(editor) = this.vm.editor.as_mut() {
                                    editor.picking = false
                                }
                                cx.notify();
                            })),
                    ),
            )
            .when_some(
                self.vm.lines.message.as_ref().filter(|(bad, _)| *bad),
                |d, (_, m)| d.child(note(m.clone()).text_color(rgb(RUST))),
            )
            .child(self.line_rows(true, cx));
        card("选择住宅代理", "保留当前硬件和登录账号", body).flex_shrink_0()
    }

    fn line_detail(&self, p: &Panel, cx: &Context<Self>) -> Div {
        if let Some(draft) = &p.draft {
            let form = match draft {
                Draft::One {
                    index,
                    name,
                    fields,
                } => col()
                    .child(if index.is_some() {
                        "编辑住宅代理"
                    } else {
                        "添加住宅代理"
                    })
                    .child(field("名称", name, false, false))
                    .child(self.residential_fields(fields, false, false, cx))
                    .child(note("检测使用当前填写的代理，无需先保存。")),
                Draft::Import(area) => col()
                    .child(
                        row().justify_between().child("批量导入").child(
                            Button::new("import-proxy-file")
                                .small()
                                .outline()
                                .label("选择文件")
                                .on_click(cx.listener(|this, _, w, cx| this.import_file(w, cx))),
                        ),
                    )
                    .child(note(
                        "粘贴列表或选择 UTF-8 文本文件，最大 128 KiB。每行一条，默认使用 SOCKS5。",
                    ))
                    .child(div().text_sm().child("服务器:端口:账号:密码"))
                    .child(div().text_sm().child("http://服务器:端口:账号:密码"))
                    .child(Textarea::new(area))
                    .child(note(
                        "跳过空行和完全相同的代理。任意一行格式有误时整批不写入。",
                    )),
            };
            return form.child(
                row()
                    .justify_end()
                    .child(Button::new("cancel-line").outline().label("取消").on_click(
                        cx.listener(|this, _, _, cx| {
                            this.vm.lines.draft = None;
                            this.vm.lines.message = None;
                            cx.notify()
                        }),
                    ))
                    .child(
                        Button::new("save-line")
                            .primary()
                            .label(if matches!(draft, Draft::Import(_)) {
                                "确认导入"
                            } else {
                                "保存"
                            })
                            .on_click(cx.listener(|this, _, _, cx| {
                                let result = this.vm.lines.save(cx);
                                this.vm.lines.result(result);
                                cx.notify()
                            })),
                    ),
            );
        }
        let Some(item) = p.rows().get(p.selected) else {
            return col()
                .child("暂无住宅代理")
                .child(note("添加一条线路，或从已登记的 Hyper-V 环境导入。"));
        };
        let line = &item.line;
        let report = p.report(line);
        let mut d = col()
            .child(
                row()
                    .child(
                        truncated("current-residence", item.name.clone())
                            .flex_1()
                            .font_weight(FontWeight::SEMIBOLD),
                    )
                    .child(badge(line.protocol.to_uppercase(), TEAL, ACCENT_SOFT))
                    .child(
                        Button::new("edit-line")
                            .small()
                            .outline()
                            .label("编辑")
                            .on_click(cx.listener(|this, _, w, cx| {
                                this.edit_line(Some(this.vm.lines.selected), w, cx);
                            })),
                    )
                    .child(
                        Button::new("delete-line")
                            .small()
                            .outline()
                            .label("删除")
                            .on_click(cx.listener(|this, _, w, cx| this.delete_line(w, cx))),
                    ),
            )
            .child(cells(&[
                ("服务器地址", line.ip.clone()),
                ("端口", line.port.to_string()),
            ]))
            .child(cells(&[
                ("代理用户名", line.username.clone()),
                ("代理密码", line.password.clone()),
            ]))
            .child(section_rule())
            .child(
                row().justify_between().child("线路检测").child(
                    Button::new("check-residence")
                        .primary()
                        .label(if p.running.is_some() {
                            "检测中…"
                        } else {
                            "检测代理"
                        })
                        .disabled(p.running.is_some())
                        .on_click(cx.listener(|this, _, _, cx| {
                            let p = &mut this.vm.lines;
                            if let Some(row) = p.rows().get(p.selected) {
                                p.check(row.line.clone());
                            }
                            cx.notify()
                        })),
                ),
            );
        if let Some(report) = report {
            d = d.child(report);
        }
        d.child(note("由 Windows 连接住宅代理，必要时经前置代理。检测会登录代理并查询出口、时区和 UDP 能力，不启动虚拟机。"))
    }

    pub(crate) fn residences_page(&self, cx: &Context<Self>) -> Div {
        let p = &self.vm.lines;
        let locked = p.editing() || p.book.is_none() || self.exiting;
        let header = row()
            .child(div().font_weight(FontWeight::SEMIBOLD).child("住宅代理"))
            .child(note(format!("{} 条", p.rows().len())))
            .child(div().flex_1())
            .child(
                Button::new("from-vms")
                    .small()
                    .outline()
                    .label("从环境导入")
                    .disabled(locked)
                    .on_click(cx.listener(|this, _, _, cx| {
                        let p = &mut this.vm.lines;
                        let result = machine_lines()
                            .map_err(String::from)
                            .and_then(|(v, e)| p.merge(v, e));
                        p.result(result);
                        cx.notify()
                    })),
            )
            .child(
                Button::new("import-lines")
                    .small()
                    .outline()
                    .label("批量导入")
                    .disabled(locked)
                    .on_click(cx.listener(|this, _, w, cx| {
                        this.vm.lines.draft = Some(Draft::Import(cx.new(|cx| {
                            TextareaState::new(w, cx)
                                .rows(7)
                                .placeholder("每行一条代理")
                        })));
                        this.vm.lines.message = None;
                        cx.notify()
                    })),
            )
            .child(
                Button::new("new-line")
                    .small()
                    .primary()
                    .label("添加代理")
                    .disabled(locked)
                    .on_click(cx.listener(|this, _, w, cx| this.edit_line(None, w, cx))),
            );
        let left = group().w(px(252.)).h_full().flex_shrink_0().child(
            div()
                .id("residences-list")
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .child(self.line_rows(false, cx)),
        );
        let right = group().flex_1().h_full().min_h_0().child(
            div()
                .id("residences-detail")
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .child(self.line_detail(p, cx))
                .when_some(p.message.as_ref(), |d, (bad, text)| {
                    d.child(note(text.clone()).mt_3().text_color(rgb(if *bad {
                        RUST
                    } else {
                        TEAL
                    })))
                }),
        );
        col().h_full().min_h_0().text_color(rgb(INK)).child(header)
            .child(note("新建或编辑 Hyper-V 虚拟机时可从这里选用代理。编辑和删除库中的线路不会修改现有环境。"))
            .child(div().flex().flex_1().min_h_0().gap_3().child(left).child(right))
    }
}
