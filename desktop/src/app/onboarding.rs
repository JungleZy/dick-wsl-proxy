//! 使用引导：第一次打开时自动开始，之后可以在「设置 › 关于」重新运行。
//!
//! 引导是画在内容区上的一张卡片，不进 gpui-kit 的对话框栈：启动时的加载框、预检和确认框
//! 都靠 `close_dialog` 关最上面那个，引导要是也做成对话框就会被关错。卡片下面垫一层半透明
//! 遮罩，只盖内容区，侧栏照常能点。每一步先切到对应的页面，再讲这一页做什么。
//!
//! 「已看过」在点「完成」或「跳过引导」时才记进注册表，不在显示时记：开机自启藏在托盘时
//! 引导已经开始，用户却没看到。

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::{prelude::*, *};
use winreg::RegKey;
use winreg::enums::HKEY_CURRENT_USER;

use super::components::design_icon;
use super::model::Page;
use super::state::Desktop;
use super::theme::{
    ACCENT, INK, MUTED, PREFERENCES_KEY, RADIUS_CARD, RULE, SURFACE, app_rgb as rgb,
};

const DONE_VALUE: &str = "OnboardingDone";

/// 引导的一步：切到哪一页、标题和几段说明。
pub(crate) struct Step {
    pub(crate) page: Page,
    pub(crate) title: &'static str,
    pub(crate) body: &'static [&'static str],
}

pub(crate) const STEPS: &[Step] = &[
    Step {
        page: Page::Overview,
        title: "欢迎使用 WSL Proxy",
        body: &[
            "它只接管你选定的 WSL2 发行版：白名单 TCP 直连，其余流量经住宅代理出网。住宅端点可从 Windows 直连，也可经宿主 SOCKS5 双跳；链路失败就断网。其他发行版和 Windows 本身的网络不变。",
            "接下来几步带你认识各个页面。随时可以跳过，之后在「设置 › 关于」里可以重新运行引导。",
        ],
    },
    Step {
        page: Page::Settings,
        title: "先确认宿主 SOCKS5",
        body: &[
            "在「网络与 DNS」里填 Windows 上已有的 SOCKS5 代理地址。住宅代理直连不可用时，它会作为双跳里的第一跳；DNS 按需修改。",
            "改完点底部的「保存设置」。新装的程序要先保存一次设置，才能启动接管。",
        ],
    },
    Step {
        page: Page::Policy,
        title: "写好直连规则",
        body: &[
            "IP / CIDR、精确域名、域名后缀三列，每行一条。命中的 TCP 由 Windows 直接连，UDP（含 QUIC）和其他 TCP 走住宅代理。",
            "新建的配置库已经预填了一批国内常用服务的域名后缀。改完点「保存规则」。",
        ],
    },
    Step {
        page: Page::Environment,
        title: "选好环境，配住宅代理",
        body: &[
            "左边列出本机的 WSL 发行版，也可以在这里新增一个。选中后点右上角的「其他 → 编辑」，填这个环境的住宅代理（SOCKS5 或 HTTP）。",
            "每个环境用自己的住宅代理，单独保存，可以同时接管多个。保存后可以点「检测」确认连得上。",
        ],
    },
    Step {
        page: Page::Environment,
        title: "打开环境里的应用",
        body: &[
            "选中环境后点详情右上角的「应用」，打开「已安装应用」窗口：列出这个环境里的图形应用，点一下以默认用户启动。窗口可以和主窗口并排当启动器用，跟着环境页正在看的环境切换。",
            "按 Tab 选择应用，按 Enter 或空格启动。右键或 Shift+F10 可隐藏应用、创建桌面快捷方式。标题栏的升级按钮会在环境里用 apt 升级软件包。",
            "环境没在接管时，从这里启动的应用会直连上网。只有一个环境在接管时，屏幕顶部的状态岛也会列出它的应用。",
        ],
    },
    Step {
        page: Page::Overview,
        title: "启动和停止接管",
        body: &[
            "在首页的环境卡片、环境列表或详情里点「启动」。程序会先预检，缺东西会问你要不要装上，最后弹确认框。",
            "注意：启动接管会把目标的时区改成住宅出口所在时区，并重启这个发行版，里面正在运行的程序都会被结束。",
            "要停下来点「停止」，或者用托盘菜单的「停止全部接管」。",
        ],
    },
    Step {
        page: Page::Connection,
        title: "查看连接",
        body: &[
            "这里列出正在进行和已经结束的连接，看得到每条走的是直连还是代理。",
            "多个环境同时接管时，点「检测出口」选择目标。全局 UDP 会标出状态异常的环境。这里也可以导出脱敏诊断。",
        ],
    },
    Step {
        page: Page::Logs,
        title: "运行日志",
        body: &["后台的运行日志都在这里，可以搜索，也可以只看错误或警告。出了问题先来这里看原因。"],
    },
    Step {
        page: Page::Overview,
        title: "关窗只收进托盘",
        body: &[
            "点窗口右上角的关闭只把窗口收进托盘，接管照常运行；从托盘菜单「退出」才会停止全部接管并关闭后台。",
            "标题栏和底部状态栏随时显示接管和后台状态。引导到此结束，想再看一遍就去「设置 › 关于」。",
        ],
    },
];

/// 偏好里是否已经看过引导；没设置过或读不出来按没看过算。
pub(crate) fn done_preference() -> bool {
    RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey(PREFERENCES_KEY)
        .and_then(|key| key.get_value::<u32, _>(DONE_VALUE))
        .is_ok_and(|value| value != 0)
}

fn persist_done() -> Result<(), String> {
    let (key, _) = RegKey::predef(HKEY_CURRENT_USER)
        .create_subkey(PREFERENCES_KEY)
        .map_err(|error| format!("onboarding_preference_open_failed:{error}"))?;
    key.set_value(DONE_VALUE, &1u32)
        .map_err(|error| format!("onboarding_preference_write_failed:{error}"))
}

/// 从 `current` 往前或往后走一步；走出最后一步返回 `None`（引导结束），第一步不能再往回。
pub(crate) fn moved(current: usize, forward: bool) -> Option<usize> {
    if forward {
        let next = current + 1;
        (next < STEPS.len()).then_some(next)
    } else {
        Some(current.saturating_sub(1))
    }
}

/// 手动切页跟随对应的介绍。同页的连续步骤保留当前进度。
fn step_for_page(current: usize, page: Page) -> usize {
    if STEPS[current].page == page {
        return current;
    }
    STEPS
        .iter()
        .position(|step| step.page == page)
        .unwrap_or(current)
}

impl Desktop {
    pub(crate) fn select_page(&mut self, page: Page) {
        self.page = page;
        self.onboarding = self.onboarding.map(|step| step_for_page(step, page));
    }

    /// 从第一步开始引导；「设置 › 关于」里的按钮也调它。
    pub(crate) fn start_onboarding(&mut self, cx: &mut Context<Self>) {
        self.show_onboarding_step(0, cx);
    }

    fn show_onboarding_step(&mut self, step: usize, cx: &mut Context<Self>) {
        self.onboarding = Some(step);
        if self.page != STEPS[step].page {
            self.open_page(STEPS[step].page, cx);
        }
        cx.notify();
    }

    fn move_onboarding(&mut self, forward: bool, cx: &mut Context<Self>) {
        let Some(current) = self.onboarding else {
            return;
        };
        match moved(current, forward) {
            Some(step) => self.show_onboarding_step(step, cx),
            None => self.finish_onboarding(cx),
        }
    }

    /// 结束引导（完成或跳过），记下已经看过。记不进去只影响下次启动会不会再出现。
    fn finish_onboarding(&mut self, cx: &mut Context<Self>) {
        self.onboarding = None;
        if let Err(error) = persist_done() {
            self.fail(
                format!(
                    "没能记下已看过引导，下次打开还会出现：{}",
                    super::backend::humanize_error(&error)
                ),
                cx,
            );
        }
        cx.notify();
    }

    /// 盖在内容区上的遮罩和引导卡片；没有引导时为 `None`。
    pub(crate) fn onboarding_overlay(&self, cx: &Context<Self>) -> Option<impl IntoElement> {
        let index = self.onboarding?;
        let step = STEPS.get(index)?;
        let last = index + 1 == STEPS.len();
        let mut dots = div().flex().items_center().gap_1();
        for dot in 0..STEPS.len() {
            dots = dots.child(div().size(px(6.)).rounded_full().bg(rgb(if dot == index {
                ACCENT
            } else {
                RULE
            })));
        }
        let mut body = div().flex().flex_col().gap_2();
        for paragraph in step.body {
            body = body.child(div().text_sm().text_color(rgb(INK)).child(*paragraph));
        }
        let mut actions = div().flex().items_center().gap_2();
        if index > 0 {
            actions = actions.child(
                Button::new("onboarding-back")
                    .label("上一步")
                    .on_click(cx.listener(|this, _, _, cx| this.move_onboarding(false, cx))),
            );
        }
        actions = actions.child(
            Button::new("onboarding-next")
                .label(if last { "完成" } else { "下一步" })
                .primary()
                .on_click(cx.listener(|this, _, _, cx| this.move_onboarding(true, cx))),
        );
        let card =
            div()
                .id("onboarding-card")
                .w(px(440.))
                .flex()
                .flex_col()
                .gap_3()
                .p_5()
                .bg(rgb(SURFACE))
                .border_1()
                .border_color(rgb(RULE))
                .rounded(px(RADIUS_CARD))
                .shadow_lg()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .child(design_icon("info", 16., ACCENT))
                                .child(div().text_sm().text_color(rgb(INK)).child(step.title)),
                        )
                        .child(div().text_sm().text_color(rgb(MUTED)).child(format!(
                            "{} / {}",
                            index + 1,
                            STEPS.len()
                        ))),
                )
                .child(body)
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .pt_1()
                        .child(dots)
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .when(!last, |row| {
                                    row.child(
                                        Button::new("onboarding-skip")
                                            .label("跳过引导")
                                            .ghost()
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.finish_onboarding(cx)
                                            })),
                                    )
                                })
                                .child(actions),
                        ),
                );
        Some(
            div()
                .id("onboarding-overlay")
                .absolute()
                .inset_0()
                .flex()
                .items_center()
                .justify_center()
                .p_6()
                // 遮罩挡住下面页面的点击；侧栏不在遮罩里，照常能切页。
                .occlude()
                .bg(rgba(0x0000_0038))
                .child(card),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::{STEPS, moved, step_for_page};
    use crate::app::model::Page;

    #[test]
    fn manual_navigation_matches_the_page_and_preserves_same_page_steps() {
        for (index, step) in STEPS.iter().enumerate() {
            assert_eq!(step_for_page(index, step.page), index);
        }
        for page in [
            Page::Overview,
            Page::Environment,
            Page::Settings,
            Page::Policy,
            Page::Logs,
            Page::Connection,
        ] {
            assert!(STEPS[step_for_page(1, page)].page == page);
        }
    }

    #[test]
    fn walks_forward_and_ends_after_last_step() {
        assert_eq!(moved(0, true), Some(1));
        assert_eq!(moved(STEPS.len() - 2, true), Some(STEPS.len() - 1));
        assert_eq!(moved(STEPS.len() - 1, true), None);
    }

    #[test]
    fn going_back_stops_at_first_step() {
        assert_eq!(moved(3, false), Some(2));
        assert_eq!(moved(0, false), Some(0));
    }

    #[test]
    fn starts_and_ends_on_home_page() {
        assert!(
            STEPS
                .first()
                .is_some_and(|step| step.page == Page::Overview)
        );
        assert!(STEPS.last().is_some_and(|step| step.page == Page::Overview));
        assert!(STEPS.iter().all(|step| !step.body.is_empty()));
    }
}
