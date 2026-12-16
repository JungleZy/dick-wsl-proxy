//! 「已安装应用」独立窗口：列出环境里的图形应用，点一下以默认用户启动。
//!
//! 窗口不自己和后台通信：列表、读取中、失败原因和启动结果都在主界面 [`Desktop`] 里，
//! 「启动」「重新读取」也交给主界面发请求。窗口画的是自己手里的一份 [`Snapshot`]，
//! 从不在重画时读主界面：Windows 会在创建、激活窗口时同步要求它画一帧，那时主界面
//! 往往正在处理点击（状态被占用），去读就会 panic、整个程序退出。快照由主界面打开
//! 窗口时交进来，之后在主界面每次通知（那时它的状态已经放开）时重拍。
//! 所以列表跟着环境页当前查看的环境走：在主窗口点另一个环境，这里换成那个环境的应用。
//!
//! 它是普通窗口（占任务栏、可以和主窗口并排、一直开着当启动器用）。主窗口藏进托盘时
//! 它留着；程序真正退出前要调用 [`close`]，还有窗口开着 gpui 就不会退出进程。

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::c_void;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicPtr, Ordering};

use windows_sys::Win32::Foundation::HWND;

use gpui_kit::component::menu::{ContextMenuExt as _, PopupMenuItem};
use gpui_kit::component::{
    Disableable as _, IconName, Sizable as _, TitleBar,
    button::{Button, ButtonVariants as _},
    progress::Progress,
    skeleton::Skeleton,
    spinner::Spinner,
};
use gpui_kit::{prelude::*, *};
use winreg::RegKey;
use winreg::enums::HKEY_CURRENT_USER;

use super::components::{app_icon, design_icon, text_tip};
use super::state::Desktop;
use super::theme::{
    ACCENT, AMBER, HOVER, INK, MUTED, PAPER, PREFERENCES_KEY, RADIUS_CONTROL, RADIUS_SMALL, RULE,
    RUST, SURFACE, SURFACE_SOFT, TEAL, UI_FONT, app_rgb as rgb,
};
use super::views::window_control_button;

const TITLE: &str = "WSL Proxy 已安装应用";
const WIDTH: f32 = 560.;
const HEIGHT: f32 = 520.;
/// 网格格子宽度和图标边长。
const TILE: f32 = 104.;
const ICON: f32 = 48.;

thread_local! {
    static HANDLE: RefCell<Option<AnyWindowHandle>> = const { RefCell::new(None) };
}

/// 应用窗口的 Win32 句柄，托盘找主窗口时据此排除它；没开着时为空。
static WINDOW: AtomicPtr<c_void> = AtomicPtr::new(null_mut());

pub(crate) fn hwnd() -> HWND {
    WINDOW.load(Ordering::Acquire)
}

/// 应用窗口是否开着。主界面据此决定读详情时要不要顺带重读应用列表。
pub(crate) fn is_open() -> bool {
    HANDLE.with(|slot| slot.borrow().is_some())
}

/// 网格里的一个应用。
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct AppTile {
    /// 桌面文件 ID，启动时交给后台。
    pub(crate) id: String,
    pub(crate) name: String,
    /// 图标文件在 Windows 上的路径（`\\wsl.localhost\发行版\…`）；找不到图标时是 `None`。
    pub(crate) icon: Option<std::path::PathBuf>,
}

/// 发行版里的绝对路径换成 Windows 经 WSL 网络共享读它的路径。
fn windows_path(distribution: &str, path: &str) -> std::path::PathBuf {
    let mut windows = format!(r"\\wsl.localhost\{distribution}");
    for part in path.split('/').filter(|part| !part.is_empty()) {
        windows.push('\\');
        windows.push_str(part);
    }
    windows.into()
}

/// 后台 `environment_apps` 的回复（`{"name": 发行版, "apps": [...]}`）里的应用。
/// 状态岛列被接管环境的应用时也用它。
pub(crate) fn tiles(listed: &serde_json::Value) -> Option<Vec<AppTile>> {
    let distribution = listed["name"].as_str();
    let apps = listed["apps"].as_array()?;
    Some(
        apps.iter()
            .filter_map(|app| {
                let id = app["id"].as_str()?;
                let name = app["name"].as_str().unwrap_or(id);
                let icon = distribution
                    .zip(app["icon"].as_str())
                    .map(|(distribution, path)| windows_path(distribution, path));
                Some(AppTile {
                    id: id.to_owned(),
                    name: name.to_owned(),
                    icon,
                })
            })
            .collect(),
    )
}

/// 升级软件包的进度（决策 53）：后台按 apt 的进度换算的百分比、阶段和 apt 正在做的事。
/// 后台还没报告进度时 `percent` 是 `None`。
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Upgrade {
    pub(crate) environment: String,
    pub(crate) percent: Option<u8>,
    pub(crate) stage: String,
    pub(crate) detail: String,
    pub(crate) seconds: u64,
}

/// 窗口要画的全部内容，从主界面拍下来。
#[derive(Clone, Default, PartialEq)]
pub(crate) struct Snapshot {
    /// 列表所属的环境；还没读到列表时是详情页正在看的环境。
    pub(crate) environment: Option<String>,
    /// 还没读到列表时是 `None`。
    pub(crate) apps: Option<Vec<AppTile>>,
    pub(crate) loading: bool,
    pub(crate) error: Option<String>,
    /// 主界面有变更操作在执行（编辑、删除环境等）。
    pub(crate) busy: bool,
    pub(crate) graphics: bool,
    pub(crate) launching: Option<String>,
    pub(crate) result: Option<Result<String, String>>,
    pub(crate) traffic: Option<&'static str>,
    pub(crate) disconnected: bool,
    /// 主题会变：主界面切换主题后快照不同，窗口跟着重画。
    pub(crate) dark: bool,
    /// 底色不透明度（百分比），设置里拖动时窗口跟着重画。
    pub(crate) opacity: u32,
    /// 这个环境里被隐藏的应用（桌面文件 ID，决策 52）。
    pub(crate) hidden: BTreeSet<String>,
    /// 正在放到桌面的应用。
    pub(crate) placing: Option<String>,
    /// 正在升级软件包时的进度。
    pub(crate) upgrade: Option<Upgrade>,
}

impl Desktop {
    pub(crate) fn launcher_snapshot(&self) -> Snapshot {
        let listed = self.environment_apps.as_ref();
        let environment = listed
            .and_then(|apps| apps["name"].as_str())
            .or_else(|| {
                self.environment_detail
                    .as_ref()
                    .and_then(|detail| detail["name"].as_str())
            })
            .map(str::to_owned);
        let apps = listed.and_then(tiles);
        let hidden = environment
            .as_deref()
            .and_then(|name| self.distro_id(name))
            .and_then(|id| self.hidden_apps.get(&id).cloned())
            .unwrap_or_default();
        let traffic = environment
            .as_deref()
            .and_then(|name| self.environment_traffic_hint(name));
        Snapshot {
            environment,
            apps,
            loading: self.environment_apps_loading,
            error: self.environment_apps_error.clone(),
            busy: self.management_locked()
                || self.detail_requests.loading()
                || self.environment_editor.is_some(),
            graphics: self.environment_apps_graphics(),
            launching: self.environment_launching.clone(),
            result: self.environment_launch_result.clone(),
            traffic,
            disconnected: !self.status_valid,
            dark: super::theme::is_dark(),
            opacity: super::opacity::percent(),
            hidden,
            placing: self.shortcut_pending.clone(),
            upgrade: self.upgrade_progress(),
        }
    }

    fn upgrade_progress(&self) -> Option<Upgrade> {
        let task = self
            .environment_task
            .as_ref()
            .filter(|task| task.kind == super::backend::Kind::EnvironmentUpgrade)?;
        let seconds = task.started.elapsed().as_secs();
        let marker = self
            .environment_progress_snapshot
            .as_ref()
            .filter(|progress| progress.epoch == task.epoch)
            .and_then(|progress| progress.marker.clone());
        Some(match marker {
            Some((percent, stage, detail)) => Upgrade {
                environment: task.name.clone(),
                percent: Some(percent),
                stage,
                detail,
                seconds,
            },
            None => Upgrade {
                environment: task.name.clone(),
                percent: None,
                stage: "等待后台报告进度".into(),
                detail: String::new(),
                seconds,
            },
        })
    }
}

/// 注册表偏好里记隐藏应用的值：JSON，发行版 ID → 桌面文件 ID 列表。
const HIDDEN_APPS_VALUE: &str = "HiddenApps";

/// 读隐藏的应用；没记过或读不懂时什么都不隐藏。
pub(crate) fn load_hidden_apps() -> BTreeMap<String, BTreeSet<String>> {
    RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey(PREFERENCES_KEY)
        .and_then(|key| key.get_value::<String, _>(HIDDEN_APPS_VALUE))
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

pub(crate) fn save_hidden_apps(hidden: &BTreeMap<String, BTreeSet<String>>) -> Result<(), String> {
    let text = serde_json::to_string(hidden).map_err(|error| error.to_string())?;
    let (key, _) = RegKey::predef(HKEY_CURRENT_USER)
        .create_subkey(PREFERENCES_KEY)
        .map_err(|error| format!("写不进注册表：{error}"))?;
    key.set_value(HIDDEN_APPS_VALUE, &text)
        .map_err(|error| format!("写不进注册表：{error}"))
}

/// 打开应用窗口；已经开着就叫到前面。开不出来不影响主窗口。
/// `snapshot` 由调用方（主界面）给：这时主界面的状态被占用，窗口不能自己去读。
pub(crate) fn open(desktop: Entity<Desktop>, snapshot: Snapshot, cx: &mut App) {
    if let Some(handle) = HANDLE.with(|slot| *slot.borrow()) {
        if handle
            .update(cx, |_, window, _| window.activate_window())
            .is_ok()
        {
            return;
        }
        HANDLE.with(|slot| *slot.borrow_mut() = None);
        WINDOW.store(null_mut(), Ordering::Release);
    }
    let bounds = Bounds::centered(None, size(px(WIDTH), px(HEIGHT)), cx);
    let mut options = TitleBar::window_options();
    options.window_bounds = Some(WindowBounds::Windowed(bounds));
    options.window_min_size = Some(size(px(360.), px(320.)));
    options.window_background = WindowBackgroundAppearance::Blurred;
    let opened = gpui_kit::open_window(options, cx, |window, cx| {
        window.set_window_title(TITLE);
        WINDOW.store(super::island::hwnd_of(window), Ordering::Release);
        window.on_window_should_close(cx, |_, _| {
            HANDLE.with(|slot| *slot.borrow_mut() = None);
            WINDOW.store(null_mut(), Ordering::Release);
            true
        });
        cx.new(|cx| Launcher::new(desktop, snapshot, cx))
    });
    if let Ok((handle, _)) = opened {
        // gpui-kit 的 Root 按主题铺一层不透明底色；它自己的样式最后生效，设成透明，
        // 底色由下面半透明的界面自己画。
        let _ = handle.update(cx, |_, window, cx| {
            gpui_kit::base::Root::update(window, cx, |root, _, cx| {
                root.style().background = Some(transparent_black().into());
                cx.notify();
            });
        });
        HANDLE.with(|slot| *slot.borrow_mut() = Some(handle));
    }
}

/// 关掉应用窗口。主窗口真正关闭前调用。
pub(crate) fn close(cx: &mut App) {
    WINDOW.store(null_mut(), Ordering::Release);
    if let Some(handle) = HANDLE.with(|slot| slot.borrow_mut().take()) {
        let _ = handle.update(cx, |_, window, _| window.remove_window());
    }
}

struct Launcher {
    desktop: WeakEntity<Desktop>,
    snapshot: Snapshot,
    /// 把隐藏的应用也列出来（半透明），右键可以取消隐藏。
    show_hidden: bool,
    _observe: Subscription,
}

impl Launcher {
    fn new(desktop: Entity<Desktop>, snapshot: Snapshot, cx: &mut Context<Self>) -> Self {
        // 观察回调在主界面更新结束、通知派发时才跑，这时读主界面是安全的。
        let observe = cx.observe(&desktop, |launcher: &mut Self, desktop, cx| {
            let snapshot = desktop.read(cx).launcher_snapshot();
            if snapshot != launcher.snapshot {
                launcher.snapshot = snapshot;
                cx.notify();
            }
        });
        Self {
            desktop: desktop.downgrade(),
            snapshot,
            show_hidden: false,
            _observe: observe,
        }
    }
}

/// 标题栏下面的升级进度：阶段和百分比、进度条、apt 正在做的事和已用时间。
fn upgrade_strip(upgrade: &Upgrade) -> Div {
    let bar = match upgrade.percent {
        Some(percent) => div()
            .h(px(6.))
            .w_full()
            .bg(rgb(SURFACE_SOFT))
            .rounded_full()
            .child(
                div()
                    .h(px(6.))
                    .w(relative(percent as f32 / 100.))
                    .bg(rgb(ACCENT))
                    .rounded_full(),
            )
            .into_any_element(),
        None => Progress::new("launcher-upgrade-loading")
            .loading(true)
            .accessibility_label("正在等待后台报告进度")
            .into_any_element(),
    };
    let detail = if upgrade.detail.is_empty() {
        format!("已用 {} 秒", upgrade.seconds)
    } else {
        format!("{} · 已用 {} 秒", upgrade.detail, upgrade.seconds)
    };
    div()
        .flex()
        .flex_col()
        .gap_1()
        .px_3()
        .pt_2()
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    super::components::truncated(
                        "launcher-upgrade-target",
                        format!("{} · 升级软件包 · {}", upgrade.environment, upgrade.stage),
                    )
                    .text_sm(),
                )
                .children(upgrade.percent.map(|percent| {
                    div()
                        .font_family(super::theme::MONO_FONT)
                        .text_sm()
                        .text_color(rgb(ACCENT))
                        .child(format!("{percent}%"))
                })),
        )
        .child(bar)
        .child(
            div()
                .text_xs()
                .text_color(rgb(MUTED))
                .truncate()
                .child(detail),
        )
}

fn title_bar(environment: Option<&str>, refresh: AnyElement, opacity: u32) -> Div {
    let title = match environment {
        Some(name) => format!("应用 · {name}"),
        None => "应用".into(),
    };
    div()
        .w_full()
        .h(px(42.))
        .flex()
        .flex_shrink_0()
        .items_center()
        .bg(translucent(SURFACE, opacity))
        .border_b_1()
        .border_color(rgb(RULE))
        .child(
            div()
                .id("launcher-drag-region")
                .flex()
                .items_center()
                .gap(px(10.))
                .px(px(14.))
                .h_full()
                .flex_1()
                .min_w_0()
                .window_control_area(WindowControlArea::Drag)
                .child(app_icon(20.))
                .child(
                    div()
                        .text_sm()
                        .font_weight(FontWeight::BOLD)
                        .truncate()
                        .child(title),
                ),
        )
        .child(
            div()
                .h_full()
                .flex()
                .flex_shrink_0()
                .items_center()
                .child(div().px_1().child(refresh))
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

/// 主题色加上设置里的不透明度。窗口用模糊背景，后面的内容模糊后透出来；
/// 文字仍是实色。
fn translucent(color: u32, opacity: u32) -> Rgba {
    Rgba {
        a: opacity as f32 / 100.,
        ..rgb(color)
    }
}

fn note(message: impl Into<SharedString>, color: u32) -> Div {
    div().text_sm().text_color(rgb(color)).child(message.into())
}

/// 没有图标或图标读不出来时的占位：圆角方块里写应用名的第一个字。
fn placeholder(name: &str) -> AnyElement {
    let initial: String = name
        .chars()
        .find(|character| !character.is_whitespace())
        .map(|character| character.to_uppercase().collect())
        .unwrap_or_default();
    div()
        .size(px(ICON))
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(RADIUS_CONTROL))
        .bg(rgb(SURFACE_SOFT))
        .border_1()
        .border_color(rgb(RULE))
        .text_xl()
        .text_color(rgb(MUTED))
        .child(initial)
        .into_any_element()
}

/// 第一次读取时网格里放的骨架格子数，大约两行。
const SKELETON_TILES: usize = 10;

/// 读取中的网格：和应用格子同样大小的骨架（图标方块加一条名字），一起明暗呼吸。
fn skeleton_grid() -> Div {
    let mut grid = div().flex().flex_wrap().gap_1();
    for _ in 0..SKELETON_TILES {
        grid = grid.child(
            div()
                .w(px(TILE))
                .flex()
                .flex_col()
                .items_center()
                .gap_2()
                .px_1()
                .pt_3()
                .pb_2()
                .child(Skeleton::new().size(px(ICON)).rounded(px(RADIUS_CONTROL)))
                .child(
                    div().h(px(32.)).w_full().flex().justify_center().child(
                        Skeleton::new()
                            .w(px(56.))
                            .h(px(10.))
                            .rounded(px(RADIUS_SMALL)),
                    ),
                ),
        );
    }
    grid
}

/// 一个格子：上面大图标，下面应用名（最多两行）。整格可点；右键可以隐藏（或取消
/// 隐藏）、放到桌面（决策 52）。
fn app_tile(
    tile_id: SharedString,
    focus: FocusHandle,
    app: &AppTile,
    snapshot: &Snapshot,
    disabled: bool,
    desktop: WeakEntity<Desktop>,
) -> AnyElement {
    let launching = snapshot.launching.as_deref();
    let placing = snapshot.placing.as_deref();
    let hidden = snapshot.hidden.contains(&app.id);
    let starting = launching == Some(app.id.as_str());
    let placed = placing == Some(app.id.as_str());
    let icon = match app.icon.clone() {
        Some(path) => {
            let name = app.name.clone();
            img(path)
                .size(px(ICON))
                .object_fit(ObjectFit::Contain)
                .with_fallback(move || placeholder(&name))
                .into_any_element()
        }
        None => placeholder(&app.name),
    };
    let label = if starting {
        "启动中…".to_owned()
    } else if placed {
        "放到桌面中…".to_owned()
    } else {
        app.name.clone()
    };
    let tip = app.name.clone();
    let tile = div()
        .id(tile_id)
        .role(Role::Button)
        .aria_label(app.name.clone())
        .track_focus(&focus)
        // 菜单锚点在焦点格子底边内侧。移交焦点后格子高度必须保持不变。
        .border_1()
        .border_color(rgba(0))
        .focus_visible(|style| style.bg(rgb(HOVER)).border_color(rgb(ACCENT)))
        .w(px(TILE))
        .flex_shrink_0()
        .flex()
        .flex_col()
        .items_center()
        .gap_2()
        .px_1()
        .pt_3()
        .pb_2()
        .rounded(px(RADIUS_CONTROL))
        .when((disabled && !starting) || hidden, |tile| tile.opacity(0.5))
        .child(icon)
        .child(
            div()
                .w_full()
                .h(px(32.))
                .text_xs()
                .text_center()
                .line_clamp(2)
                .text_color(rgb(if starting || placed { AMBER } else { INK }))
                .child(label),
        )
        .tooltip(move |window, cx| text_tip(tip.clone(), window, cx));
    let tile = if disabled {
        tile
    } else {
        let id = app.id.clone();
        let desktop = desktop.clone();
        let launch = move |cx: &mut App| {
            let _ = desktop.update(cx, |desktop, cx| desktop.environment_launch(id.clone(), cx));
        };
        let launch_key = launch.clone();
        tile.cursor_pointer()
            .hover(|style| style.bg(rgb(HOVER)))
            .on_click(move |_, _, cx| launch(cx))
            .on_key_down(move |event, _, cx| {
                if !event.is_held && matches!(event.keystroke.key.as_str(), "enter" | "space") {
                    cx.stop_propagation();
                    launch_key(cx);
                }
            })
    };
    // 放到桌面要请后台查启动命令：有启动或放到桌面在进行时不能点。
    let can_place = launching.is_none() && placing.is_none();
    let id = app.id.clone();
    tile.context_menu(move |menu, _, _| {
        let hide_id = id.clone();
        let hide_desktop = desktop.clone();
        let place_id = id.clone();
        let place_desktop = desktop.clone();
        menu.item(
            PopupMenuItem::new(if hidden { "取消隐藏" } else { "隐藏" }).on_click(
                move |_, _, cx| {
                    let _ = hide_desktop.update(cx, |desktop, cx| {
                        desktop.toggle_app_hidden(hide_id.clone(), cx)
                    });
                },
            ),
        )
        .item(
            PopupMenuItem::new("放到桌面")
                .disabled(!can_place)
                .on_click(move |_, _, cx| {
                    let _ = place_desktop.update(cx, |desktop, cx| {
                        desktop.environment_app_to_desktop(place_id.clone(), cx)
                    });
                }),
        )
    })
    .into_any_element()
}

impl Render for Launcher {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let snapshot = &self.snapshot;
        let environment = snapshot.environment.as_deref();
        let launching = snapshot.launching.as_deref();
        let placing = snapshot.placing.as_deref();
        let disabled =
            !snapshot.graphics || snapshot.busy || launching.is_some() || placing.is_some();
        let hidden_count = snapshot
            .apps
            .iter()
            .flatten()
            .filter(|app| snapshot.hidden.contains(&app.id))
            .count();
        let weak = self.desktop.clone();

        // 读取中把刷新按钮换成转圈的加载图标，占同样的位置，标题栏不跳动。
        let refresh = if snapshot.loading {
            div()
                .size(px(28.))
                .flex()
                .items_center()
                .justify_center()
                .child(Spinner::new().small().color(rgb(MUTED).into()))
                .into_any_element()
        } else {
            let weak = weak.clone();
            Button::new("launcher-refresh")
                .icon(design_icon("refresh", 15., MUTED))
                .accessibility_label("重新读取")
                .tooltip("重新读取")
                .ghost()
                .compact()
                .disabled(snapshot.busy || environment.is_none())
                .on_click(move |_, _, cx| {
                    let _ = weak.update(cx, |desktop, cx| desktop.refresh_environment_apps(cx));
                })
                .into_any_element()
        };

        // 升级按钮在刷新左边。升级中换成转圈的加载图标，进度在标题栏下面。
        let upgrade = if snapshot.upgrade.is_some() {
            div()
                .size(px(28.))
                .flex()
                .items_center()
                .justify_center()
                .child(Spinner::new().small().color(rgb(MUTED).into()))
                .into_any_element()
        } else {
            let weak = weak.clone();
            Button::new("launcher-upgrade")
                .icon(design_icon("upgrade", 15., MUTED))
                .accessibility_label("升级软件包")
                .tooltip("升级软件包（apt update && apt upgrade -y）")
                .ghost()
                .compact()
                .disabled(
                    snapshot.busy
                        || environment.is_none()
                        || launching.is_some()
                        || placing.is_some(),
                )
                .on_click(move |_, _, cx| {
                    let _ = weak.update(cx, |desktop, cx| desktop.environment_upgrade(cx));
                })
                .into_any_element()
        };
        let refresh = div()
            .flex()
            .items_center()
            .gap_1()
            .child(upgrade)
            .child(refresh)
            .into_any_element();

        let scroll = window
            .use_keyed_state("launcher-grid-scroll", cx, |_, _| ScrollHandle::new())
            .read(cx)
            .clone();
        let body = if let Some(error) = snapshot.error.as_ref() {
            note(format!("读取失败：{error}"), AMBER)
        } else if let Some(apps) = snapshot.apps.as_ref() {
            let shown = apps
                .iter()
                .filter(|app| self.show_hidden || !snapshot.hidden.contains(&app.id));
            if apps.is_empty() {
                note("没有图形应用", MUTED)
            } else if !self.show_hidden && hidden_count == apps.len() {
                note("应用都已隐藏", MUTED)
            } else {
                let mut grid = div().flex().flex_wrap().content_start().gap_1();
                for (position, app) in shown.enumerate() {
                    let tile_id = SharedString::from(format!(
                        "launcher-app:{}:{}",
                        environment.unwrap_or_default(),
                        app.id
                    ));
                    let focus = super::components::scroll_item_focus(
                        tile_id.clone(),
                        position,
                        &scroll,
                        window,
                        cx,
                    );
                    grid = grid.child(app_tile(
                        tile_id,
                        focus,
                        app,
                        snapshot,
                        disabled,
                        weak.clone(),
                    ));
                }
                grid
            }
        } else if snapshot.loading {
            skeleton_grid()
        } else if environment.is_none() {
            note("先在主窗口选一个环境", MUTED)
        } else {
            note("点右上角读取", MUTED)
        };

        // 失联时保留联网方式未确认的提醒，避免被之前的启动结果遮住。
        let status = match snapshot.result.as_ref() {
            Some(Ok(message)) => Some(note(message.clone(), TEAL)),
            Some(Err(message)) => Some(note(message.clone(), RUST)),
            None if !snapshot.graphics => Some(note("WSLg 不可用", AMBER)),
            None if snapshot.disconnected => None,
            None => snapshot.traffic.map(|message| note(message, AMBER)),
        };

        div()
            .size_full()
            .flex()
            .flex_col()
            .font_family(UI_FONT)
            .text_sm()
            .text_color(rgb(INK))
            .bg(translucent(PAPER, snapshot.opacity))
            .child(title_bar(environment, refresh, snapshot.opacity))
            .children(snapshot.upgrade.as_ref().map(upgrade_strip))
            .when(snapshot.disconnected, |body| {
                let weak = weak.clone();
                body.child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .px_3()
                        .pt_2()
                        .child(note(super::actions::UNKNOWN_TRAFFIC, AMBER))
                        .child(
                            Button::new("launcher-reconnect")
                                .label("重新连接")
                                .small()
                                .disabled(snapshot.busy)
                                .when(snapshot.busy, |button| {
                                    button.tooltip("请等待当前操作完成，或先退出环境编辑。")
                                })
                                .on_click(move |_, _, cx| {
                                    let _ = weak
                                        .update(cx, |desktop, cx| desktop.refresh_or_reconnect(cx));
                                }),
                        ),
                )
            })
            .children(status.map(|status| div().px_3().pt_2().child(status)))
            // 有隐藏的应用时，给一个开关把它们列出来，右键可以取消隐藏。
            .when(hidden_count > 0, |window| {
                let label = if self.show_hidden {
                    "收起已隐藏的应用".to_owned()
                } else {
                    format!("显示已隐藏的 {hidden_count} 个应用")
                };
                window.child(
                    div().px_3().pt_2().child(
                        Button::new("launcher-show-hidden")
                            .label(label)
                            .ghost()
                            .xsmall()
                            .on_click(cx.listener(|launcher, _, _, cx| {
                                launcher.show_hidden = !launcher.show_hidden;
                                cx.notify();
                            })),
                    ),
                )
            })
            .child(
                body.id("launcher-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .track_scroll(&scroll)
                    .p_2(),
            )
    }
}
