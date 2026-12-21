//! GPUI Kit 应用外壳和页面导航。

use gpui_kit::base::Selectable as _;
use gpui_kit::component::{
    Disableable as _, Icon, IconName, Sizable as _, WindowExt as _,
    button::{Button, ButtonCustomVariant, ButtonGroup, ButtonVariants as _},
    checkbox::Checkbox,
    dialog::{Dialog, DialogEntrance, DialogFooter},
    group_box::GroupBoxVariant,
    input::{Input, Textarea},
    menu::{DropdownMenu as _, PopupMenuItem},
    progress::Progress,
    radio::{Radio, RadioGroup},
    resizable::{h_resizable, resizable_panel},
    select::Select,
    setting::{SettingGroup, SettingItem, SettingPage, Settings},
};
use gpui_kit::{prelude::*, *};
use serde_json::Value;
use std::cell::OnceCell;
use std::path::Path;
use std::rc::Rc;

use super::backend::Kind;
use super::components::{
    AlertTone, StatusTone, Tip, alert, app_icon, badge, design_icon, icon, icon_size, status_chip,
    status_dot, status_icon, text, text_tip, truncated,
};
use super::drafts::{RESIDENTIAL_PROTOCOLS, SaveScope};
use super::environment_facts::{self, Component, ComponentState, Systemd};
use super::model::{EnvironmentEditor, Field, LogFilter, Page, RuntimeLog, UiAction};
use super::state::Desktop;
use super::theme::{
    ACCENT, ACCENT_SOFT, AMBER, HOVER, INK, MONO_FONT, MUTED, PAPER, PRIMARY, RADIUS_CARD,
    RADIUS_CONTROL, RULE, RUST, SELECTED_BG, SIDEBAR_BG, SUCCESS_BG, SURFACE, SURFACE_SOFT, TEAL,
    WARNING_BG, app_rgb as rgb,
};

fn platform_distribution_count(report: Option<&Value>) -> String {
    let Some(all) = report.and_then(|value| value["distributions"].as_array()) else {
        return "未读取".into();
    };
    match report.and_then(|value| value["wsl1"].as_array()) {
        Some(wsl1) => format!("{} 个（{} 个 WSL1）", all.len(), wsl1.len()),
        None => format!("{} 个", all.len()),
    }
}

const LOG_ROW_HEIGHT: f32 = 54.;
/// 首页环境卡片底条四周的留白：卡片的圆角和底条的圆角同心（12 − 6 = 6）。
const HOME_STRIP_PADDING: f32 = 6.;

/// Editing an environment enables systemd and then terminates the distribution.
const EDIT_RESTART_WARNING: &str =
    "保存后会开启 systemd 并重启该发行版，其中正在运行的程序会被关闭，请先保存好工作。";
/// The edit form reruns the setup script; with Chrome or the input method
/// selected it resets the system language. Changing only the timezone does not.
const EDIT_LANGUAGE_NOTE: &str = "勾了 Chrome 或中文输入法时，保存会把系统语言设为 en_US（LANG=en_US.UTF-8、LANGUAGE=en_US:en）。";

/// 说明文字不占版面：一个「ⓘ」图标，鼠标移上去才显示。
pub(crate) fn info_tip(id: &'static str, text: &'static str) -> Button {
    Button::new(id)
        .icon(design_icon("info", 14., MUTED))
        .accessibility_label(text)
        .tooltip(text)
        .ghost()
        .compact()
}

pub(crate) fn card_header(title: &'static str, caption: &'static str) -> Div {
    let mut title_view = div()
        .flex()
        .flex_col()
        .gap_1()
        .child(div().text_sm().child(title));
    if !caption.is_empty() {
        title_view = title_view.child(div().text_sm().text_color(rgb(MUTED)).child(caption));
    }
    div()
        .flex()
        .items_start()
        .justify_between()
        .gap_3()
        .child(title_view)
}

/// 对话框标题：12px、常规字重。直接传字符串时组件库会用 1rem 半粗体，和正文不一致。
pub(crate) fn dialog_title(title: impl Into<SharedString>) -> Div {
    div()
        .text_sm()
        .font_weight(FontWeight::NORMAL)
        .child(title.into())
}

type DialogCallback = Rc<dyn Fn(&mut Window, &mut App)>;

/// 确认框和结果框：普通 Dialog，标题 12px 常规字重，按钮靠右、带图标，和备份、
/// 设置时区的对话框同一种样式。不用组件库的 AlertDialog（按钮居中、不带图标）。
///
/// 点遮罩不关闭，也没有右上角的 ×。Esc 和点「取消」一样走 `on_cancel` 做清理；
/// 结果框没有「取消」，Esc 和点它唯一的按钮一样。
///
/// 打开时焦点在确认按钮上，按 Enter 等于点它；危险操作的确认框焦点在「取消」上，
/// 按 Enter 等于点「取消」，要执行得用鼠标点确认按钮（决策 48）。gpui-kit 0.12 起
/// 对话框打开时会把焦点交给第一个可聚焦的控件，而「取消」排在最前；自己绑定了焦点的
/// 控件会保留焦点，所以这里给要先聚焦的按钮绑上 `focus`。
/// 点按钮时先关掉这个框再执行动作：动作可能接着弹出下一个框，先执行的话
/// 关掉的就是新弹出的那个。
#[derive(Clone)]
pub(crate) struct MessageDialog {
    id: &'static str,
    title: SharedString,
    icon: Option<(&'static str, u32)>,
    width: f32,
    ok_text: SharedString,
    ok_icon: &'static str,
    danger: bool,
    cancel: bool,
    cancel_text: &'static str,
    on_ok: DialogCallback,
    on_cancel: DialogCallback,
    /// 「取消」和确认按钮之间的第三个按钮（默认样式），例如「丢弃修改」。
    secondary: Option<(SharedString, DialogCallback)>,
    /// 打开时先聚焦的按钮的焦点句柄。构建闭包每次重建对话框都会调 `render`，
    /// 句柄第一次用时创建、之后不变，否则每次重建都换一个，焦点会丢。
    focus: Rc<OnceCell<FocusHandle>>,
}

impl MessageDialog {
    /// 确认框：一段说明，「取消」和写明具体动作的确认按钮（主按钮样式）。
    pub(crate) fn confirm(
        id: &'static str,
        title: impl Into<SharedString>,
        ok_text: impl Into<SharedString>,
        on_ok: impl Fn(&mut Window, &mut App) + 'static,
    ) -> Self {
        Self {
            id,
            title: title.into(),
            icon: None,
            width: 448.,
            ok_text: ok_text.into(),
            ok_icon: "check",
            danger: false,
            cancel: true,
            cancel_text: "取消",
            on_ok: Rc::new(on_ok),
            on_cancel: Rc::new(|_, _| {}),
            secondary: None,
            focus: Rc::new(OnceCell::new()),
        }
    }

    /// 在「取消」和确认按钮之间加一个默认样式的按钮。
    pub(crate) fn secondary(
        mut self,
        label: impl Into<SharedString>,
        on_click: impl Fn(&mut Window, &mut App) + 'static,
    ) -> Self {
        self.secondary = Some((label.into(), Rc::new(on_click)));
        self
    }

    /// 结果框：宽 520px，只有一个默认样式的按钮，关掉框的方式都执行 `on_close`。
    pub(crate) fn notice(
        id: &'static str,
        title: impl Into<SharedString>,
        ok_text: impl Into<SharedString>,
        on_close: impl Fn(&mut Window, &mut App) + 'static,
    ) -> Self {
        Self {
            width: 520.,
            ok_icon: "close",
            cancel: false,
            ..Self::confirm(id, title, ok_text, on_close)
        }
    }

    pub(crate) fn cancel_text(mut self, text: &'static str) -> Self {
        self.cancel_text = text;
        self
    }

    /// 取消、按 Esc 时执行。
    pub(crate) fn on_cancel(mut self, on_cancel: impl Fn(&mut Window, &mut App) + 'static) -> Self {
        self.on_cancel = Rc::new(on_cancel);
        self
    }

    /// 不可恢复的操作：确认按钮用危险样式。
    pub(crate) fn danger(mut self) -> Self {
        self.danger = true;
        self.ok_icon = "trash";
        self
    }

    /// 标题左边的 22px 图标。
    pub(crate) fn icon(mut self, name: &'static str, color: u32) -> Self {
        self.icon = Some((name, color));
        self
    }

    pub(crate) fn render(&self, dialog: Dialog, body: impl IntoElement, cx: &mut App) -> Dialog {
        let focus = self.focus.get_or_init(|| cx.focus_handle()).clone();
        let ok = self.on_ok.clone();
        let dismiss = if self.cancel {
            self.on_cancel.clone()
        } else {
            self.on_ok.clone()
        };
        let title = match self.icon {
            Some((name, color)) => div()
                .flex()
                .items_center()
                .gap_2()
                .child(design_icon(name, 22., color))
                .child(dialog_title(self.title.clone())),
            None => dialog_title(self.title.clone()),
        };
        let mut footer = DialogFooter::new();
        if self.cancel {
            let cancel = self.on_cancel.clone();
            footer = footer.child(
                Button::new(SharedString::from(format!("{}-cancel", self.id)))
                    .icon(design_icon("close", 15., MUTED))
                    .label(self.cancel_text)
                    .when(self.danger, |button| button.track_focus(&focus))
                    .on_click(move |_, window, cx| {
                        window.close_dialog(cx);
                        cancel(window, cx);
                    }),
            );
        }
        if let Some((label, action)) = self.secondary.clone() {
            footer = footer.child(
                Button::new(SharedString::from(format!("{}-secondary", self.id)))
                    .label(label)
                    .on_click(move |_, window, cx| {
                        window.close_dialog(cx);
                        action(window, cx);
                    }),
            );
        }
        let ok_button = Button::new(SharedString::from(format!("{}-ok", self.id)))
            .label(self.ok_text.clone())
            .when(!self.danger, |button| button.track_focus(&focus))
            .on_click({
                let ok = ok.clone();
                move |_, window, cx| {
                    window.close_dialog(cx);
                    ok(window, cx);
                }
            });
        let ok_button = if self.danger {
            ok_button
                .icon(design_icon(self.ok_icon, 15., SURFACE))
                .danger()
        } else if self.cancel {
            ok_button
                .icon(design_icon(self.ok_icon, 15., SURFACE))
                .primary()
        } else {
            ok_button.icon(design_icon(self.ok_icon, 15., MUTED))
        };
        dialog
            .w(px(self.width))
            .title(title)
            .overlay(true)
            .overlay_closable(false)
            .keyboard(true)
            .close_button(false)
            // 焦点在按钮上时 Enter 由按钮自己处理；焦点不在按钮上时（例如被点到了正文）
            // 才走这里，危险操作同样当作「取消」（决策 48）。
            .on_ok({
                let danger = self.danger;
                let cancel = self.on_cancel.clone();
                move |_, window, cx| {
                    if danger {
                        cancel(window, cx);
                    } else {
                        ok(window, cx);
                    }
                    true
                }
            })
            .on_cancel(move |_, window, cx| {
                dismiss(window, cx);
                true
            })
            .child(body)
            .footer(footer.child(ok_button))
    }
}

pub(crate) fn card(title: &'static str, caption: &'static str, body: impl IntoElement) -> Div {
    div()
        .flex()
        .flex_col()
        .gap_3()
        .p_3()
        .bg(rgb(SURFACE))
        .border_1()
        .border_color(rgb(RULE))
        .rounded(px(RADIUS_CARD))
        .child(card_header(title, caption))
        .child(body)
}

/// 「刚刚检查」「3 分钟前检测」这类相对时间。
pub(crate) fn elapsed_label(at: std::time::Instant, verb: &str) -> String {
    let seconds = at.elapsed().as_secs();
    if seconds < 5 {
        format!("刚刚{verb}")
    } else if seconds < 60 {
        format!("{seconds} 秒前{verb}")
    } else if seconds < 3600 {
        format!("{} 分钟前{verb}", seconds / 60)
    } else {
        format!("{} 小时前{verb}", seconds / 3600)
    }
}

pub(crate) fn key_value(label: &'static str, value: impl Into<SharedString>) -> Div {
    div()
        .flex()
        .items_center()
        .min_h(px(38.))
        .border_b_1()
        .border_color(rgb(RULE))
        .child(
            div()
                .w(px(112.))
                .flex_shrink_0()
                .text_sm()
                .text_color(rgb(MUTED))
                .child(label),
        )
        .child(
            truncated(SharedString::from(format!("key-value-{label}")), value)
                .flex_1()
                .text_sm(),
        )
}

pub(crate) fn chart_card(
    title: &'static str,
    caption: &'static str,
    body: impl IntoElement,
) -> Div {
    card(title, caption, body)
}

const READY: (&str, u32, u32) = ("已就绪", TEAL, SUCCESS_BG);
const NOT_READ: (&str, u32, u32) = ("未读取", MUTED, SURFACE_SOFT);

/// 详情页里的一行：名称、说明、右侧状态标签。用行代替每项一个方块，页面安静得多。
fn status_line(
    label: &'static str,
    detail: impl Into<SharedString>,
    (status, color, background): (&'static str, u32, u32),
) -> Div {
    div()
        .flex()
        .items_center()
        .gap_3()
        .py_1()
        .child(div().w(px(112.)).flex_shrink_0().text_sm().child(label))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_sm()
                .text_color(rgb(MUTED))
                .child(detail.into()),
        )
        .child(badge(status, color, background))
}

/// 详情页系统信息里的一格：上面是 muted 名称，下面是等宽的值。
/// 详情「系统信息」里的一格：名称在上、值在下。值只占一行，放不下时截断，
/// 悬停看全文；九格排成三行三列，每格一样高。
pub(super) fn info_cell(label: &'static str, value: impl Into<SharedString>) -> Div {
    div()
        .flex()
        .flex_col()
        .gap_1()
        .min_w_0()
        .child(info_label(label))
        .child(
            truncated(SharedString::from(format!("info-{label}")), value)
                .font_family(MONO_FONT)
                .text_sm(),
        )
}

/// 一格的名称行：固定一行字高，时区旁边的铅笔按钮不会把下面的值顶下去。
fn info_label(label: &'static str) -> Div {
    div()
        .h(px(18.))
        .flex()
        .items_center()
        .text_sm()
        .text_color(rgb(MUTED))
        .child(label)
}

/// 两段之间的分隔线；内容放在它下面。
pub(super) fn section_rule() -> Div {
    div().pt_3().border_t_1().border_color(rgb(RULE))
}

fn theme_toggle_button(cx: &Context<Desktop>) -> Button {
    let (icon, label) = if super::theme::is_dark() {
        ("sun", "切换到白天主题")
    } else {
        ("moon", "切换到黑夜主题")
    };
    Button::new("title-theme")
        .icon(design_icon(icon, 16., MUTED))
        .accessibility_label(label)
        .tooltip(label)
        .ghost()
        .compact()
        .on_click(cx.listener(|_, _, _, cx| {
            super::theme::toggle(cx);
            cx.notify();
        }))
}

pub(crate) fn window_control_button(
    area: WindowControlArea,
    icon: IconName,
    close: bool,
) -> impl IntoElement {
    div()
        .id(if close {
            "window-close"
        } else {
            "window-minimize"
        })
        .w(px(42.))
        .h_full()
        .flex()
        .flex_shrink_0()
        .items_center()
        .justify_center()
        .text_color(rgb(INK))
        .window_control_area(area)
        .when(close, |this| {
            this.hover(|style| style.bg(rgb(RUST)).text_color(rgb(SURFACE)))
                .active(|style| style.bg(rgb(RUST)).text_color(rgb(SURFACE)))
        })
        .when(!close, |this| {
            this.hover(|style| style.bg(rgb(SURFACE_SOFT)))
                .active(|style| style.bg(rgb(RULE)))
        })
        .child(Icon::new(icon).small())
}

impl Desktop {
    fn title_bar(&self, cx: &Context<Self>) -> Div {
        div()
            .w_full()
            .h(px(42.))
            .flex()
            .items_center()
            .bg(rgb(SURFACE))
            .border_b_1()
            .border_color(rgb(RULE))
            .child(
                div()
                    .id("title-drag-region")
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .px(px(14.))
                    .h_full()
                    .flex_1()
                    .window_control_area(WindowControlArea::Drag)
                    .child(app_icon(23.))
                    .child(div().text_sm().font_weight(FontWeight::BOLD).child(
                        if super::backend::attached() {
                            "WSL Proxy · 已连接外部后台"
                        } else {
                            "WSL Proxy"
                        },
                    ))
                    // 应用名后面空一格写有几个环境在接管、几个需要恢复（决策 49）。
                    .child(self.takeover_summary().min_w_0())
                    .child(div().flex_1()),
            )
            .child(
                div()
                    .h_full()
                    .flex()
                    .flex_shrink_0()
                    .items_center()
                    .child(theme_toggle_button(cx))
                    .child(window_control_button(
                        WindowControlArea::Min,
                        IconName::WindowMinimize,
                        false,
                    ))
                    .child(window_control_button(
                        WindowControlArea::Close,
                        IconName::WindowClose,
                        true,
                    )),
            )
    }

    /// 切到某一页，并像从侧栏进入一样读这一页需要的数据。侧栏、首页主按钮和托盘菜单共用。
    pub(crate) fn open_page(&mut self, page: Page, cx: &mut Context<Self>) {
        self.select_page(page);
        match page {
            Page::Overview => self.refresh_events(cx),
            // 环境页由后台按需同步，进入页面不会唤醒未运行的发行版。
            Page::Environment | Page::Policy => {}
            Page::Residences => self.open_residences(),
            Page::Connection => self.refresh_connection_history(cx),
            Page::Logs => self.refresh_logs(cx),
            Page::Settings => self.check_wsl_platform(cx),
        }
        cx.notify();
    }

    fn nav_button(
        &self,
        page: Page,
        index: usize,
        label: &'static str,
        icon_path: &'static str,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let id = match page {
            Page::Overview => "nav-overview",
            Page::Environment => "nav-environment",
            Page::Residences => "nav-residences",
            Page::Policy => "nav-policy",
            Page::Connection => "nav-connection",
            Page::Logs => "nav-logs",
            Page::Settings => "nav-settings",
        };
        let icon_color = if self.page == page { ACCENT } else { MUTED };
        let mut button = div()
            .id(id)
            .role(Role::Button)
            .aria_label(label)
            .track_focus(&self.nav_focus[index])
            .tab_stop(true)
            .focus_visible(|style| style.border_1().border_color(rgb(ACCENT)))
            .flex()
            .items_center()
            .gap_2()
            .w_full()
            .h(px(40.))
            .px(px(6.))
            .rounded(px(RADIUS_CONTROL))
            .text_sm()
            .on_click(cx.listener(move |this, _, _, cx| this.open_page(page, cx)))
            .on_key_down(cx.listener(move |this, event: &KeyDownEvent, _, cx| {
                if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                    this.open_page(page, cx);
                }
            }));
        button = if self.page == page {
            button.bg(rgb(ACCENT_SOFT)).text_color(rgb(ACCENT))
        } else {
            button
                .text_color(rgb(INK))
                .hover(|style| style.bg(rgb(HOVER)))
        };
        button
            .child(design_icon(icon_path, 20., icon_color))
            .child(label)
    }

    /// 窗口固定 980×700，侧栏固定 88px，图标加文字。
    fn sidebar(&self, cx: &Context<Self>) -> Div {
        let pages = [
            (Page::Overview, 0, "首页", "dashboard"),
            (Page::Environment, 1, "环境", "environment"),
            (Page::Residences, 2, "代理", "residences"),
            (Page::Policy, 3, "规则", "policy"),
            (Page::Connection, 4, "连接", "connection"),
            (Page::Logs, 5, "日志", "logs"),
            (Page::Settings, 6, "设置", "settings"),
        ];
        let mut navigation = div().flex().flex_col().gap_1().px_2().pt_3();
        for (page, index, label, icon_path) in pages {
            navigation = navigation.child(self.nav_button(page, index, label, icon_path, cx));
        }
        div()
            .flex()
            .flex_col()
            .h_full()
            .w(px(88.))
            .flex_shrink_0()
            .bg(rgb(SIDEBAR_BG))
            .border_r_1()
            .border_color(rgb(RULE))
            .child(navigation)
            .child(div().flex_1())
    }

    fn status_bar(&self, cx: &Context<Self>) -> Div {
        // 后台没连上时接管可能仍在生效，和别处一样用待处理色（决策 44）。
        let online_tone = if self.status_valid {
            StatusTone::Ok
        } else {
            StatusTone::Warn
        };
        let online_label = if self.status_valid {
            "后台在线"
        } else {
            "后台未连接，点击重新连接"
        };
        // 未接管是常态，用未启用的浅灰；接管中才用绿色，两者不能长得一样。
        // 多个环境时按最坏的一个显示，悬停逐个列出（决策 44）；状态未知时接管
        // 可能仍在生效，用待处理色，不画成未接管。
        let phase_label = |phase: &str| match phase {
            "idle" => "未接管",
            "forwarding_managed" => "接管中",
            "forwarding_scoped" => "诊断转发中",
            "recovery_required" => "需要恢复",
            _ => "状态未知",
        };
        use wsl_proxyctl::hyperv_desktop::Phase;
        let overall = match (self.overall_phase(), self.vm.headline().0) {
            (_, Some(Phase::Recover)) => "recovery_required",
            ("idle", Some(Phase::Active)) => "forwarding_managed",
            ("idle", Some(Phase::Idle | Phase::Local)) => "idle",
            ("idle", _) => "unknown",
            (wsl, _) => wsl,
        };
        let idle_tone = match overall {
            "idle" => StatusTone::Off,
            "forwarding_managed" => StatusTone::Ok,
            "recovery_required" => StatusTone::Error,
            _ => StatusTone::Warn,
        };
        let owned = self.owned_sessions();
        let mut idle_tip = Tip::new("接管状态").row("状态", phase_label(overall));
        if self.vm.visible() {
            idle_tip = idle_tip.row("Hyper-V", self.vm.summary());
        }
        if owned.len() > 1 || self.vm.visible() {
            for session in &owned {
                idle_tip = idle_tip.row(
                    Self::session_name(session),
                    phase_label(session["phase"].as_str().unwrap_or("")),
                );
            }
        }
        for session in &owned {
            if let Some(reason) = super::recovery::reason(session) {
                idle_tip =
                    idle_tip.note(format!("{}：{}", Self::session_name(session), reason.short));
            }
        }
        let (storage_label, storage_tone) = if self.profile_exists {
            ("已加载", StatusTone::Ok)
        } else {
            ("待初始化", StatusTone::Off)
        };
        div()
            .h(px(34.))
            .flex()
            .items_center()
            .gap_1()
            .px_5()
            .bg(rgb(SURFACE))
            .border_t_1()
            .border_color(rgb(RULE))
            .child(
                // 和旁边四个只读图标长得一样：不用组件库的按钮，免得悬停时多出一块按钮底色。
                // 它仍是唯一能点的状态图标：鼠标手形、能用 Tab 聚焦、Enter / Space 触发。
                div()
                    .id("status-online")
                    .role(Role::Button)
                    .aria_label(online_label)
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(px(28.))
                    .rounded(px(RADIUS_CONTROL))
                    .cursor_pointer()
                    .focusable()
                    .tab_stop(true)
                    .focus_visible(|style| style.border_1().border_color(rgb(ACCENT)))
                    .child(status_chip("online", online_tone))
                    .tooltip(move |window, cx| text_tip(online_label, window, cx))
                    .on_click(cx.listener(|this, _, _, cx| this.refresh_or_reconnect(cx)))
                    .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                        if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                            this.refresh_or_reconnect(cx);
                        }
                    })),
            )
            .child(status_icon("status-idle", "idle", idle_tip, idle_tone))
            .child(status_icon(
                "status-storage",
                "storage",
                Tip::new("SQLite 配置").row("状态", storage_label),
                storage_tone,
            ))
            .children(self.health_icons())
            .child(self.status_observations())
            .child(div().flex_1())
            .children(self.update_chip(cx))
            .child(
                div()
                    .font_family(MONO_FONT)
                    .text_sm()
                    .text_color(rgb(MUTED))
                    .child(format!("v{}", env!("CARGO_PKG_VERSION"))),
            )
    }

    fn environment_progress(&self) -> Option<Div> {
        let task = self.environment_task.as_ref()?;
        let creating = task.kind == Kind::EnvironmentCreate;
        let upgrading = task.kind == Kind::EnvironmentUpgrade;
        let elapsed = task.started.elapsed();
        let action = if task.timezone_only {
            "更新时区"
        } else {
            task.kind.label()
        };
        let heading = format!("{} · {} · 已用 {} 秒", task.name, action, elapsed.as_secs());
        if task.timezone_only
            || matches!(
                task.kind,
                Kind::EnvironmentFingerprintReset
                    | Kind::EnvironmentBackup
                    | Kind::EnvironmentDelete
            )
        {
            return Some(
                div().flex().flex_col().gap_2().child(heading).child(
                    Progress::new("environment-task")
                        .loading(true)
                        .accessibility_label(action),
                ),
            );
        }
        // 文件在后台线程读，这里只用这次操作最近一次读到的结果。
        let progress = self
            .environment_progress_snapshot
            .as_ref()
            .filter(|progress| progress.epoch == task.epoch);
        let target_ready = creating && progress.is_some_and(|progress| progress.target_ready);
        let elapsed_seconds = elapsed.as_secs();
        // 只有后台写出的进度文件是真实进度。还没写出来时如实说在等，不按已用时间猜阶段和百分比；
        // 安装目录是否已建好是能直接看到的事实，可以用。
        let (percent, stage, detail) = match progress.and_then(|progress| progress.marker.clone()) {
            Some((percent, stage, detail)) => (Some(percent), stage, detail),
            None if creating && target_ready => (
                None,
                "环境目录已创建".to_owned(),
                format!("正在等待后台报告进度（已用时 {elapsed_seconds} 秒）"),
            ),
            None => (
                None,
                "等待后台报告进度".to_owned(),
                format!("后台还没有报告进度（已用时 {elapsed_seconds} 秒）"),
            ),
        };
        let reached = |threshold: u8| percent.is_some_and(|percent| percent >= threshold);
        let mut steps = if upgrading {
            // 升级只有三步，百分比由后台按 apt 的进度换算：更新软件源到 20%，下载到 50%。
            vec![
                ("更新软件源", true, reached(20)),
                ("下载软件包", true, reached(50)),
                ("安装软件包", true, false),
            ]
        } else if creating {
            vec![
                ("校验输入", true, percent.is_some() || target_ready),
                ("下载发行版", true, target_ready),
                ("安装环境", true, target_ready),
                ("初始化用户", true, false),
            ]
        } else {
            vec![("准备组件", true, reached(10))]
        };
        if !upgrading {
            steps.extend([
                (
                    "安装 zsh",
                    task.zsh,
                    reached(if creating { 90 } else { 38 }),
                ),
                (
                    "安装 Chrome",
                    task.chrome,
                    reached(if creating { 90 } else { 60 }),
                ),
                (
                    "中文输入法",
                    task.chinese,
                    reached(if creating { 90 } else { 80 }),
                ),
            ]);
            steps.push(("检查环境", true, false));
        }
        let mut step_view = div().flex().flex_col().gap_1();
        for (name, selected, done) in steps {
            let label = if selected {
                name.to_owned()
            } else {
                format!("{name} · 未选择")
            };
            step_view = step_view.child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(status_dot(if selected && done { TEAL } else { RULE }))
                    .child(
                        div()
                            .text_sm()
                            .text_color(rgb(if selected && done { INK } else { MUTED }))
                            .child(label),
                    ),
            );
        }
        // 一条进度条：有真实百分比时显示百分比，没有时只显示「进行中」的动画条。
        let bar = match percent {
            Some(percent) => div()
                .h(px(8.))
                .w_full()
                .bg(rgb(SURFACE_SOFT))
                .rounded_full()
                .child(
                    div()
                        .h(px(8.))
                        .w(relative(percent as f32 / 100.))
                        .bg(rgb(ACCENT))
                        .rounded_full(),
                )
                .into_any_element(),
            None => Progress::new("environment-stage-loading")
                .loading(true)
                .accessibility_label("正在等待后台报告进度")
                .into_any_element(),
        };
        Some(
            div()
                .flex()
                .flex_col()
                .gap_2()
                .child(heading)
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(div().text_sm().child(stage))
                        .children(percent.map(|percent| {
                            div()
                                .font_family(super::theme::MONO_FONT)
                                .text_sm()
                                .text_color(rgb(ACCENT))
                                .child(format!("{percent}%"))
                        })),
                )
                .child(bar)
                .child(div().text_sm().text_color(rgb(MUTED)).child(detail))
                .child(step_view),
        )
    }

    fn loading_dialog_body(&self) -> Div {
        let message = self.notice.clone();
        div()
            .flex()
            .flex_col()
            .gap_3()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(status_dot(ACCENT))
                    .child(div().text_sm().child(message)),
            )
            .child(
                Progress::new("operation-loading")
                    .loading(true)
                    .accessibility_label("正在加载"),
            )
            // 每个进度框都写已用时间：启动接管要一两分钟，看得到时间在走才知道没卡住。
            .children(self.operation_started.map(|started| {
                div()
                    .text_sm()
                    .text_color(rgb(MUTED))
                    .child(format!("已用 {} 秒", started.elapsed().as_secs()))
            }))
    }

    pub(crate) fn open_loading_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.loading_dialog_open {
            return;
        }
        self.loading_dialog_open = true;
        let view = cx.entity().clone();
        window.open_dialog(cx, move |dialog, _, cx| {
            let this = view.read(cx);
            let title = match this.busy {
                Some(Kind::WslUpdate) => "升级 WSL 平台",
                // 标题写在做什么，例如「启动接管」「停止并恢复」；哪个环境写在正文开头。
                Some(kind) => kind.label(),
                None if this.pending_prepare.is_some() => "启动前检查",
                None if this.reading => "正在加载",
                _ => "正在处理",
            };
            dialog
                .w(px(440.))
                .title(dialog_title(title))
                .entrance(DialogEntrance::Fade)
                .overlay(true)
                .overlay_closable(false)
                .keyboard(false)
                .close_button(false)
                .child(this.loading_dialog_body())
        });
    }

    pub(crate) fn open_environment_result_dialog(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.environment_result_dialog_open {
            return;
        }
        let Some(result) = self.environment_result_pending.take() else {
            return;
        };
        self.environment_result_dialog_open = true;
        let title = if result.success {
            "WSL 升级完成"
        } else {
            "WSL 升级失败"
        };
        let icon_color = if result.success { TEAL } else { RUST };
        let icon_name = if result.success { "check" } else { "info" };
        let message = result.message;
        let view = cx.entity().clone();
        let spec = MessageDialog::notice("environment-result", title, "知道了", move |_, cx| {
            view.update(cx, |this, cx| {
                this.environment_result_dialog_open = false;
                cx.notify();
            });
        })
        .icon(icon_name, icon_color);
        window.open_dialog(cx, move |dialog, _, cx| {
            spec.render(dialog, div().text_sm().child(message.clone()), cx)
        });
    }

    pub(crate) fn open_backup_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.dialog_error = None;
        let view = cx.entity().clone();
        window.open_dialog(cx, move |dialog, _, cx| {
            let this = view.read(cx);
            let picker_view = view.clone();
            let submit_view = view.clone();
            let cancel_view = view.clone();
            dialog
                .w(px(520.))
                .title(dialog_title("备份环境"))
                .overlay(true)
                .overlay_closable(false)
                .keyboard(false)
                .close_button(false)
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_3()
                        .child(div().text_sm().child("选择新的 rootfs tar 输出路径。"))
                        .child(this.field(
                            "备份文件",
                            "目标文件不能已存在。",
                            &this.fields.environment_backup,
                            false,
                        ))
                        .child(
                            Button::new("environment-backup-pick")
                                .icon(design_icon("folder", 15., MUTED))
                                .label("选择位置")
                                .outline()
                                .on_click(move |_, window, cx| {
                                    picker_view.update(cx, |this, cx| {
                                        this.environment_pick_backup(window, cx);
                                    });
                                }),
                        )
                        .when_some(this.dialog_error.clone(), |body, error| {
                            body.child(alert("dialog-error", AlertTone::Error, error))
                        }),
                )
                .footer(
                    DialogFooter::new()
                        .child(
                            Button::new("environment-backup-cancel")
                                .icon(design_icon("close", 15., MUTED))
                                .label("取消")
                                .on_click(move |_, window, cx| {
                                    window.close_dialog(cx);
                                    cancel_view.update(cx, |this, cx| {
                                        this.backup_dialog_open = false;
                                        cx.notify();
                                    });
                                }),
                        )
                        .child(
                            Button::new("environment-backup-submit")
                                .icon(design_icon("archive", 15., SURFACE))
                                .label("开始备份")
                                .primary()
                                .on_click(move |_, window, cx| {
                                    let submitted = submit_view
                                        .update(cx, |this, cx| this.environment_backup_submit(cx));
                                    if submitted {
                                        window.close_dialog(cx);
                                        submit_view.update(cx, |this, cx| {
                                            this.backup_dialog_open = false;
                                            cx.notify();
                                        });
                                    }
                                }),
                        ),
                )
        });
    }

    pub(crate) fn open_fingerprint_dialog(
        &mut self,
        name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let view = cx.entity().clone();
        window.open_dialog(cx, move |dialog, _, cx| {
            let this = view.read(cx);
            let target = name.clone();
            let submit_view = view.clone();
            let cancel_view = view.clone();
            dialog
                .w(px(560.))
                .title(dialog_title("清理 WSL 环境指纹"))
                .overlay(true)
                .overlay_closable(false)
                .keyboard(false)
                .close_button(false)
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_3()
                        .child(
                            div()
                                .text_sm()
                                .child(format!(
                                    "将清理 {name} 的 Linux 身份信息。请指定清理后使用的默认用户名和主机名。"
                                )),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_wrap()
                                .gap_3()
                                .child(
                                    this.compact_field(
                                        "用户名",
                                        "fingerprint-username-help",
                                        "用于 WSL 默认用户；不存在时会创建这个 Linux 用户，已有用户不会删除。",
                                        &this.fields.fingerprint_username,
                                    )
                                    .flex_1()
                                    .min_w(px(220.)),
                                )
                                .child(
                                    this.compact_field(
                                        "主机名",
                                        "fingerprint-hostname-help",
                                        "写入 /etc/hostname 和 /etc/wsl.conf，大小写按填写内容保留。",
                                        &this.fields.fingerprint_hostname,
                                    )
                                    .flex_1()
                                    .min_w(px(220.)),
                                ),
                        )
                        .child(alert(
                            "fingerprint-reset-warning",
                            AlertTone::Warning,
                            "会随机重置 machine-id、D-Bus machine-id、SSH 主机密钥和 systemd 随机种子，重写 hosts 文件并清除其中原有的自定义条目，然后重启发行版。环境中运行的程序会被关闭。",
                        ))
                        .when_some(this.dialog_error.clone(), |body, error| {
                            body.child(alert("dialog-error", AlertTone::Error, error))
                        }),
                )
                .footer(
                    DialogFooter::new()
                        .child(
                            Button::new("fingerprint-reset-cancel")
                                .icon(design_icon("close", 15., MUTED))
                                .label("取消")
                                .on_click(move |_, window, cx| {
                                    window.close_dialog(cx);
                                    cancel_view.update(cx, |this, cx| {
                                        this.fingerprint_dialog_open = false;
                                        this.dialog_error = None;
                                        cx.notify();
                                    });
                                }),
                        )
                        .child(
                            Button::new("fingerprint-reset-submit")
                                .icon(design_icon("refresh", 15., SURFACE))
                                .label("清理并重置")
                                .primary()
                                .on_click(move |_, window, cx| {
                                    let submitted = submit_view.update(cx, |this, cx| {
                                        this.environment_fingerprint_reset_submit(&target, cx)
                                    });
                                    if submitted {
                                        window.close_dialog(cx);
                                        submit_view.update(cx, |this, cx| {
                                            this.fingerprint_dialog_open = false;
                                            cx.notify();
                                        });
                                    }
                                }),
                        ),
                )
        });
    }

    fn backup_result(&self, cx: &Context<Self>) -> Option<Div> {
        let path = self.backup_result_path.clone()?;
        Some(
            card(
                "备份完成",
                "",
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(truncated("backup-result-path", path.clone()).text_sm()),
                    )
                    .child(
                        Button::new("environment-backup-result-reveal")
                            .icon(design_icon("folder", 15., MUTED))
                            .small()
                            .label("打开备份位置")
                            .on_click(move |_, _, cx| cx.reveal_path(Path::new(&path))),
                    )
                    .child(
                        Button::new("environment-backup-result-close")
                            .icon(design_icon("close", 15., MUTED))
                            .small()
                            .accessibility_label("关闭备份结果")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.backup_result_path = None;
                                cx.notify();
                            })),
                    ),
            )
            .flex_shrink_0(),
        )
    }

    pub(crate) fn open_timezone_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.timezone_dialog_open {
            return;
        }
        self.timezone_dialog_open = true;
        self.dialog_error = None;
        let current_timezone = Self::field_value(&self.fields.environment_timezone, cx);
        if let Some(current_timezone) = super::timezones::timezone_value(&current_timezone) {
            self.timezone_select.update(cx, |state, cx| {
                state.set_selected_value(&current_timezone, window, cx);
            });
        }
        let view = cx.entity().clone();
        window.open_dialog(cx, move |dialog, _, cx| {
            let this = view.read(cx);
            let save_view = view.clone();
            let cancel_view = view.clone();
            dialog
                .w(px(520.))
                .title(dialog_title("设置时区"))
                .overlay(true)
                .overlay_closable(false)
                .keyboard(false)
                .close_button(false)
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_3()
                        .child(
                            div()
                                .text_sm()
                                .text_color(rgb(MUTED))
                                .child("按国家分组，可搜索城市或时区名称。"),
                        )
                        .child(alert(
                            "timezone-restart",
                            AlertTone::Warning,
                            EDIT_RESTART_WARNING,
                        ))
                        .child(
                            Select::new(&this.timezone_select)
                                .placeholder("选择时区")
                                .accessibility_label("时区")
                                .menu_width(px(440.))
                                .menu_max_h(px(360.)),
                        )
                        .when_some(this.dialog_error.clone(), |body, error| {
                            body.child(alert("dialog-error", AlertTone::Error, error))
                        }),
                )
                .footer(
                    DialogFooter::new()
                        .child(
                            Button::new("timezone-cancel")
                                .icon(design_icon("close", 15., MUTED))
                                .label("取消")
                                .on_click(move |_, window, cx| {
                                    window.close_dialog(cx);
                                    cancel_view.update(cx, |this, cx| {
                                        this.timezone_dialog_open = false;
                                        cx.notify();
                                    });
                                }),
                        )
                        .child(
                            Button::new("timezone-save")
                                .icon(design_icon("check", 15., SURFACE))
                                .label("保存时区")
                                .primary()
                                .on_click(move |_, window, cx| {
                                    let saved = save_view
                                        .update(cx, |this, cx| this.environment_timezone_save(cx));
                                    if saved {
                                        window.close_dialog(cx);
                                        save_view.update(cx, |this, cx| {
                                            this.timezone_dialog_open = false;
                                            cx.notify();
                                        });
                                    }
                                }),
                        ),
                )
        });
    }

    fn environment_editor_card(&self, creating: bool, locked: bool, cx: &Context<Self>) -> Div {
        let installed = self
            .environment_detail
            .as_ref()
            .map(|detail| super::actions::installed_components(&detail["features"]))
            .unwrap_or_default();
        // 字段区可滚动，底部的「创建并设置 / 取消」固定在卡片底部：窗口高 708 时
        // 这张表单放不下全部字段，之前用 h_full 把内容裁掉、又没有滚动区，按钮看不到。
        // 字段列不能被滚动区压缩：压缩后内容会被裁掉而滚动区认为没有溢出，
        // 滚轮就滚不动（实测）。让它保持自然高度，溢出多少由滚动区处理。
        let mut body = div().flex().flex_col().gap_3().min_w_0().flex_shrink_0();
        if creating {
            body = body.child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_3()
                    .child(
                        self.compact_field(
                            "环境名称",
                            "environment-name-help",
                            "只能使用字母、数字、点、下划线和短横线，且必须以字母或数字开头。",
                            &self.fields.environment_name,
                        )
                        .flex_1()
                        .min_w_0(),
                    )
                    .child(
                        self.compact_field(
                            "主机名",
                            "environment-hostname-help",
                            "A/ 等桌面程序会将主机名显示为设备名。留空则使用环境名。",
                            &self.fields.environment_hostname,
                        )
                        .flex_1()
                        .min_w_0(),
                    ),
            );
        } else {
            body = body.child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .p_2()
                    .bg(rgb(SURFACE_SOFT))
                    .rounded(px(RADIUS_CONTROL))
                    .child(div().text_sm().text_color(rgb(MUTED)).child("环境名称"))
                    .child(
                        div().text_sm().font_family(MONO_FONT).child(
                            self.environment_edit_target
                                .clone()
                                .unwrap_or_else(|| "未命名环境".into()),
                        ),
                    )
                    .child(
                        div()
                            .text_sm()
                            .text_color(rgb(MUTED))
                            .child("发行版名称不可在此修改。"),
                    ),
            );
        }
        if creating {
            // 安装目录和发行版并排，说明文字都收进 ⓘ 悬停提示：以前这两段是输入框
            // 下面各占一行的小字，占高度、也对不齐。
            let install_tooltip = {
                let base = Self::field_value(&self.fields.environment_install, cx);
                let name = Self::field_value(&self.fields.environment_name, cx);
                let preview = if base.is_empty() || name.is_empty() {
                    "实际路径将在填写父目录和环境名称后生成。".to_owned()
                } else {
                    format!("实际路径 {}", Self::environment_install_path(&base, &name))
                };
                format!("选择父目录，系统会自动创建环境名称子目录。{preview}")
            };
            body = body
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .gap_3()
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap_2()
                                .flex_1()
                                .min_w(px(180.))
                                .child(self.field_label(
                                    "发行版",
                                    "environment-distribution-help",
                                    "从微软 WSL 官方发行版列表中选择。",
                                ))
                                .child(
                                    Select::new(&self.environment_distribution_select)
                                        .placeholder("选择官方发行版")
                                        .accessibility_label("发行版")
                                        .menu_width(px(360.))
                                        .menu_max_h(px(280.))
                                        .disabled(locked),
                                ),
                        )
                        .child(
                            self.field_with_action(
                                "安装目录",
                                "environment-install-help",
                                install_tooltip,
                                &self.fields.environment_install,
                                self.button(
                                    "env-pick-install",
                                    "选择目录",
                                    UiAction::EnvironmentPickInstall,
                                    locked,
                                    cx,
                                ),
                            )
                            .flex_1()
                            .flex_grow(2.)
                            .min_w(px(300.)),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .gap_3()
                        .child(
                            self.compact_field(
                                "默认用户名",
                                "environment-username-help",
                                "创建后会作为 WSL 默认用户。",
                                &self.fields.environment_username,
                            )
                            .flex_1()
                            .min_w_0(),
                        )
                        .child(
                            self.compact_secret_field(
                                "默认用户密码",
                                "environment-password-help",
                                "用于登录该 Linux 用户。",
                                &self.fields.environment_password,
                            )
                            .flex_1()
                            .min_w_0(),
                        ),
                )
                .child(self.residential_editor(true, locked, cx));
        } else {
            // 详情页只读，住宅代理的修改入口在这里：旧版本留下的未分配提示和编辑框。
            body = body
                .children(self.unassigned_residential_notice(cx))
                .child(self.residential_editor(false, locked, cx));
        }
        body = body.child(
            div()
                .flex()
                .flex_col()
                .gap_2()
                .child(div().text_sm().child("安装组件"))
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .gap_2()
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(150.))
                                .p_2()
                                .bg(rgb(SURFACE_SOFT))
                                .rounded(px(RADIUS_CONTROL))
                                .child(
                                    Checkbox::new("env-install-zsh")
                                        .label("安装 zsh")
                                        .checked(self.environment_zsh)
                                        .disabled(locked || (!creating && installed[0]))
                                        .on_click(cx.listener(|this, checked, _, cx| {
                                            this.environment_zsh = *checked;
                                            cx.notify();
                                        })),
                                ),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(150.))
                                .p_2()
                                .bg(rgb(SURFACE_SOFT))
                                .rounded(px(RADIUS_CONTROL))
                                .child(
                                    Checkbox::new("env-install-chrome")
                                        .label("安装 Chrome")
                                        .checked(self.environment_chrome)
                                        .disabled(locked || (!creating && installed[1]))
                                        .on_click(cx.listener(|this, checked, _, cx| {
                                            this.environment_chrome = *checked;
                                            cx.notify();
                                        })),
                                ),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(150.))
                                .p_2()
                                .bg(rgb(SURFACE_SOFT))
                                .rounded(px(RADIUS_CONTROL))
                                .child(
                                    Checkbox::new("env-install-chinese")
                                        .label("中文输入法")
                                        .checked(self.environment_chinese)
                                        .disabled(locked || (!creating && installed[2]))
                                        .on_click(cx.listener(|this, checked, _, cx| {
                                            this.environment_chinese = *checked;
                                            cx.notify();
                                        })),
                                ),
                        ),
                ),
        );
        if !creating && self.edit_needs_reinstall() {
            body = body.child(alert(
                "environment-edit-restart",
                AlertTone::Warning,
                EDIT_RESTART_WARNING,
            ));
            if self.environment_chrome || self.environment_chinese {
                body = body.child(alert(
                    "environment-edit-language",
                    AlertTone::Warning,
                    EDIT_LANGUAGE_NOTE,
                ));
            }
        } else if !creating && self.unsaved.environment {
            body = body.child(
                div()
                    .text_color(rgb(MUTED))
                    .child("仅保存住宅代理，下次启动该环境的接管时生效。"),
            );
        }
        let action_bar = ButtonGroup::new("environment-editor-actions")
            .child(
                self.button(
                    "env-submit",
                    if creating {
                        "创建并设置"
                    } else {
                        "保存"
                    },
                    UiAction::EnvironmentSubmit,
                    // 新建时默认用户、密码和住宅代理都填了才能创建。
                    locked || (creating && self.create_missing(cx).is_some()),
                    cx,
                )
                // 置灰时悬停说明缺什么（决策 48）。
                .when_some(
                    disabled_reason(locked, None)
                        .or_else(|| creating.then(|| self.create_missing(cx)).flatten()),
                    |button, reason| button.tooltip(reason),
                )
                .icon(design_icon(
                    if creating { "check" } else { "save" },
                    15.,
                    SURFACE,
                ))
                .primary(),
            )
            .child(
                self.button(
                    "env-cancel",
                    "取消",
                    UiAction::EnvironmentCancel,
                    locked,
                    cx,
                )
                .icon(design_icon("close", 15., MUTED)),
            );
        let body = div()
            .flex()
            .flex_col()
            .gap_3()
            .flex_1()
            .min_h_0()
            .child(
                div()
                    .id("environment-editor-scroll")
                    .flex()
                    .flex_col()
                    .gap_3()
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .child(body),
            )
            .child(div().flex().justify_end().child(action_bar));
        card(
            if creating {
                "新增 WSL 环境"
            } else {
                "编辑 WSL 环境"
            },
            "",
            body,
        )
        .h_full()
        .min_h_0()
    }

    /// 首页中间的环境总览：每个发行版一行，代理/接管两个标记、入口端口和这个环境自己的
    /// 启停按钮；点一行打开它的详情。首页不滚动，行多时这里自己滚。
    /// 首页中间的环境卡片：每个发行版一张卡，两个状态标记和这个环境自己的
    /// 启停按钮；点卡片打开它的详情。卡片两列铺开，行多时这里自己滚。
    /// 首页卡片和环境列表的顺序：接管中、诊断中、需要恢复的环境排在前面，其余照
    /// WSL 列出的顺序。返回的序号是在 `distributions` 里的位置，元素 ID 跟着环境走。
    fn ordered_distributions(&self) -> Vec<(usize, &Value)> {
        let mut ordered: Vec<(usize, &Value)> = self.distributions.iter().enumerate().collect();
        ordered.sort_by_key(|(_, distro)| {
            let phase = self.phase_for(&text(distro, "id", ""));
            matches!(phase, "idle" | "unknown")
        });
        ordered
    }

    /// 首页的环境卡片：固定宽高、横向排列，超出时这一行自己横向滚动；点卡片打开详情。
    pub(crate) fn home_environment_cards(&self, cx: &Context<Self>) -> Div {
        let locked = self.locked();
        // 可滚动的一层放在底条的留白里面：滚动只按矩形裁，卡片贴着底条边时会盖住
        // 底条的圆角，留出 6px 后卡片怎么滚都碰不到它。
        let mut row = div()
            .id("home-environments")
            .flex()
            .flex_row()
            .gap_2()
            .size_full()
            .overflow_x_scroll();
        for index in 0..self.vm.count() {
            row = row.child(self.vm_tile(index, true, cx));
        }
        for (index, distro) in self.ordered_distributions() {
            row = row.child(self.home_environment_tile(index, distro, locked, cx));
        }
        if self.distributions.is_empty() && !self.vm.visible() {
            row = row.child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .px_3()
                    .child(design_icon("environment", 20., MUTED))
                    .child(
                        div()
                            .text_sm()
                            .text_color(rgb(MUTED))
                            .child("没有发现 WSL2 发行版"),
                    ),
            );
        }
        // 底条和下面的流量卡、事件时间线卡一样用 12px；四周留 6px，里面的卡片
        // 取 6px 同心圆角（12 − 6）。卡片少时右边也是这条底色，不露出页面底色。
        div()
            .h(px(HOME_STRIP_PADDING * 2. + 100.))
            .flex_shrink_0()
            .p(px(HOME_STRIP_PADDING))
            .bg(rgb(SURFACE))
            .rounded(px(RADIUS_CARD))
            .child(row)
    }

    /// 首页的一张环境卡：200 × 100，名称、住宅地址、接管标记和启停按钮。
    fn home_environment_tile(
        &self,
        index: usize,
        distro: &Value,
        locked: bool,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        let id = text(distro, "id", "");
        let name = text(distro, "name", "未命名发行版");
        let version = distro["version"].as_u64().unwrap_or_default();
        let click_name = name.clone();
        let key_name = name.clone();
        let server = {
            let residential = super::drafts::environment_row(&self.environments, &id)
                .map(|row| row["residential"].clone())
                .unwrap_or(Value::Null);
            let ip = super::drafts::saved_residential_text(&residential, "ip")
                .trim()
                .to_owned();
            if ip.is_empty() {
                "未配置".to_owned()
            } else {
                format!(
                    "{ip}:{}",
                    super::drafts::saved_residential_text(&residential, "port")
                )
            }
        };
        let action = (version == 2)
            .then(|| self.environment_row_action(index, &id, locked, cx))
            .map(|button| div().flex_shrink_0().child(button));
        // 需要恢复时，住宅地址那一行换成红色的短原因，悬停看全文（决策 44）。
        let second_line = match self.session_for(&id).and_then(super::recovery::reason) {
            Some(reason) => {
                let full: SharedString = reason.full.into();
                div()
                    .id(("home-environment-reason", index))
                    .min_w_0()
                    .truncate()
                    .text_color(rgb(RUST))
                    .child(reason.short)
                    .tooltip(move |window, cx| text_tip(full.clone(), window, cx))
                    .into_any_element()
            }
            None => div()
                .flex()
                .items_center()
                .gap_2()
                .min_w_0()
                .child(div().flex_shrink_0().text_color(rgb(MUTED)).child("住宅"))
                .child(
                    truncated(("home-environment-server", index), server)
                        .flex_1()
                        .font_family(MONO_FONT)
                        .text_color(rgb(MUTED)),
                )
                .into_any_element(),
        };
        div()
            .id(("home-environment", index))
            .role(Role::Button)
            .aria_label("查看环境详情")
            .focusable()
            .tab_stop(true)
            .focus_visible(|style| style.border_1().border_color(rgb(ACCENT)))
            .on_click(cx.listener(move |this, _, window, cx| {
                this.environment_view(click_name.clone(), window, cx);
                this.open_page(Page::Environment, cx);
            }))
            .on_key_down(cx.listener(move |this, event: &KeyDownEvent, window, cx| {
                if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                    this.environment_view(key_name.clone(), window, cx);
                    this.open_page(Page::Environment, cx);
                }
            }))
            .flex()
            .flex_col()
            .justify_between()
            .gap_1()
            .w(px(200.))
            .h_full()
            .flex_shrink_0()
            .p_3()
            .bg(rgb(SURFACE_SOFT))
            .border_1()
            .border_color(rgb(RULE))
            .rounded(px(RADIUS_CONTROL))
            .hover(|style| style.bg(rgb(HOVER)))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .min_w_0()
                    .child(div().flex_shrink_0().child(self.environment_icon(&text(
                        distro,
                        "base_path",
                        "",
                    ))))
                    .child(truncated(("home-environment-name", index), name).flex_1()),
            )
            .when(version == 2, |card| {
                // 卡片只有 200px 宽：住宅那一行已经说了配没配代理，底行只放接管标记
                // 和按钮，「恢复直连」不会被挤出去（审查第 17 条）。
                card.child(second_line).child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(self.environment_takeover_badge(&id))
                        .children(action),
                )
            })
            .when(version != 2, |card| {
                card.child(div().flex().items_center().child(badge(
                    "WSL 1 不支持",
                    RUST,
                    super::theme::DANGER_BG,
                )))
            })
    }

    fn environment_more_button(
        &self,
        name: String,
        change_blocked: Option<&'static str>,
        cx: &Context<Self>,
    ) -> AnyElement {
        // 菜单打开后会缓存菜单项。切换环境或操作权限变化时，关掉旧菜单。
        let button = Button::new(SharedString::from(format!(
            "environment-detail-more:{name}:{}",
            change_blocked.unwrap_or_default()
        )))
        .label("其他")
        .accessibility_label("其他环境操作")
        .dropdown_caret(true)
        .small()
        .custom(
            ButtonCustomVariant::new(cx)
                .foreground(rgb(INK).into())
                .hover(rgb(HOVER).into())
                .active(rgb(SELECTED_BG).into()),
        );
        if let Some(reason) = disabled_reason(self.locked(), None) {
            return button.disabled(true).tooltip(reason).into_any_element();
        }

        let desktop = cx.weak_entity();
        button
            .dropdown_menu_with_anchor(Anchor::TopRight, move |menu, _, _| {
                let item = |label: &'static str,
                            action: fn(&mut Self, String, &mut Window, &mut Context<Self>)| {
                    let desktop = desktop.clone();
                    let name = name.clone();
                    PopupMenuItem::new(label).on_click(move |_, window, cx| {
                        let _ = desktop.update(cx, |this, cx| action(this, name.clone(), window, cx));
                    })
                };
                let disabled = change_blocked.is_some();
                menu.accessibility_label("其他环境操作")
                    .when_some(change_blocked, |menu, reason| menu.separator().label(reason))
                    .item(item("编辑", Self::environment_edit).disabled(disabled))
                    .item(item("清理指纹", Self::environment_fingerprint_reset).disabled(disabled))
                    .item(item("备份", Self::environment_backup).disabled(disabled))
                    .separator()
                    .item(item("删除", Self::environment_delete).danger().disabled(disabled))
            })
            .into_any_element()
    }

    fn environment_detail_card(&self, detail: &Value, locked: bool, cx: &Context<Self>) -> Div {
        let features = &detail["features"];
        let name = text(detail, "name", "未命名");
        let id = text(detail, "id", "");
        let status = self.environment_status_badges(&id);
        let base_path = text(detail, "base_path", "未读取");
        let location_path = base_path.clone();
        let location_available = base_path != "未读取" && !base_path.is_empty();
        let version = detail["version"].as_u64().unwrap_or_default();
        // 这个环境在接管或需要恢复时，会被后台拒绝的操作提前置灰并说明原因（决策 48）。
        let change_blocked = disabled_reason(
            self.management_locked(),
            environment_change_blocked(self.phase_for(&id)),
        );
        let components = [
            environment_facts::zsh(features),
            environment_facts::chrome(features),
            environment_facts::chinese(features),
        ];
        let incomplete = components
            .iter()
            .any(|component| component.state == ComponentState::Incomplete);
        let [zsh, chrome, chinese] = components;
        // 能力和接管基础都用行式状态，一项一行，不再一项套一个方块。
        let component_line = |label: &'static str, component: Component, purpose: &'static str| {
            let (status, detail) = match component.state {
                ComponentState::Ready => (READY, purpose.to_owned()),
                ComponentState::Incomplete => {
                    (("需要补齐", AMBER, WARNING_BG), component.gaps.join("；"))
                }
                // 自己装的不推「其他 → 编辑 → 保存」，只写出跟本工具装的相比缺什么。
                ComponentState::Foreign => (
                    ("手动安装", MUTED, SURFACE_SOFT),
                    format!("非本工具安装：{}", component.gaps.join("；")),
                ),
                ComponentState::Missing => (("未安装", MUTED, SURFACE_SOFT), purpose.to_owned()),
                ComponentState::Unknown => (NOT_READ, purpose.to_owned()),
            };
            status_line(label, detail, status)
        };
        let capabilities = div()
            .flex()
            .flex_col()
            .child(component_line("zsh", zsh, "终端工具"))
            .child(component_line(
                "Chrome",
                chrome,
                "图形浏览器和 chrome 启动器",
            ))
            .child(component_line(
                "中文输入法",
                chinese,
                "fcitx5 拼音和 zh_CN 语言包",
            ));
        // 编辑时已装的组件默认勾选，保存会按当前版本的安装脚本重装，缺的东西随之补上。
        let repair_hint = incomplete.then(|| {
            alert(
                "environment-repair-hint",
                AlertTone::Warning,
                "有组件需要补齐。点右上角的「其他 → 编辑」，再点「保存」，会按当前版本重装勾选的组件并重启该发行版。装了 Chrome 或中文输入法时，系统语言会改成 en_US。",
            )
        });
        let tool_status = |present: Option<bool>| match present {
            Some(true) => ("已安装", TEAL, SUCCESS_BG),
            Some(false) => ("未安装", AMBER, WARNING_BG),
            None => NOT_READ,
        };
        let systemd_line = match environment_facts::systemd(features) {
            Systemd::Running => {
                status_line("systemd", "PID 1 是 systemd", ("运行中", TEAL, SUCCESS_BG))
            }
            Systemd::ConfiguredNotRunning => status_line(
                "systemd",
                "wsl.conf 已开启，重启发行版后生效；仍不运行时检查是否装了 systemd",
                ("未运行", AMBER, WARNING_BG),
            ),
            Systemd::Off => status_line(
                "systemd",
                "wsl.conf 没开启，点「其他 → 编辑 → 保存」可开启",
                ("未开启", AMBER, WARNING_BG),
            ),
            Systemd::Unknown => status_line("systemd", "接管需要", NOT_READ),
        };
        let basics = div()
            .flex()
            .flex_col()
            .child(systemd_line)
            .child(status_line(
                "iptables-legacy",
                "IPv4 接管规则",
                tool_status(features["iptables_legacy"].as_bool()),
            ))
            .child(status_line(
                "ip6tables-legacy",
                "IPv6 接管规则",
                tool_status(features["ip6tables_legacy"].as_bool()),
            ));
        // 系统信息：三列的名称—值，不加底和边框。
        let timezone_info = div()
            .flex()
            .flex_col()
            .gap_1()
            .min_w_0()
            .child(
                // 名称行和别的格一样高，铅笔按钮比字高，压在这一行里居中，不撑高它。
                info_label("时区")
                    .justify_between()
                    .overflow_hidden()
                    .child(
                        Button::new("environment-timezone-edit")
                            .icon(design_icon("edit", 15., MUTED))
                            .accessibility_label("修改时区")
                            .tooltip(change_blocked.unwrap_or("修改时区"))
                            .ghost()
                            .xsmall()
                            .disabled(change_blocked.is_some())
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.open_timezone_dialog(window, cx);
                            })),
                    ),
            )
            .child(
                truncated("environment-timezone", text(features, "timezone", "未读取"))
                    .font_family(MONO_FONT)
                    .text_sm(),
            );
        let system_info = div()
            .grid()
            .grid_cols(3)
            .gap_3()
            .child(info_cell("WSL 版本", format!("WSL {version}")))
            .child(info_cell(
                "发行版",
                text(features, "distribution", "未读取"),
            ))
            .child(timezone_info)
            .child(info_cell("Locale", text(features, "locale", "未读取")))
            .child(info_cell("内核", text(features, "kernel", "未读取")))
            .child(info_cell("架构", text(features, "architecture", "未读取")))
            .child(info_cell(
                "默认用户",
                environment_facts::default_user(features),
            ))
            .child(info_cell("主机名", text(features, "hostname", "未读取")))
            .child(info_cell("图形界面", environment_facts::graphics(features)))
            .child(info_cell(
                "磁盘 已用/上限",
                environment_facts::disk(features),
            ));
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
            .child(
                div()
                    .flex()
                    .items_start()
                    .justify_between()
                    .gap_3()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .flex_1()
                            .min_w_0()
                            // 左栏拉宽时，状态标记整组换到名称下面，三个操作始终在右上角。
                            .flex_wrap()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .flex_auto()
                                    .min_w(px(130.))
                                    .child(self.environment_icon(&base_path))
                                    .child(
                                        truncated("environment-detail-name", name.clone())
                                            .text_sm(),
                                    ),
                            )
                            .child(status.flex_shrink_0()),
                    )
                    .child(
                        // 文字按钮组：外面自己画一圈边框，按钮用透明底，启动保留主色填充。
                        div()
                            .flex()
                            .flex_shrink_0()
                            .items_center()
                            .border_1()
                            .border_color(rgb(RULE))
                            .rounded(px(RADIUS_CONTROL))
                            .overflow_hidden()
                            .child(self.environment_takeover_button(&id, cx).small())
                            .child(
                                Button::new("environment-detail-apps")
                                    .label("应用")
                                    .accessibility_label("已安装应用")
                                    .tooltip("已安装应用：在新窗口里列出并启动")
                                    .small()
                                    .ghost()
                                    .disabled(locked)
                                    .on_click(
                                        cx.listener(|this, _, _, cx| this.open_app_launcher(cx)),
                                    ),
                            )
                            .child(self.environment_more_button(name, change_blocked, cx)),
                    ),
            )
            // 需要恢复时，标题行下面写原因，结论在句首（决策 44）。
            .children(
                self.session_for(&id)
                    .and_then(super::recovery::reason)
                    .map(|reason| {
                        alert("environment-recovery-reason", AlertTone::Error, reason.full)
                    }),
            )
            .child(
                div()
                    .id("environment-detail-body")
                    .flex()
                    .flex_col()
                    .gap_3()
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
                    .overflow_y_scroll()
                    .child(
                        // 行高按文字算：图标按钮比文字高，让它溢出这一行，不把下面的分隔线撑远。
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .h(px(20.))
                            .flex_shrink_0()
                            .child(
                                div()
                                    .w(px(72.))
                                    .text_sm()
                                    .text_color(rgb(MUTED))
                                    .child("安装位置"),
                            )
                            .child(
                                truncated("environment-install-path", base_path)
                                    .flex_1()
                                    .font_family(MONO_FONT)
                                    .text_sm(),
                            )
                            .child(
                                Button::new("environment-open-location")
                                    .icon(icon("icons/folder.svg"))
                                    .accessibility_label("打开安装位置")
                                    .tooltip("打开安装位置")
                                    .ghost()
                                    .compact()
                                    .disabled(locked || !location_available)
                                    .on_click(cx.listener(move |_, _, _, cx| {
                                        cx.reveal_path(Path::new(&location_path));
                                    })),
                            ),
                    )
                    .child(section_rule().child(system_info))
                    .child(section_rule().child(self.environment_takeover_section(&id, cx)))
                    .child(
                        section_rule().child(
                            div()
                                .flex()
                                .flex_col()
                                .gap_2()
                                .child(div().text_sm().child("环境能力"))
                                .child(capabilities)
                                .children(repair_hint),
                        ),
                    )
                    .child(
                        section_rule().child(
                            div()
                                .flex()
                                .flex_col()
                                .gap_2()
                                .child(div().text_sm().child("接管基础"))
                                .child(basics),
                        ),
                    ),
            )
    }

    /// 环境列表一行的按钮：按这个环境自己的状态启动、停止、恢复或放弃。点它不打开详情。
    fn environment_row_action(
        &self,
        index: usize,
        id: &str,
        locked: bool,
        cx: &Context<Self>,
    ) -> Button {
        if let Some(label) = self.target_progress(id) {
            return Button::new(("environment-row-action", index))
                .label(label)
                .small()
                .disabled(true);
        }
        let phase = self.phase_for(id);
        let gone = self
            .session_for(id)
            .is_some_and(|session| session["target_registered"] == false);
        let (label, glyph, action) = match phase {
            _ if gone => (
                "放弃记录",
                None,
                UiAction::PrepareFor(Kind::Abandon, id.to_owned()),
            ),
            "recovery_required" => (
                "恢复直连",
                None,
                UiAction::PrepareFor(Kind::Stop, id.to_owned()),
            ),
            "idle" | "unknown" => (
                "启动",
                Some("icons/play.svg"),
                UiAction::StartFor(id.to_owned()),
            ),
            _ => (
                "停止",
                Some("icons/square.svg"),
                UiAction::PrepareFor(Kind::Stop, id.to_owned()),
            ),
        };
        let running = phase.starts_with("forwarding");
        let button = Button::new(("environment-row-action", index))
            .label(label)
            .when_some(glyph, |button, glyph| {
                button
                    .icon(icon_size(glyph, 14.))
                    .accessibility_label(format!("{label}接管"))
            })
            .small()
            .disabled(locked)
            .when(locked, |button| {
                button.tooltip(self.controls_locked_reason())
            })
            .on_click(cx.listener(move |this, _, window, cx| {
                cx.stop_propagation();
                match action.clone() {
                    UiAction::StartFor(target) => this.start_environment(target, cx),
                    UiAction::PrepareFor(kind, target) => {
                        this.prepare_for(kind, target, window, cx)
                    }
                    _ => {}
                }
            }));
        if running {
            button.outline()
        } else {
            button.primary()
        }
    }

    /// 环境列表名字下面：和详情标题旁一样的代理、接管两个标记。
    fn environment_state_line(&self, id: &str) -> Div {
        self.environment_status_badges(id)
    }

    /// 代理和接管两个两态标记：配置了代理 / 正在接管时着色，否则灰色；
    /// 需要恢复时「接管」换成红色的「需恢复」：那时没有在转发，不能读成还在接管。
    /// 详情标题旁和左侧列表都用它。
    fn environment_status_badges(&self, id: &str) -> Div {
        let configured = super::drafts::residential_configured(super::drafts::environment_row(
            &self.environments,
            id,
        ));
        div()
            .flex()
            .items_center()
            .gap_1()
            // 开和关写不同的字，不只靠颜色区分（审查第 13 条）。
            .child(if configured {
                badge("已配代理", TEAL, SUCCESS_BG)
            } else {
                badge("未配代理", MUTED, SURFACE_SOFT)
            })
            .child(self.environment_takeover_badge(id))
    }

    /// 接管状态的标记：每种状态写不同的字。后台状态没确认时写「未确认」，
    /// 不画成未接管：这时接管可能仍在生效。
    fn environment_takeover_badge(&self, id: &str) -> Div {
        let (label, color, background) = match self.phase_for(id) {
            "recovery_required" => ("需恢复", RUST, super::theme::DANGER_BG),
            "forwarding_managed" => ("接管中", ACCENT, super::theme::TARGET_BG),
            "forwarding_scoped" => ("诊断中", AMBER, WARNING_BG),
            "idle" => ("未接管", MUTED, SURFACE_SOFT),
            _ => ("未确认", AMBER, WARNING_BG),
        };
        badge(label, color, background)
    }

    /// 住宅代理的输入框，新建和编辑共用。新建时没有保存按钮；编辑时保存只写这个环境的
    /// 住宅代理。入口端口由后台分配，不在界面上设置。
    fn residential_editor(&self, creating: bool, locked: bool, cx: &Context<Self>) -> Div {
        let view = cx.entity().clone();
        let selected = RESIDENTIAL_PROTOCOLS
            .iter()
            .position(|(value, _)| *value == self.residential_protocol_draft);
        let mut section = div()
            .flex()
            .flex_col()
            .gap_3()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .child(div().text_sm().child("住宅代理"))
                            .child(info_tip(
                                "environment-residential-tip",
                                "这个环境接管时用的住宅代理。协议按服务商给的地址选；HTTP 代理只能转发 TCP。服务器地址填 IPv4 或域名，不带 http:// 和端口；域名按启动时选定的转发路径解析。",
                            )),
                    )
                    .child(
                        RadioGroup::horizontal("environment-residential-protocol")
                            .children(
                                RESIDENTIAL_PROTOCOLS
                                    .iter()
                                    .map(|(value, label)| Radio::new(*value).label(*label)),
                            )
                            .selected_index(selected)
                            .disabled(locked)
                            .on_click(move |index: &usize, _, cx: &mut App| {
                                let protocol = RESIDENTIAL_PROTOCOLS[*index].0;
                                view.update(cx, |this, cx| {
                                    this.set_residential_protocol_draft(protocol, cx)
                                });
                            }),
                    ),
            )
            .child(
                div()
                    .flex()
                    .gap_3()
                    .child(self.field("服务器地址", "", &self.fields.residential_ip, false).flex_1())
                    .child(
                        self.field("服务器端口", "", &self.fields.residential_port, false)
                            .w(px(128.)),
                    ),
            )
            .child(
                div()
                    .flex()
                    .gap_3()
                    .child(
                        self.field("用户名", "", &self.fields.residential_username, false)
                            .flex_1(),
                    )
                    .child(
                        self.field("密码", "", &self.fields.residential_password, false)
                            .flex_1(),
                    ),
            );
        if !creating {
            section = section.child(
                div()
                    .flex()
                    .items_center()
                    .justify_end()
                    .gap_2()
                    // 住宅代理和组件一起由底部的「保存」保存（决策 47）。
                    .children(self.unsaved_badge(SaveScope::Environment)),
            );
        }
        section
    }

    /// 详情页右上角的接管主按钮按环境状态显示启动 / 停止 / 恢复 / 放弃。
    fn environment_takeover_button(&self, id: &str, cx: &Context<Self>) -> Button {
        if let Some(label) = self.target_progress(id) {
            return Button::new("environment-takeover-busy")
                .label(label)
                .disabled(true);
        }
        let locked = self.locked();
        let phase = self.phase_for(id);
        let active = phase != "idle" && phase != "unknown";
        let gone = self
            .session_for(id)
            .is_some_and(|session| session["target_registered"] == false);
        if active && gone {
            self.button(
                "environment-takeover-abandon",
                "放弃",
                UiAction::PrepareFor(Kind::Abandon, id.to_owned()),
                locked,
                cx,
            )
        } else if phase == "recovery_required" {
            self.button(
                "environment-takeover-recover",
                "恢复",
                UiAction::PrepareFor(Kind::Stop, id.to_owned()),
                locked,
                cx,
            )
        } else if active {
            self.button(
                "environment-takeover-stop",
                "停止",
                UiAction::PrepareFor(Kind::Stop, id.to_owned()),
                locked,
                cx,
            )
            .icon(icon_size("icons/square.svg", 14.))
            .accessibility_label("停止接管")
        } else {
            self.button(
                "environment-takeover-start",
                "启动",
                UiAction::StartFor(id.to_owned()),
                locked,
                cx,
            )
            .icon(icon_size("icons/play.svg", 14.))
            .accessibility_label("启动接管")
        }
        .primary()
    }

    /// 环境详情里的「接管」一段：这个环境的启动、停止按钮，它自己的住宅代理和 Windows
    /// 入口端口（决策 40），以及住宅代理检测。各环境的接管互不影响。
    fn environment_takeover_section(&self, id: &str, cx: &Context<Self>) -> Div {
        // 输入框和按钮作用于 `selected`；和详情里的环境对不上时宁可不画，也不能让
        // 保存或启动落到另一个环境上。
        if !self
            .selected
            .as_deref()
            .is_some_and(|selected| selected.eq_ignore_ascii_case(id))
        {
            return div()
                .text_sm()
                .text_color(rgb(MUTED))
                .child("正在读取这个环境的接管设置…");
        }
        // 详情页只读：住宅代理在这里只看已保存的值，修改在「编辑 WSL 环境」里。
        let residential = self.selected_residential();
        let configured = super::drafts::residential_configured(self.selected_row());
        let protocol = super::drafts::saved_residential_protocol(&residential);
        let protocol_label = RESIDENTIAL_PROTOCOLS
            .iter()
            .find(|(value, _)| *value == protocol)
            .map(|(_, label)| *label)
            .unwrap_or("SOCKS5");
        let server = {
            let ip = super::drafts::saved_residential_text(&residential, "ip");
            let port = super::drafts::saved_residential_text(&residential, "port");
            if ip.is_empty() {
                "未配置".to_owned()
            } else {
                format!("{ip}:{port}")
            }
        };
        let text_or_dash = |key: &str| {
            let value = super::drafts::saved_residential_text(&residential, key);
            if value.is_empty() {
                "—".to_owned()
            } else {
                value
            }
        };
        // 只读信息用紧凑的「标签 值」对，两列排开；不再画成带分隔线的表。
        let pair = |label: &'static str, value: String| {
            div()
                .flex()
                .items_center()
                .gap_2()
                .flex_1()
                .min_w(px(200.))
                .child(
                    div()
                        .w(px(56.))
                        .flex_shrink_0()
                        .text_sm()
                        .text_color(rgb(MUTED))
                        .child(label),
                )
                .child(
                    truncated(SharedString::from(format!("residential-{label}")), value)
                        .flex_1()
                        .font_family(MONO_FONT)
                        .text_sm(),
                )
        };
        let summary = if configured {
            let path = self
                .session_for(id)
                .and_then(|session| session["active_policy"]["residential_path"].as_str())
                .map(|path| match path {
                    "first_hop" => "宿主 SOCKS5 → 住宅代理",
                    "direct" => "住宅代理直连",
                    _ => "启动时自动选择",
                })
                .unwrap_or("启动时自动选择")
                .to_owned();
            div()
                .flex()
                .flex_wrap()
                .gap_2()
                .child(pair("协议", protocol_label.to_owned()))
                .child(pair("服务器", server))
                .child(pair("路径", path))
                .child(pair("用户名", text_or_dash("username")))
                .child(pair("密码", text_or_dash("password")))
                // 入口端口由程序分配，只读显示，排查端口被占用时用得上（决策 47）。
                .child(pair(
                    "入口端口",
                    self.selected_row()
                        .and_then(|row| row["ingress_port"].as_u64())
                        .map_or_else(|| "—".to_owned(), |port| port.to_string()),
                ))
        } else {
            div()
                .text_sm()
                .text_color(rgb(MUTED))
                .child("还没有配置住宅代理。请在「其他 → 编辑」里填写后再启动接管。")
        };
        div()
            .flex()
            .flex_col()
            .gap_3()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .child(div().text_sm().child("住宅代理"))
                    .child(info_tip(
                        "environment-takeover-tip",
                        "这个环境用自己的住宅代理出网，可以和别的环境同时接管。白名单 TCP 由 Windows 直连，其他 TCP、UDP 和 DNS 走住宅代理。启动时优先从 Windows 直连住宅端点，直连不可用才经宿主 SOCKS5 双跳；路径在本次接管期间保持不变。启动前会把它的时区改成住宅出口所在时区并重启它。",
                    )),
            )
            .child(summary)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .pt_3()
                    .border_t_1()
                    .border_color(rgb(RULE))
                    .child(self.residential_probe_panel(cx)),
            )
    }

    /// 旧版本留下的那一份住宅代理还没分给任何环境时，在环境详情里提示，并让用户分给
    /// 正在看的环境或丢掉。
    fn unassigned_residential_notice(&self, cx: &Context<Self>) -> Option<Div> {
        let unassigned = &self.unassigned_residential;
        if !unassigned.is_object() {
            return None;
        }
        let residential = &unassigned["residential"];
        let server = format!(
            "{}:{}",
            text(residential, "ip", "?").trim(),
            residential["port"].as_u64().unwrap_or_default()
        );
        let target = unassigned["target"]
            .as_str()
            .map(|target| format!("，原接管目标 {}", self.environment_display_name(target)))
            .unwrap_or_default();
        let locked = self.locked();
        Some(
            div()
                .flex()
                .flex_col()
                .gap_2()
                .child(alert(
                    "environment-unassigned",
                    AlertTone::Warning,
                    format!(
                        "有一份旧版本保存的住宅代理（服务器 {server}{target}）还没分给任何环境。分给这个环境后它就是这个环境的住宅代理；丢弃后无法找回。"
                    ),
                ))
                .child(
                    div()
                        .flex()
                        .gap_2()
                        .child(
                            Button::new("environment-unassigned-assign")
                                .label("分给这个环境")
                                .small()
                                .disabled(locked)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.settle_unassigned_residential(true, cx)
                                })),
                        )
                        .child(
                            Button::new("environment-unassigned-discard")
                                .label("丢弃")
                                .small()
                                .ghost()
                                .disabled(locked)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.settle_unassigned_residential(false, cx)
                                })),
                        ),
                ),
        )
    }

    fn environment_page(&self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let locked = self.locked();
        let controls_locked =
            self.management_locked() || self.environment_editor.is_some() || self.vm.editing();
        let selected = self
            .environment_selected
            .as_deref()
            .filter(|_| !self.vm.selected);
        let scroll = window
            .use_keyed_state("environment-scroll", cx, |_, _| ScrollHandle::new())
            .read(cx)
            .clone();
        let mut rows = div()
            .id("environment-rows")
            .flex()
            .flex_col()
            .gap_2()
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .track_scroll(&scroll);
        for index in 0..self.vm.count() {
            rows = rows.child(self.vm_tile(index, false, cx));
        }
        for (position, (index, distro)) in self.ordered_distributions().into_iter().enumerate() {
            let position = position + self.vm.count();
            let id = text(distro, "id", "");
            let name = text(distro, "name", "未命名发行版");
            let version = distro["version"].as_u64().unwrap_or_default();
            let target = self.phase_for(&id) != "idle" && self.phase_for(&id) != "unknown";
            let active = selected == Some(name.as_str()) || selected == Some(id.as_str());
            if active {
                // 仅在新选中或排序位置改变时定位，不能在每次后台刷新时抢回滚动条。
                window.use_keyed_state(("environment-active", position), cx, |_, _| {
                    scroll.scroll_to_item(position);
                });
            }
            let focus = super::components::scroll_item_focus(
                ("environment-focus", index),
                position,
                &scroll,
                window,
                cx,
            );
            let row_name = name.clone();
            let view_name = row_name.clone();
            let row_background = if active {
                SELECTED_BG
            } else if target {
                super::theme::ACCENT_SOFT
            } else {
                SURFACE_SOFT
            };
            let row_border = if active {
                super::theme::PRIMARY
            } else if target {
                super::theme::ACCENT
            } else {
                RULE
            };
            // 每行右边直接是这个环境的启停按钮；按钮不置灰，不能启动时点了说明原因。
            let target_control = if version != 2 {
                badge("WSL 1 不支持", RUST, super::theme::DANGER_BG).into_any_element()
            } else {
                self.environment_row_action(
                    index,
                    &id,
                    locked || (!target && self.environment_editor.is_some()),
                    cx,
                )
                .into_any_element()
            };
            let state_line = (version == 2).then(|| self.environment_state_line(&id));
            rows = rows.child(
                div()
                    .id(("environment-row", index))
                    .role(Role::Button)
                    .aria_label(format!("查看 {name} 的详情"))
                    .track_focus(&focus)
                    .flex_shrink_0()
                    .focus_visible(|style| style.border_1().border_color(rgb(ACCENT)))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.environment_view(view_name.clone(), window, cx);
                    }))
                    .on_key_down(cx.listener(move |this, event: &KeyDownEvent, window, cx| {
                        if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                            this.environment_view(row_name.clone(), window, cx);
                        }
                    }))
                    .flex()
                    .flex_col()
                    .gap_2()
                    .p_3()
                    .bg(rgb(row_background))
                    .border_1()
                    .border_color(rgb(row_border))
                    .rounded(px(RADIUS_CARD))
                    .when(active, |row| {
                        row.relative().child(
                            div()
                                .absolute()
                                .left(px(3.))
                                .top(px(13.))
                                .bottom(px(13.))
                                .w(px(3.))
                                .rounded_full()
                                .bg(rgb(PRIMARY)),
                        )
                    })
                    .when(!active && !target, |row| {
                        row.hover(|style| style.bg(rgb(HOVER)))
                    })
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(div().flex_shrink_0().child(self.environment_icon(&text(
                                distro,
                                "base_path",
                                "",
                            ))))
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_1()
                                    .flex_1()
                                    .min_w_0()
                                    .child(
                                        truncated(
                                            ("environment-row-name", index),
                                            if self.vm.visible() {
                                                format!("WSL {version} · {name}")
                                            } else {
                                                name
                                            },
                                        )
                                        .text_sm()
                                        .text_color(rgb(if active { PRIMARY } else { INK })),
                                    )
                                    .children(state_line),
                            )
                            .child(div().flex_shrink_0().child(target_control)),
                    ),
            );
        }
        if self.environment_refresh.list_stale() {
            rows = rows.child(alert(
                "environment-list-stale",
                AlertTone::Warning,
                "WSL 列表暂时无法更新，将自动重试。",
            ));
        } else if self.distributions.is_empty() && !self.vm.visible() {
            rows = rows.child(
                div()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap_2()
                    .p_4()
                    .bg(rgb(SURFACE_SOFT))
                    .rounded(px(RADIUS_CONTROL))
                    .child(design_icon("environment", 24., MUTED))
                    .child(div().text_sm().child("没有发现 WSL2 发行版"))
                    .child(
                        div()
                            .text_sm()
                            .text_color(rgb(MUTED))
                            .child("新建或注册环境后，列表会自动更新。"),
                    ),
            );
        }
        let top_actions = ButtonGroup::new("environment-actions")
            .child(
                self.button(
                    "environment-create-top",
                    "WSL",
                    UiAction::EnvironmentCreate,
                    controls_locked,
                    cx,
                )
                .icon(design_icon("plus", 15., SURFACE))
                .small()
                .primary()
                .when(controls_locked, |button| {
                    button.tooltip(self.controls_locked_reason())
                }),
            )
            .child(
                Button::new("environment-new-hyperv")
                    .small()
                    .outline()
                    .label("Hyper-V")
                    .icon(design_icon("plus", 15., PRIMARY))
                    .tooltip("新建 Hyper-V 虚拟机")
                    .accessibility_label("新建 Hyper-V 虚拟机")
                    .disabled(
                        self.environment_editor.is_some()
                            || self.vm.editing()
                            || self.vm.deleting()
                            || self.environment_task.is_some()
                            || self.confirmation.is_some(),
                    )
                    .on_click(cx.listener(|this, _, w, cx| this.new_vm(w, cx))),
            );
        // 左右两栏合成一个外框：左栏左边两个角、右栏右边两个角是卡片圆角；
        // 中间只隔着拖动条，挨着它的一侧保持直角，两栏才接得齐。
        let left = div()
            .flex()
            .flex_col()
            .gap_3()
            .p_3()
            .bg(rgb(SURFACE))
            .border_1()
            .border_color(rgb(RULE))
            .rounded_tl(px(RADIUS_CARD))
            .rounded_bl(px(RADIUS_CARD))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .flex_shrink_0()
                    .gap_2()
                    .child(top_actions),
            )
            .when(self.vm.count() > 0, |left| {
                left.child(
                    Button::new("environment-hyperv-batch")
                        .small()
                        .outline()
                        .label("Hyper-V 批量管理")
                        .accessibility_label("Hyper-V 批量管理")
                        .disabled(
                            self.environment_editor.is_some()
                                || self.vm.editing()
                                || self.environment_task.is_some()
                                || self.confirmation.is_some(),
                        )
                        .on_click(cx.listener(|this, _, w, cx| this.open_batch(w, cx))),
                )
            })
            .child(rows);
        let submitting = self.environment_editor.is_some()
            && self.environment_task.as_ref().is_some_and(|task| {
                matches!(task.kind, Kind::EnvironmentCreate | Kind::EnvironmentEdit)
            });
        let right_main = if self.vm.selected && (self.vm.visible() || self.vm.editing()) {
            self.vm_detail(cx)
        } else if self.detail_requests.loading() {
            card(
                "环境详情",
                "正在读取环境详情…",
                Progress::new("environment-view")
                    .loading(true)
                    .accessibility_label("正在读取环境详情"),
            )
        } else if submitting {
            div()
        } else if let Some(editor) = self.environment_editor {
            self.environment_editor_card(matches!(editor, EnvironmentEditor::Create), locked, cx)
        } else if let Some(detail) = self.environment_detail.as_ref() {
            self.environment_detail_card(detail, locked, cx)
        } else {
            card(
                "环境详情",
                "",
                div()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap_2()
                    .p_4()
                    .bg(rgb(SURFACE_SOFT))
                    .rounded(px(RADIUS_CONTROL))
                    .text_sm()
                    .text_color(rgb(MUTED))
                    .child(design_icon("environment", 24., MUTED))
                    .child("点左侧的环境查看详情。")
                    .child("列表会自动更新。查看详情不会启动已停止的发行版。"),
            )
        };
        // 两栏是固定高度的分栏，外层页面滚动管不到栏内；详情比窗口高时右栏自己滚动。
        let right = div()
            .id("environment-detail-scroll")
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap_3()
            .flex_1()
            .min_w_0()
            .children(
                self.environment_progress()
                    .map(|progress| card("后台任务", "", progress).flex_shrink_0()),
            )
            .children(self.backup_result(cx).filter(|_| !self.vm.selected))
            .child(
                right_main
                    .rounded_none()
                    .rounded_tr(px(RADIUS_CARD))
                    .rounded_br(px(RADIUS_CARD)),
            );
        // 窗口固定 980 宽，左右两栏总放得下，不需要窄窗口的上下堆叠。
        let columns = div().flex_1().h_full().min_h_0().child(
            h_resizable("environment-panels")
                .child(
                    resizable_panel()
                        .size(px(280.))
                        .size_range(px(280.)..px(520.))
                        .child(left.w_full().h_full()),
                )
                .child(
                    resizable_panel()
                        .size_range(px(360.)..px(1600.))
                        .child(right.w_full().h_full()),
                ),
        );
        div().flex().flex_col().h_full().min_h_0().child(columns)
    }

    fn page_content(&self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        match self.page {
            Page::Overview => self.overview(cx),
            Page::Environment => self.environment_page(window, cx),
            Page::Residences => self.residences_page(cx),
            Page::Policy => self.policy_page(),
            Page::Connection => self.connection_page(window, cx),
            Page::Logs => self.logs_page(window, cx),
            Page::Settings => self.settings_page(cx),
        }
    }

    fn logs_page(&self, window: &Window, cx: &Context<Self>) -> Div {
        if let Some(page) = self.hyperv_logs(window, cx) {
            return page;
        }
        let list_height = (window.viewport_size().height - px(280.)).max(px(260.));
        let search = match &self.fields.log_search {
            Field::Single(state) => Input::new(state).w(px(240.)).into_any_element(),
            Field::Multi(state) => Textarea::new(state).into_any_element(),
        };
        let log_row = |log: RuntimeLog| {
            let (label, color, background) = match log.level.as_str() {
                "error" => ("错误", RUST, super::theme::DANGER_BG),
                "warning" => ("警告", AMBER, WARNING_BG),
                _ => ("信息", TEAL, SUCCESS_BG),
            };
            let context = log.context();
            div()
                .id(("runtime-log-row", log.id as u64))
                .flex()
                .w_full()
                .min_w_0()
                .items_center()
                .gap_3()
                .h(px(LOG_ROW_HEIGHT))
                .px_2()
                .border_b_1()
                .border_color(rgb(RULE))
                .child(
                    div()
                        .w(px(142.))
                        .flex_shrink_0()
                        .font_family(super::theme::MONO_FONT)
                        .text_color(rgb(MUTED))
                        .child(log.occurred_at),
                )
                .child(
                    div()
                        .w(px(68.))
                        .flex_shrink_0()
                        .child(badge(label, color, background)),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .justify_center()
                        .gap_1()
                        .flex_1()
                        .min_w_0()
                        .child(truncated(("log-message", log.id as u64), log.message))
                        .child(
                            truncated(("log-context", log.id as u64), context)
                                .text_color(rgb(MUTED)),
                        ),
                )
                .child(
                    div()
                        .w(px(112.))
                        .flex_shrink_0()
                        .text_color(rgb(MUTED))
                        .truncate()
                        .child(log.source),
                )
        };
        let searching = !self.fields.log_search.value(cx).is_empty();
        let rows = if self.logs.is_empty() {
            div()
                .w_full()
                .h(list_height)
                .flex()
                .items_center()
                .justify_center()
                .text_color(rgb(if self.logs_error.is_some() {
                    RUST
                } else {
                    MUTED
                }))
                .child(if self.logs_in_flight {
                    SharedString::from("正在读取运行日志…")
                } else if let Some(error) = &self.logs_error {
                    format!("读取运行日志失败：{error}").into()
                } else if searching {
                    "没有符合条件的日志。".into()
                } else if self.log_filter == LogFilter::Errors {
                    "暂无错误记录。".into()
                } else if self.log_filter == LogFilter::Warnings {
                    "暂无警告记录。".into()
                } else {
                    "暂无运行日志。".into()
                })
                .into_any_element()
        } else {
            let item_sizes = Rc::new(vec![size(px(1.), px(LOG_ROW_HEIGHT)); self.logs.len()]);
            let list = gpui_kit::base::v_virtual_list(
                cx.entity(),
                "runtime-log-list",
                item_sizes,
                move |this, range, _, _| {
                    range
                        .filter_map(|index| this.logs.get(index).cloned())
                        .map(&log_row)
                        .collect::<Vec<_>>()
                },
            );
            div()
                .id("runtime-log-viewport")
                .w_full()
                .h(list_height)
                .min_h_0()
                .overflow_x_hidden()
                .child(list.track_scroll(&self.logs_scroll).size_full())
                .into_any_element()
        };
        let count = if self.logs_has_more {
            format!(
                "显示最近 {} 条，共 {} 条；最新的在顶部",
                self.logs.len(),
                self.logs_total
            )
        } else {
            format!("共 {} 条；最新的在顶部", self.logs_total)
        };
        // 刷新失败但还有上次读到的日志：说明下面是旧结果，失败原因只显示在日志页。
        let (count, count_color) = match &self.logs_error {
            Some(error) if !self.logs.is_empty() => {
                (format!("刷新日志失败，下面是上次读到的结果：{error}"), RUST)
            }
            _ => (count, MUTED),
        };
        let table_header = div()
            .flex()
            .w_full()
            .h(px(32.))
            .px_2()
            .items_center()
            .gap_3()
            .border_b_1()
            .border_color(rgb(RULE))
            .text_color(rgb(MUTED))
            .child(div().w(px(142.)).flex_shrink_0().child("时间"))
            .child(div().w(px(68.)).flex_shrink_0().child("级别"))
            .child(div().flex_1().min_w_0().child("事件"))
            .child(div().w(px(112.)).flex_shrink_0().child("来源"));
        let load_more = if self.logs_has_more {
            div().flex().justify_center().pt_2().child(
                self.button(
                    "log-load-more",
                    "加载更早",
                    UiAction::LogLoadMore,
                    self.logs_loading_more,
                    cx,
                )
                .outline()
                .small(),
            )
        } else {
            div().h(px(4.))
        };
        card(
            "运行日志",
            "后台事件、预检结果和接管生命周期，数据保存在 SQLite",
            div()
                .flex()
                .flex_col()
                .w_full()
                .min_h_0()
                .child(
                    div().flex().mb_2().child(
                        Button::new("open-hv-history")
                            .small()
                            .outline()
                            .label("Hyper-V 日志中心")
                            .on_click(
                                cx.listener(|this, _, w, cx| this.show_hyperv_logs(false, w, cx)),
                            ),
                    ),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .mb_3()
                        .child(search)
                        .when(searching || self.log_filter != LogFilter::All, |row| {
                            row.child(
                                Button::new("log-clear")
                                    .label("清空筛选")
                                    .small()
                                    .ghost()
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.log_filter = LogFilter::All;
                                        this.fields.log_search.set_value("", window, cx);
                                        this.refresh_logs(cx);
                                        cx.notify();
                                    })),
                            )
                        })
                        .child(div().flex_1())
                        .child(
                            self.button(
                                "log-all",
                                "全部",
                                UiAction::LogFilter(LogFilter::All),
                                false,
                                cx,
                            )
                            .outline()
                            .small()
                            .selected(self.log_filter == LogFilter::All),
                        )
                        .child(
                            self.button(
                                "log-errors",
                                "错误",
                                UiAction::LogFilter(LogFilter::Errors),
                                false,
                                cx,
                            )
                            .outline()
                            .small()
                            .selected(self.log_filter == LogFilter::Errors),
                        )
                        .child(
                            self.button(
                                "log-warnings",
                                "警告",
                                UiAction::LogFilter(LogFilter::Warnings),
                                false,
                                cx,
                            )
                            .outline()
                            .small()
                            .selected(self.log_filter == LogFilter::Warnings),
                        )
                        .child(
                            self.button("log-refresh", "刷新", UiAction::LogRefresh, false, cx)
                                .outline()
                                .small(),
                        ),
                )
                .child(div().text_color(rgb(count_color)).child(count))
                .child(table_header)
                .child(rows)
                .child(load_more),
        )
        .w_full()
        .min_h_0()
    }

    /// 设置页「WSL 平台」分区的内容：只读检查结果与显式升级。发行版本身在「环境」页管理。
    fn wsl_platform_body(&self, cx: &Context<Self>) -> Div {
        let report = self.wsl_platform.as_ref();
        let (status_label, tone) = super::backend::wsl_platform_badge(
            report,
            self.wsl_platform_checking,
            self.wsl_platform_error.as_deref(),
        );
        let (status_color, status_background) = match tone {
            "ok" => (TEAL, SUCCESS_BG),
            "warning" => (AMBER, WARNING_BG),
            "blocked" | "failed" => (RUST, super::theme::DANGER_BG),
            _ => (MUTED, SURFACE_SOFT),
        };
        let wsl_value = |key: &str| {
            report
                .and_then(|report| report["wsl"][key].as_str())
                .filter(|value| !value.is_empty())
                .unwrap_or("未读取")
                .to_owned()
        };
        let default_version = report
            .and_then(|report| report["defaults"]["version"].as_u64())
            .map(|version| format!("WSL {version}"))
            .unwrap_or_else(|| "未读取".into());
        let default_distribution = report
            .and_then(|report| report["defaults"]["distribution"].as_str())
            .unwrap_or("未读取")
            .to_owned();
        let distributions = platform_distribution_count(report);
        let elevated = report.and_then(|report| report["elevated"].as_bool());
        let checked = self.wsl_platform_at.map(|at| elapsed_label(at, "检查"));
        let checks = report
            .and_then(|report| report["checks"].as_array())
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| {
                        let code = item["code"].as_str()?;
                        let level = item["level"].as_str().unwrap_or("ok");
                        let text =
                            super::backend::wsl_check_text(code, level, item["detail"].as_str());
                        let (color, icon) = match level {
                            "ok" => (TEAL, "check"),
                            "warning" => (AMBER, "info"),
                            _ => (RUST, "info"),
                        };
                        Some(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .child(design_icon(icon, 15., color))
                                .child(div().text_sm().text_color(rgb(INK)).child(text)),
                        )
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let unavailable = self
            .wsl_platform
            .as_ref()
            .is_some_and(|report| report["wsl"]["installed"].as_bool() == Some(false));
        let mut hint = "检查只读：只运行 wsl --version、wsl --status 并读注册表，不启动发行版、不写规则。升级运行 wsl --update，只在没有接管时可用；它会替换 WSL 包并可能重启 WSL，发行版里正在运行的程序会停止。".to_owned();
        if elevated == Some(false) {
            hint.push_str("当前以标准用户运行，升级时 Windows 可能弹出管理员权限提示。");
        }
        div()
            .flex()
            .flex_col()
            .gap_3()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(badge(status_label, status_color, status_background))
                            .when_some(checked, |body, checked| {
                                body.child(div().text_sm().text_color(rgb(MUTED)).child(checked))
                            }),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                self.button(
                                    "settings-wsl-check",
                                    "检查",
                                    UiAction::WslPlatformCheck,
                                    self.locked() || self.wsl_platform_checking,
                                    cx,
                                )
                                .icon(design_icon("refresh", 15., MUTED)),
                            )
                            .child(
                                self.button(
                                    "settings-wsl-upgrade",
                                    "升级 WSL",
                                    UiAction::WslUpdate,
                                    self.locked() || !self.idle() || unavailable,
                                    cx,
                                )
                                .when_some(
                                    disabled_reason(self.locked(), None).or_else(|| {
                                        if !self.idle() {
                                            Some("有环境在接管或需要恢复时不能升级：升级会重启 WSL")
                                        } else if unavailable {
                                            Some("没有找到 wsl.exe，无法升级")
                                        } else {
                                            None
                                        }
                                    }),
                                    |button, reason| button.tooltip(reason),
                                )
                                .primary()
                                .icon(design_icon("play", 15., SURFACE)),
                            ),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_3()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .flex_1()
                            .min_w(px(260.))
                            .child(key_value("WSL 版本", wsl_value("version")))
                            .child(key_value("WSL2 内核", wsl_value("kernel_version")))
                            .child(key_value("Windows 版本", wsl_value("windows_version")))
                            .child(key_value("wsl.exe", wsl_value("executable"))),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .flex_1()
                            .min_w(px(260.))
                            .child(key_value("默认版本", default_version))
                            .child(key_value("默认发行版", default_distribution))
                            .child(key_value("发行版", distributions))
                            .child(key_value(
                                "权限",
                                match elevated {
                                    Some(true) => "管理员",
                                    Some(false) => "标准用户（升级时可能要确认管理员权限）",
                                    None => "未读取",
                                },
                            )),
                    ),
            )
            .children(checks)
            .when_some(self.wsl_update_result.as_ref(), |body, update| {
                body.child(key_value(
                    "上次升级",
                    super::backend::wsl_update_notice(update),
                ))
            })
            .when_some(self.wsl_platform_error.clone(), |body, error| {
                body.child(alert("wsl-platform-error", AlertTone::Error, error))
            })
            .child(div().text_sm().text_color(rgb(MUTED)).child(hint))
    }

    /// 检测结果只对检测时的那版配置有效：之后又保存过这个环境的住宅代理，或者保存过
    /// 设置（第一跳在设置里），就不再显示旧结论。
    fn residential_probe_stale(&self) -> bool {
        let environment = self
            .selected_row()
            .and_then(|row| row["revision"].as_str())
            .unwrap_or("0");
        self.residential_probe.as_ref().is_some_and(|report| {
            report["revision"].as_str() != Some(environment)
                || report["profile_revision"].as_str()
                    != Some(self.revision.as_str().unwrap_or("0"))
        })
    }

    /// 住宅代理卡片顶部：检测状态和「检测」按钮。
    fn residential_probe_row(&self, cx: &Context<Self>) -> Div {
        let (label, tone) = super::backend::residential_probe_badge(
            self.residential_probe.as_ref(),
            self.residential_probe_checking,
            self.residential_probe_error.as_deref(),
            self.residential_probe_stale(),
        );
        let (color, background) = match tone {
            "ok" => (TEAL, SUCCESS_BG),
            "warning" => (AMBER, WARNING_BG),
            "failed" => (RUST, super::theme::DANGER_BG),
            _ => (MUTED, SURFACE_SOFT),
        };
        let checked = self
            .residential_probe_at
            .filter(|_| !self.residential_probe_stale())
            .map(|at| elapsed_label(at, "检测"));
        div()
            .flex()
            .items_center()
            .justify_between()
            .gap_3()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(badge(label, color, background))
                    .child(info_tip(
                        "environment-probe-tip",
                        "只用已保存的配置，检查住宅代理能否从 Windows 直连、能否经宿主 SOCKS5 连接。直连检测会把凭据发给住宅代理商，点检测前会先确认；非白名单网站仍由住宅代理出站。",
                    ))
                    .when_some(checked, |row, checked| {
                        row.child(div().text_sm().text_color(rgb(MUTED)).child(checked))
                    }),
            )
            .child(
                self.button(
                    "environment-residential-probe",
                    "检测",
                    UiAction::ResidentialProbe,
                    self.locked() || self.residential_probe_checking,
                    cx,
                )
                .icon(design_icon("refresh", 15., MUTED)),
            )
    }

    /// 检测结束（或失败）后弹出结果对话框；卡片里只保留状态和检测时间。
    pub(crate) fn show_residential_probe_dialog(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let error = self.residential_probe_error.clone();
        let report = self
            .residential_probe
            .as_ref()
            .filter(|_| !self.residential_probe_stale())
            .map(|report| {
                let verdict = report["verdict"].as_str().unwrap_or("unreachable");
                (
                    super::backend::residential_probe_summary(verdict).to_owned(),
                    super::backend::residential_stage_text(&report["direct"]),
                    super::backend::residential_stage_text(&report["chained"]),
                )
            });
        if error.is_none() && report.is_none() {
            return;
        }
        let spec = MessageDialog::notice("residential-probe-result", "检测结果", "关闭", |_, _| {});
        window.open_dialog(cx, move |dialog, _, cx| {
            let body = if let Some(error) = &error {
                div().child(alert(
                    "residential-probe-error",
                    AlertTone::Error,
                    error.clone(),
                ))
            } else if let Some((summary, direct, chained)) = &report {
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(div().text_sm().text_color(rgb(INK)).child(summary.clone()))
                    .child(key_value("直接连接", direct.clone()))
                    .child(key_value("经宿主 SOCKS5", chained.clone()))
            } else {
                div()
            };
            spec.render(dialog, body, cx)
        });
    }

    /// 有保存按钮的页面：规则页和设置页。
    fn page_save_scope(&self) -> Option<SaveScope> {
        match self.page {
            Page::Policy => Some(SaveScope::Policy),
            Page::Settings => Some(SaveScope::Settings),
            _ => None,
        }
    }

    /// 规则页、设置页底部的固定栏，不随页面滚动：右边是保存按钮，有未保存修改或上次保存
    /// 失败时按钮左边显示对应标签；保存结果用窗口右上角的通知弹出。
    fn save_footer(&self, scope: SaveScope, cx: &Context<Self>) -> Div {
        let id = match scope {
            SaveScope::Policy => "save-policy",
            _ => "settings-save",
        };
        let reason = disabled_reason(self.locked(), None).or_else(|| {
            if self.profile_path.is_none() {
                Some("尚未读取配置库，请先连接后台")
            } else if scope == SaveScope::Settings
                && self.profile_exists
                && !self.unsaved.settings
                && !self.failed_saves.contains(scope)
            {
                Some("网络与 DNS、转发限制没有未保存的修改")
            } else {
                None
            }
        });
        div()
            .flex()
            .flex_shrink_0()
            .items_center()
            .justify_end()
            .gap_2()
            .px_3()
            .py_2()
            .bg(rgb(SURFACE))
            .border_t_1()
            .border_color(rgb(RULE))
            .when(scope == SaveScope::Settings, |bar| {
                bar.child(
                    div().flex_1().text_color(rgb(MUTED)).child(
                        "网络与 DNS、转发限制需保存。桌面运行和自动检查更新的更改立即生效。",
                    ),
                )
            })
            .children(self.unsaved_badge(scope))
            .child(
                self.button(
                    id,
                    scope.action(),
                    UiAction::Save(scope),
                    reason.is_some(),
                    cx,
                )
                .primary()
                .when_some(reason, |button, reason| button.tooltip(reason)),
            )
    }

    /// 设置页「关于」分区：logo、名称、版本和一句说明，下面是组成、运行平台和配置库位置。
    /// 版本是这个桌面端编译时的版本；后台状态里没有版本号，这里不显示正在运行的后台版本。
    fn about_page(&self) -> SettingPage {
        const SUMMARY: &str = "在同一个窗口管理 WSL2 和 Hyper-V 环境。每个环境可以单独配置住宅代理，同时接管。白名单 TCP 直连，其余经住宅代理出网，链路失败时阻断连接。";
        let version = env!("CARGO_PKG_VERSION");
        let profile_path: SharedString = self
            .profile_path
            .clone()
            .unwrap_or_else(|| "等待后台返回路径".into())
            .into();
        let header = SettingItem::render(move |_, _, _| {
            div()
                .flex()
                .items_center()
                .gap_3()
                .child(app_icon(48.))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .min_w_0()
                        .child(
                            div()
                                .text_sm()
                                .text_color(rgb(INK))
                                .child(super::theme::TITLE),
                        )
                        .child(
                            div()
                                .text_sm()
                                .text_color(rgb(MUTED))
                                .child(format!("版本 {version}")),
                        )
                        .child(div().text_sm().text_color(rgb(MUTED)).child(SUMMARY)),
                )
        })
        .keywords(["关于", "版本", super::theme::TITLE]);
        let path_item = setting_row("配置库", move |_| {
            let tip = profile_path.clone();
            div()
                .id("about-profile-path")
                .max_w(px(360.))
                .truncate()
                .font_family(MONO_FONT)
                .text_sm()
                .text_color(rgb(MUTED))
                .child(profile_path.clone())
                .tooltip(move |window, cx| text_tip(tip.clone(), window, cx))
        });
        SettingPage::new("关于").resettable(false).group(
            SettingGroup::new()
                .item(header)
                .item(value_item(
                    "按环境",
                    "WSL 配置由 WSL 后台保存，Hyper-V 每台虚拟机有独立的配置库和转发进程。",
                ))
                .item(value_item(
                    "组成",
                    if super::backend::separate_updates() {
                        "桌面与 WSL 后台分开安装，Hyper-V 使用桌面配套的控制器。"
                    } else {
                        "桌面、Hyper-V 和 WSL 后台可分别更新。退出桌面后，独立后台继续管理自动任务。"
                    },
                ))
                .item(value_item(
                    "运行平台",
                    format!("Windows · {}", std::env::consts::ARCH),
                ))
                .item(path_item),
        )
    }

    /// 环境详情「住宅代理」一段里的检测：只显示状态、检测时间和「检测」按钮；
    /// 检测结果用对话框弹出，状态照常更新。
    fn residential_probe_panel(&self, cx: &Context<Self>) -> Div {
        self.residential_probe_row(cx)
    }

    /// 设置页用 gpui-kit 的 Settings：左边按分区切换，右边是当前分区的设置项。输入框沿用
    /// 页面自己的输入状态，草稿、未保存检测和底部「保存设置」都不变；保存时提交所有分区的
    /// 字段，不只是当前看到的这一个分区。
    fn settings_page(&self, cx: &Context<Self>) -> Div {
        let view = cx.entity().clone();
        let locked = self.locked();
        let input = |label: &'static str, field: &Field| {
            let field = field.clone();
            setting_row(label, move |horizontal| {
                setting_input(&field, locked, horizontal)
            })
        };
        let network = SettingPage::new("网络与 DNS")
            .resettable(false)
            .group(
                SettingGroup::new()
                    .title("网络入口")
                    .item(input("宿主 SOCKS5", &self.fields.first_hop)),
            )
            .group(
                SettingGroup::new()
                    .title("受管 DNS")
                    .item(input("DoH 上游 IPv4:端口", &self.fields.dns_upstream))
                    .item(input("TLS 主机名", &self.fields.dns_tls_name))
                    .item(input("健康检查域名", &self.fields.health_domain)),
            )
            .group(
                SettingGroup::new()
                    .title("白名单域名解析")
                    .description(
                        "命中域名白名单的查询由 Windows 直接问这个国内 DoH，让直连站点拿到国内地址；连不上时仍经代理链。上游留空即关闭，全部经代理链解析。",
                    )
                    .item(input("国内 DoH 上游 IPv4:端口", &self.fields.direct_dns_upstream))
                    .item(input("国内 DoH TLS 主机名", &self.fields.direct_dns_tls_name)),
            )
            .group(
                SettingGroup::new()
                    .title("远端解析")
                    .description(
                        "白名单以外的域名先回一个占位地址，连接时把域名交给住宅代理解析，省掉一次经代理链的 DNS 往返。住宅代理不支持按域名连接时自动不启用。下次启动接管时生效。",
                    )
                    .item(setting_row("白名单以外的域名由住宅代理解析", {
                        let view = view.clone();
                        let checked = self.fake_ip_draft;
                        move |_| {
                            let view = view.clone();
                            Checkbox::new("settings-fake-ip")
                                .checked(checked)
                                .disabled(locked)
                                .on_click(move |checked: &bool, _, cx: &mut App| {
                                    view.update(cx, |this, cx| {
                                        this.set_fake_ip_draft(*checked, cx)
                                    });
                                })
                        }
                    })),
            );
        let limits = SettingPage::new("转发限制").resettable(false).group(
            SettingGroup::new()
                .item(input(
                    "并发 TCP 上限（条）",
                    &self.fields.max_tcp_connections,
                ))
                .item(input("TCP 空闲断开（秒）", &self.fields.tcp_idle_timeout))
                .item(input(
                    "半关闭等待（秒）",
                    &self.fields.tcp_half_close_timeout,
                ))
                .footer(|_, _| "下次启动接管时生效。"),
        );
        // 开机自启沿用已经配好主题色的 Checkbox；gpui-kit 的 Switch 颜色没有跟应用主题设置。
        let autostart = self.autostart_enabled;
        let autostart_view = view.clone();
        let island = self.island_enabled;
        let island_view = view.clone();
        let notifications = self.system_notifications;
        let notifications_view = view.clone();
        let opacity = self.opacity.clone();
        let wsl_status = if self.status_valid {
            format!("已连接 · {} 个环境由后台管理", self.owned_sessions().len())
        } else {
            "未确认，请点击底栏后台图标重新连接".to_owned()
        };
        let vm_status = self.vm.summary();
        let runtime = SettingPage::new("桌面运行").resettable(false).group(
            SettingGroup::new()
                .title("启动与托盘")
                .description("登录 Windows 后启动到托盘，连接 WSL 后台并读取各虚拟机会话。不会自动启动虚拟机。")
                .item(setting_row("开机自动启动", move |_| {
                    let view = autostart_view.clone();
                    Checkbox::new("settings-autostart")
                        .checked(autostart)
                        .disabled(locked || super::backend::attached())
                        .on_click(move |checked: &bool, _, cx: &mut App| {
                            view.update(cx, |this, cx| this.set_autostart(*checked, cx));
                        })
                }))
                .item(setting_row("屏幕顶部状态岛", move |_| {
                    let view = island_view.clone();
                    Checkbox::new("settings-island").checked(island).on_click(
                        move |checked: &bool, _, cx: &mut App| {
                            view.update(cx, |this, cx| this.set_island(*checked, cx));
                        },
                    )
                }))
                // 进入需要恢复、后台失联、升级失败时弹 Windows 通知（决策 45）。
                .item(setting_row("系统通知", move |_| {
                    let view = notifications_view.clone();
                    Checkbox::new("settings-notifications")
                        .checked(notifications)
                        .on_click(move |checked: &bool, _, cx: &mut App| {
                            view.update(cx, |this, cx| this.set_system_notifications(*checked, cx));
                        })
                }))
                .item(setting_row("不透明度", move |_| {
                    opacity_control(&opacity)
                }))
                .item(value_item("关闭窗口", "隐藏到托盘，保留接管"))
                .item(value_item("托盘退出", if super::backend::attached() {
                    "虚拟机空闲后仅关闭界面，保留 WSL 后台"
                } else {
                    "请先停止虚拟机，WSL 接管按确认提示处理"
                })),
        ).group(
            SettingGroup::new()
                .title("后台管理")
                .description("在「环境」页分别启停。多个转发进程可以同时运行。")
                .item(value_item("WSL 后台", wsl_status))
                .item(value_item("Hyper-V", vm_status))
                .item(value_item("WSL 配置库", "SQLite"))
                .item(value_item(
                    "配置状态",
                    if self.profile_exists {
                        "已加载"
                    } else {
                        "待初始化"
                    },
                ))
                .item(value_item(
                    "Revision",
                    self.revision.as_str().unwrap_or("0").to_owned(),
                )),
        );
        let wsl = SettingPage::new("WSL 平台")
            .resettable(false)
            .description("wsl.exe 与共享的 WSL2 内核；发行版本身在「环境」页管理。")
            .group(SettingGroup::new().item(view_item(
                &view,
                &["WSL", "wsl.exe", "内核", "升级", "版本"],
                |this, cx| this.wsl_platform_body(cx),
            )));
        let auto_update = self.updater.auto;
        let auto_update_view = view.clone();
        let auto_install = self.updater.auto_install;
        let auto_install_view = view.clone();
        let about = self.about_page().group(if super::backend::separate_updates() {
            SettingGroup::new()
                .title("更新")
                .item(value_item("手动更新", "桌面与 WSL 后台分开安装，请分别管理更新。"))
        } else {
            SettingGroup::new()
                .title("更新")
                .description("启动 15 秒后检查 GitHub，之后每天一次。只经宿主 SOCKS5，GitHub 会看到代理出口 IP。开启两项后，所有环境空闲且隐藏到托盘满 1 分钟才会自动下载并安装。发布包校验 SHA-256，尚无代码签名。")
                .item(setting_row("自动检查更新", move |_| {
                    let view = auto_update_view.clone();
                    Checkbox::new("settings-auto-update")
                        .checked(auto_update)
                        .on_click(move |checked: &bool, _, cx: &mut App| {
                            view.update(cx, |this, cx| this.set_auto_update(*checked, cx));
                        })
                }))
                .item(setting_row("空闲时在托盘自动安装",move |_|{
                    let view=auto_install_view.clone();
                    Checkbox::new("settings-auto-install").checked(auto_install).on_click(move |checked:&bool,_,cx:&mut App|{
                        view.update(cx,|this,cx|this.set_auto_install(*checked,cx));
                    })
                }))
                .item(view_item(
                    &view,
                    &["更新", "升级", "新版本", "检查更新"],
                    |this, cx| this.update_panel(cx),
                ))
        });
        let onboarding_view = view.clone();
        let about = about.group(
            SettingGroup::new()
                .title("使用引导")
                .description("第一次打开时自动显示，带你认识各个页面；随时可以再看一遍。")
                .item(setting_row("重新运行引导", move |_| {
                    let view = onboarding_view.clone();
                    Button::new("settings-onboarding")
                        .icon(design_icon("refresh", 15., MUTED))
                        .label("开始")
                        .on_click(move |_, _, cx: &mut App| {
                            view.update(cx, |this, cx| this.start_onboarding(cx));
                        })
                })),
        );
        let settings = Settings::new("settings")
            .sidebar_width(px(180.))
            .sidebar_size_range(px(160.)..px(240.))
            .with_group_variant(GroupBoxVariant::Outline)
            .pages([network, limits, runtime, wsl, about]);
        // 和环境页的两栏一样：外层定高，可拖动的分栏和分区内的滚动才排得开。
        div().flex().flex_col().h_full().min_h_0().child(
            div()
                .flex_1()
                .h_full()
                .min_h_0()
                .bg(rgb(SURFACE))
                .border_1()
                .border_color(rgb(RULE))
                // 外框是卡片圆角；裁掉超出的部分，左侧分区栏的底色才不会盖住圆角。
                .rounded(px(RADIUS_CARD))
                .overflow_hidden()
                .child(settings),
        )
    }
}

/// 设置项名称一栏的最小宽度，放得下最长的输入项名称「国内 DoH 上游 IPv4:端口」，
/// 同一分区里的输入框因此左边对齐。更长的名称只撑宽自己那一行，不换行。
const SETTING_LABEL_WIDTH: f32 = 160.;

/// 设置页的一项：左边是名称，输入框或值紧跟在名称栏后面。gpui-kit 自带的设置项横排时
/// 把名称和输入框推到两端，窗口一宽中间就空出一大块，所以设置页的项都用这个自己排。
/// 分区窄到上下排时名称在上、内容占满一行，`field` 收到的参数表示当前是否横排。
/// 自定义项默认只在搜索框为空时显示，名称同时设为搜索关键字，照样能按名称过滤。
/// 全局不透明度滑块（状态岛和应用窗口共用），右边写当前百分比。只调底色，
/// 文字始终是实色。
fn opacity_control(state: &Entity<gpui_kit::component::slider::SliderState>) -> Div {
    div()
        .w(px(260.))
        .flex()
        .items_center()
        .gap_3()
        .child(
            div().flex_1().child(
                gpui_kit::component::slider::Slider::new(state).accessibility_label("不透明度"),
            ),
        )
        .child(
            div()
                .w(px(40.))
                .text_sm()
                .font_family(MONO_FONT)
                .text_color(rgb(MUTED))
                .child(format!("{}%", super::opacity::percent())),
        )
}

fn setting_row<E: IntoElement>(
    label: &'static str,
    field: impl Fn(bool) -> E + 'static,
) -> SettingItem {
    SettingItem::render(move |options, _, _| {
        let horizontal = options.layout() == Axis::Horizontal;
        div()
            .w_full()
            .flex()
            .gap_3()
            .map(|row| {
                if horizontal {
                    row.flex_row().items_center()
                } else {
                    row.flex_col()
                }
            })
            .child(
                div()
                    .flex_none()
                    .when(horizontal, |name| name.min_w(px(SETTING_LABEL_WIDTH)))
                    .text_sm()
                    .text_color(rgb(INK))
                    .child(label),
            )
            .child(
                div()
                    .min_w_0()
                    .map(|value| {
                        if horizontal {
                            value.flex_1()
                        } else {
                            value.w_full()
                        }
                    })
                    .child(field(horizontal)),
            )
    })
    .keywords([label])
}

/// 设置项里的输入框，沿用页面自己的输入状态。横排时定宽、竖排时占满。`locked` 直接传给
/// 输入框，不用 `SettingItem::disabled`：那会让整项变暗，每次保存整个分区都会闪一下。
fn setting_input(field: &Field, locked: bool, horizontal: bool) -> AnyElement {
    match field {
        Field::Single(state) => Input::new(state)
            .disabled(locked)
            .map(|input| {
                if horizontal {
                    input.w_64()
                } else {
                    input.w_full()
                }
            })
            .into_any_element(),
        Field::Multi(state) => Textarea::new(state)
            .h(px(96.))
            .disabled(locked)
            .map(|input| {
                if horizontal {
                    input.w_64()
                } else {
                    input.w_full()
                }
            })
            .into_any_element(),
    }
}

/// 只读的一项：名称后面是一段说明文字。
fn value_item(label: &'static str, value: impl Into<SharedString>) -> SettingItem {
    let value = value.into();
    setting_row(label, move |_| {
        div().text_sm().text_color(rgb(MUTED)).child(value.clone())
    })
}

/// 一整块自定义内容的一项，用桌面端自己的绘制方法。Settings 在桌面视图的 `render` 返回之后
/// 才布局这些项，那时视图已经释放，可以 `update` 拿到 `Context` 来挂按钮回调。自定义项默认
/// 只在搜索框为空时显示，`keywords` 让它在搜索时也能被找到。
fn view_item(
    view: &Entity<Desktop>,
    keywords: &'static [&'static str],
    render: impl Fn(&Desktop, &Context<Desktop>) -> Div + 'static,
) -> SettingItem {
    let view = view.clone();
    SettingItem::render(move |_, _, cx| view.update(cx, |this, cx| render(this, cx)))
        .keywords(keywords.iter().copied())
}

impl Render for Desktop {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .flex()
            .flex_col()
            .font_family(super::theme::UI_FONT)
            .text_sm()
            .text_color(rgb(INK))
            .bg(rgb(PAPER))
            .child(self.title_bar(cx))
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_h_0()
                    .child(self.sidebar(cx))
                    .child(
                        div()
                            .relative()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w_0()
                            .child(
                                div()
                                    .id("page-scroll")
                                    .flex_1()
                                    .min_h_0()
                                    .overflow_y_scroll()
                                    .p_3()
                                    .child(self.page_content(window, cx)),
                            )
                            .when_some(self.page_save_scope(), |column, scope| {
                                column.child(self.save_footer(scope, cx))
                            })
                            // 使用引导盖在内容区上，侧栏不盖，见 [`super::onboarding`]。
                            .children(self.onboarding_overlay(cx)),
                    ),
            )
            .child(self.status_bar(cx))
    }
}

/// 环境在接管或需要恢复时，改它的设置、备份、删除都会被后台拒绝；返回置灰的原因（决策 48）。
pub(crate) fn environment_change_blocked(phase: &str) -> Option<&'static str> {
    match phase {
        "idle" => None,
        "unknown" => Some("后台状态未确认，先重新连接后台"),
        _ => Some("先停止这个环境的接管"),
    }
}

/// 按钮置灰的原因：有操作在进行时先说这个，否则是 `blocked`。都没有时为 `None`。
pub(crate) fn disabled_reason(locked: bool, blocked: Option<&'static str>) -> Option<&'static str> {
    if locked {
        Some("有操作在进行或等待确认，完成后再试")
    } else {
        blocked
    }
}

impl Desktop {
    /// 环境页的按钮置灰的原因：有操作在进行，或右侧的表单还开着（决策 48）。
    fn controls_locked_reason(&self) -> &'static str {
        disabled_reason(self.management_locked(), None).unwrap_or("先保存或取消右侧的表单")
    }
}

impl Desktop {
    /// 环境的图标：发行版自带的那个（新格式的发行版在安装目录下放一个 `shortcut.ico`，
    /// 开始菜单用的也是它）；旧格式没有这个文件时用终端图标。不在程序里打包各家的 logo。
    fn environment_icon(&self, base_path: &str) -> AnyElement {
        match self.distro_icon(base_path) {
            Some(path) => img(path).size(px(20.)).flex_shrink_0().into_any_element(),
            None => icon("icons/square-terminal.svg").into_any_element(),
        }
    }

    pub(crate) fn distro_icon(&self, base_path: &str) -> Option<std::path::PathBuf> {
        let base_path = base_path.trim();
        if base_path.is_empty() || base_path == "未读取" {
            return None;
        }
        self.distro_icons
            .borrow_mut()
            .entry(base_path.to_owned())
            .or_insert_with(|| {
                let path = Path::new(base_path).join("shortcut.ico");
                path.is_file().then_some(path)
            })
            .clone()
    }
}

#[cfg(test)]
mod tests {
    use super::platform_distribution_count;
    use serde_json::json;

    #[test]
    fn missing_platform_data_is_distinct_from_an_empty_list() {
        assert_eq!(platform_distribution_count(None), "未读取");
        assert_eq!(platform_distribution_count(Some(&json!({}))), "未读取");
        assert_eq!(
            platform_distribution_count(Some(&json!({"distributions":[],"wsl1":[]}))),
            "0 个（0 个 WSL1）"
        );
        assert_eq!(
            platform_distribution_count(Some(&json!({"distributions":[{}]}))),
            "1 个"
        );
    }
}
