//! `main.rs` 只做平台入口分发；此模块承载 Windows 专属 GPUI 实现，因此不合并。
use gpui_kit::component::TitleBar;
use gpui_kit::{prelude::*, *};

mod actions;
mod alerts;
mod autostart;
mod backend;
mod bootstrap;
mod chrome;
mod components;
mod diagnostics;
mod distributions;
mod drafts;
mod environment_facts;
mod environment_refresh;
mod hyperv;
mod instance;
mod integrity;
mod island;
mod launcher;
mod model;
mod onboarding;
mod opacity;
mod overview;
mod policy;
mod recovery;
mod shortcut;
mod state;
mod theme;
mod timezones;
mod tray;
mod update;
mod views;

use state::Desktop;
use theme::TITLE;

const WINDOW_WIDTH: f32 = 980.;
const WINDOW_HEIGHT: f32 = 700.;

pub fn run() {
    // 先于单实例锁检查：Low 级别下托盘注册不了，关窗会把窗口藏进不存在的托盘、无法找回，
    // 所以直接提示并退出，也不占用单实例锁。
    if integrity::below_medium() {
        integrity::warn();
        return;
    }
    let to_tray = autostart::started_to_tray();
    if !std::env::args_os().any(|v| v == "--attach-wsl") {
        let resolve = || -> Result<bool, String> {
            let base = wsl_proxyctl::paths::data_dir()?;
            let dir = wsl_proxyctl::paths::program_dir()?;
            let exe = wsl_proxyctl::installer::components::desktop(&base)?;
            if exe.parent() == Some(&dir) {
                return Ok(false);
            }
            if base != dir {
                return Err("该版本已经停用，请从安装目录启动。".into());
            }
            let mut cmd = std::process::Command::new(exe);
            if to_tray {
                cmd.arg("--tray");
            }
            cmd.current_dir(&base).spawn().map_err(|e| e.to_string())?;
            Ok(true)
        };
        match resolve() {
            Ok(true) => return,
            Ok(false) => {}
            Err(error) => {
                integrity::alert("桌面组件加载失败", &error);
                return;
            }
        }
    }
    let Some(_instance) = instance::acquire(to_tray) else {
        return;
    };
    backend::init_connection();
    if !backend::attached() {
        autostart::refresh();
    }
    gpui_kit::application()
        .with_assets(gpui_kit::assets::Assets)
        .run(move |cx: &mut App| {
            gpui_kit::init(cx);
            gpui_kit::component::set_locale("zh-CN");
            theme::apply(theme::load_mode(), cx);
            let bounds = Bounds::centered(None, size(px(WINDOW_WIDTH), px(WINDOW_HEIGHT)), cx);
            let mut options = TitleBar::window_options();
            options.window_bounds = Some(WindowBounds::Windowed(bounds));
            options.is_resizable = false;
            options.window_min_size = Some(size(px(WINDOW_WIDTH), px(WINDOW_HEIGHT)));
            // 开机自启时先不显示主窗口，托盘图标出来后就一直藏着（决策 49）。
            // 这样打开的窗口 gpui 还没摆上面的位置和大小，第一次显示要交给界面线程
            // 用 gpui 激活（`tray::show_main_window`）。
            options.show = !to_tray;
            let opened = gpui_kit::open_window(options, cx, |window, cx| {
                window.set_window_title(if backend::attached() {
                    "WSL Proxy · Hyper-V 环境"
                } else {
                    TITLE
                });
                // 托盘靠这个句柄找主窗口（显示、藏起、退出时关闭）；按枚举找会把
                // 同进程的状态岛、应用窗口错认成主窗口。
                tray::set_main_window(island::hwnd_of(window), !to_tray);
                window.on_window_should_close(cx, |_window, cx| {
                    let closing = if tray::consume_exit_request() {
                        true
                    } else if tray::ready() {
                        tray::hide_main_window();
                        false
                    } else {
                        // 托盘图标没显示：藏起来就找不回窗口，所以照常关闭。
                        // 后台留着，再次打开 EXE 会重新连上。
                        true
                    };
                    // 岛和应用窗口也是 gpui 窗口：它们还开着，主窗口关了进程也不会退出。
                    if closing {
                        island::close(cx);
                        launcher::close(cx);
                    }
                    closing
                });
                cx.new(|cx| Desktop::new(window, cx))
            });
            if let Err(error) = opened {
                // 这是 GUI 程序，没有控制台可看。不退出的话，进程没有窗口、没有托盘，
                // 却一直占着单实例锁，之后再打开 EXE 也毫无反应。
                integrity::alert(
                    "WSL Proxy 无法打开窗口",
                    &format!(
                        "无法打开 WSL 代理控制台的窗口，点击“确定”后退出。\n\n原因：{error}\n\n后台如果已在运行会保留，接管不受影响。"
                    ),
                );
                cx.quit();
                return;
            }
            tray::start();
            if !backend::attached() && island::enabled_preference() {
                island::open(cx);
            }
            if to_tray {
                // 托盘图标 5 秒内没出来，藏着的窗口就找不回了：这时照常显示主窗口。
                cx.spawn(async move |cx| {
                    for _ in 0..50 {
                        if tray::ready() {
                            return;
                        }
                        cx.background_executor()
                            .timer(std::time::Duration::from_millis(100))
                            .await;
                    }
                    tray::show_main_window();
                })
                .detach();
            } else {
                cx.activate(true);
            }
        });
}
