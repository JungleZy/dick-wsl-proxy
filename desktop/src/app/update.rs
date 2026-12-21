//! 检查更新与一键升级（决策 31）。
//!
//! 查 GitHub 上的新版本、下载并核对安装包，都在桌面这个普通权限的进程里做，不经后台。
//! 替换程序文件交给发布包里的原生 wsl-proxy-installer.exe。桌面先拉起一个独立的
//! Rust 进程再退出，那个进程等桌面退出后解压并运行安装事务，再重新打开桌面。
use std::fs;
use std::net::SocketAddrV4;
use std::os::windows::fs::OpenOptionsExt as _;
use std::os::windows::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

use gpui_kit::component::{
    Disableable as _, WindowExt as _,
    button::{Button, ButtonVariants as _},
};
use gpui_kit::{prelude::*, *};
use serde_json::Value;
use windows_sys::Win32::Foundation::ERROR_ACCESS_DENIED;
use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ};
use windows_sys::Win32::System::Threading::{CREATE_BREAKAWAY_FROM_JOB, CREATE_NO_WINDOW};
use winreg::RegKey;
use winreg::enums::HKEY_CURRENT_USER;
use wsl_proxyctl::update::{self, Downloaded, RELEASES_PAGE, Release, UpdateError, Version};

use super::components::{AlertTone, alert, badge, design_icon};
use super::state::{Desktop, Reminder};
use super::theme::{
    ACCENT, AMBER, INK, MONO_FONT, MUTED, RUST, SUCCESS_BG, SURFACE, SURFACE_SOFT, TEAL,
    WARNING_BG, app_rgb as rgb,
};
use super::views::MessageDialog;

/// 和主题设置同一个注册表键（见 `theme.rs`）。
const PREFERENCES_KEY: &str = "Software\\WSLProxyLab";
/// 「自动检查更新」：DWORD，0 表示关闭；没有这一项时开启。
const AUTO_CHECK_VALUE: &str = "UpdateCheck";
const AUTO_INSTALL_VALUE: &str = "UpdateInstall";
const TRAY_DELAY: Duration = Duration::from_secs(60);
/// 打开窗口后等这么久再自动检查，先让后台连接、读配置跑完。
const FIRST_CHECK_DELAY: Duration = Duration::from_secs(15);
/// 配置一直没读到时，最多等这么久，之后检查会因没有代理而失败闭合。
const PROFILE_WAIT: Duration = Duration::from_secs(60);
const CHECK_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);
const OUTCOME_POLL_INTERVAL: Duration = Duration::from_secs(5);
/// 下载进度至少隔这么多字节才报一次，免得每 64 KB 刷新一次界面。
const PROGRESS_STEP: u64 = 512 * 1024;
const RESULT_NAME: &str = "result.json";
/// 结果框里最多显示安装器输出的最后几行。
const OUTPUT_LINES: usize = 12;

pub(crate) struct Updater {
    pub(crate) auto: bool,
    pub(crate) auto_install: bool,
    build: Option<String>,
    tray: TrayInstall,
    pub(crate) checking: bool,
    pub(crate) checked_at: Option<Instant>,
    /// 最近一次检查找到的新版本；之后检查失败时保留，检查到已是最新时清掉。
    pub(crate) release: Option<Release>,
    pub(crate) error: Option<String>,
    /// 下载进度：已写字节、总字节。
    pub(crate) downloading: Option<(u64, u64)>,
    /// 按下升级时和下载完成后，都要在工作线程核对当前目录。
    verifying: bool,
    confirm: Option<PathBuf>,
    /// 上一次升级的结果，窗口打开后显示一次。
    outcome: Option<Outcome>,
    /// 上次看结果文件的时刻。升级期间用户自己打开了程序时，安装器会拒绝，助手写下结果后
    /// 只能唤醒这个已经打开的窗口，所以运行中也隔一会儿看一次，不只在启动时读。
    outcome_polled: Instant,
    started: Instant,
    last_auto: Option<Instant>,
    /// 已经提醒过的新版本：同一个版本只自动提醒一次。
    notified: Option<Version>,
    sender: Sender<Event>,
    events: Receiver<Event>,
}

#[derive(Default)]
struct TrayInstall {
    since: Option<Instant>,
    attempted: Option<Version>,
    background: bool,
    interrupted: bool,
}
impl TrayInstall {
    fn observe(&mut self, eligible: bool, now: Instant) {
        if eligible {
            self.since.get_or_insert(now);
        } else {
            self.since = None;
            self.interrupted |= self.background;
        }
    }
    fn ready(&self, now: Instant) -> bool {
        self.since
            .is_some_and(|at| now.saturating_duration_since(at) >= TRAY_DELAY)
    }
    fn begin(&mut self, version: Version, now: Instant) -> bool {
        if !self.ready(now) || self.attempted == Some(version) || self.background {
            return false;
        }
        self.attempted = Some(version);
        self.background = true;
        self.interrupted = false;
        true
    }
}

enum Event {
    Checked {
        manual: bool,
        result: Result<Option<Release>, UpdateError>,
    },
    TargetChecked(Result<CheckedTarget, String>),
    Progress(u64, u64),
    Downloaded(PathBuf, Result<Downloaded, UpdateError>),
}

#[derive(Debug)]
enum CheckedTarget {
    Confirm(PathBuf),
    Install(PreparedUpgrade),
}

#[derive(Debug)]
struct PreparedUpgrade {
    from: String,
    installer: PathBuf,
    directory: PathBuf,
    downloaded: Downloaded,
    // 仅从下载后的复核到启动助手期间占用文件，不在用户确认期间加锁。
    _pins: [fs::File; 2],
}

impl Updater {
    pub(crate) fn new() -> Self {
        if super::backend::separate_updates() {
            return Self::initialize(false, None);
        }
        let mut updater = Self::initialize(load_auto(), take_outcome());
        updater.auto_install = RegKey::predef(HKEY_CURRENT_USER)
            .open_subkey(PREFERENCES_KEY)
            .and_then(|k| k.get_value::<u32, _>(AUTO_INSTALL_VALUE))
            .is_ok_and(|v| v == 1);
        updater.build = wsl_proxyctl::paths::program_dir()
            .ok()
            .and_then(|dir| update::file_sha256(&dir.join("release.json")).ok())
            .map(|digest| digest[..12].to_owned());
        updater
    }

    fn initialize(auto: bool, outcome: Option<Outcome>) -> Self {
        let (sender, events) = mpsc::channel();
        Self {
            auto,
            auto_install: false,
            build: None,
            tray: TrayInstall {
                attempted: outcome.as_ref().and_then(|o| Version::parse(&o.version)),
                ..Default::default()
            },
            checking: false,
            checked_at: None,
            release: None,
            error: None,
            downloading: None,
            verifying: false,
            confirm: None,
            outcome,
            outcome_polled: Instant::now(),
            started: Instant::now(),
            last_auto: None,
            notified: None,
            sender,
            events,
        }
    }

    pub(super) fn busy(&self) -> bool {
        self.checking || self.verifying || self.downloading.is_some() || self.confirm.is_some()
    }

    fn verify_target(&mut self, directory: PathBuf, downloaded: Option<Downloaded>) {
        self.verifying = true;
        self.error = None;
        let sender = self.sender.clone();
        let expected = self.release.as_ref().map(|release| release.version);
        let automatic = self.tray.background;
        std::thread::spawn(move || {
            let result = check_target(directory, downloaded).and_then(|target| {
                if let Some(version) = expected {
                    let dir = match &target {
                        CheckedTarget::Confirm(dir) => dir,
                        CheckedTarget::Install(install) => {
                            wsl_proxyctl::installer::check_upgrade_archive(
                                &install.downloaded.path,
                                &version.to_string(),
                                automatic,
                            )?;
                            &install.directory
                        }
                    };
                    wsl_proxyctl::installer::components::check_full_version(
                        dir,
                        &version.to_string(),
                    )?;
                    if automatic
                        && wsl_proxyctl::installer::components::failed_release(
                            dir,
                            &version.to_string(),
                        )
                    {
                        return Err("此版本曾自动回滚，已停止自动重试。可手动升级。".into());
                    }
                    wsl_proxyctl::installer::check_environments(dir)?;
                }
                Ok(target)
            });
            let _ = sender.send(Event::TargetChecked(result));
        });
    }
}

/// 上一次升级时安装器助手写下的结果。
#[derive(Debug, PartialEq)]
pub(crate) struct Outcome {
    ok: bool,
    /// `installed`、`refused`（安装器拒绝）、`interrupted`（需要执行 `recover`）
    /// 或 `failed`（助手报告失败，包括升级后重新打开窗口失败）。
    stage: String,
    version: String,
    from: String,
    install_dir: String,
    package: String,
    output: String,
}

impl Outcome {
    fn parse(text: &str) -> Option<Self> {
        let value: Value = serde_json::from_str(text.trim_start_matches('\u{feff}')).ok()?;
        let field = |key: &str| value[key].as_str().unwrap_or_default().to_owned();
        (value["schema_version"] == 1).then(|| Self {
            ok: value["ok"] == true,
            stage: field("stage"),
            version: field("version"),
            from: field("from"),
            install_dir: field("install_dir"),
            package: field("package"),
            output: field("output"),
        })
    }
}

impl Desktop {
    /// 每次界面刷新调用：收后台线程发回的结果，到点自动检查，弹出待弹的确认框和结果框。
    pub(crate) fn update_tick(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if super::backend::separate_updates() {
            return;
        }
        let now = Instant::now();
        let eligible = self.updater.auto
            && self.updater.auto_install
            && self.updater.release.is_some()
            && super::tray::hidden_in_tray()
            && !super::launcher::is_open()
            && !self.exit_confirm_pending
            && !self.loading_dialog_open
            && !window.has_active_dialog(cx)
            && self.updater.outcome.is_none()
            && self.upgrade_blocker(cx).is_none();
        self.updater.tray.observe(eligible, now);
        let mut changed = false;
        while let Ok(event) = self.updater.events.try_recv() {
            self.accept_update_event(event, cx);
            if !self.updater.busy() {
                self.updater.tray.background = false;
            }
            changed = true;
        }
        if self.auto_check_due() {
            self.check_update(false, cx);
        }
        if self.updater.outcome.is_none()
            && !self.exiting
            && self.updater.outcome_polled.elapsed() >= OUTCOME_POLL_INTERVAL
        {
            self.updater.outcome_polled = Instant::now();
            self.updater.outcome = take_outcome();
        }
        if changed {
            cx.notify();
        }
        // 不和加载框、确认框或别的对话框叠在一起。
        if self.loading_dialog_open || self.confirmation.is_some() || window.has_active_dialog(cx) {
            return;
        }
        if let Some(install_dir) = self.updater.confirm.take() {
            self.open_upgrade_dialog(install_dir, window, cx);
        } else if let Some(outcome) = self.updater.outcome.take() {
            self.show_outcome(outcome, window, cx);
        } else if !self.exiting
            && !self.updater.busy()
            && let Some(version) = self.updater.release.as_ref().map(|r| r.version)
            && self.updater.tray.begin(version, now)
        {
            match wsl_proxyctl::paths::data_dir() {
                Ok(dir) => self.updater.verify_target(dir, None),
                Err(e) => {
                    self.updater.tray.background = false;
                    self.updater.error = Some(e);
                }
            }
            cx.notify();
        }
    }

    fn auto_check_due(&self) -> bool {
        let updater = &self.updater;
        if !updater.auto || updater.busy() || self.exiting {
            return false;
        }
        match updater.last_auto {
            Some(at) => at.elapsed() >= CHECK_INTERVAL,
            None => {
                let waited = updater.started.elapsed();
                waited >= FIRST_CHECK_DELAY && (!self.profile.is_null() || waited >= PROFILE_WAIT)
            }
        }
    }

    /// 查 GitHub 上有没有更新的版本。`manual` 是用户点的「检查更新」：已是最新时也提示一声。
    pub(crate) fn check_update(&mut self, manual: bool, cx: &mut Context<Self>) {
        if super::backend::separate_updates() {
            self.fail("桌面与 WSL 后台分开安装，请分别管理更新。", cx);
            return;
        }
        if self.updater.busy() {
            return;
        }
        if !manual {
            self.updater.last_auto = Some(Instant::now());
        }
        self.updater.checking = true;
        let routes = update::routes(self.saved_first_hop());
        let sender = self.updater.sender.clone();
        std::thread::spawn(move || {
            let result = update::check(&routes, Version::current());
            let _ = sender.send(Event::Checked { manual, result });
        });
        cx.notify();
    }

    /// 已保存的宿主 SOCKS5。输入框里没保存的值不用。
    fn saved_first_hop(&self) -> Option<SocketAddrV4> {
        self.profile["first_hop"].as_str()?.parse().ok()
    }

    pub(crate) fn set_auto_update(&mut self, enabled: bool, cx: &mut Context<Self>) {
        if super::backend::separate_updates() {
            self.fail("桌面与 WSL 后台分开安装，请分别管理更新。", cx);
            return;
        }
        match persist_auto(AUTO_CHECK_VALUE, enabled) {
            Ok(()) => {
                self.updater.auto = enabled;
                // 这次运行还没自动查过：从打开开关起 15 秒后查；查过的仍按上次的时间隔一天。
                if enabled && self.updater.last_auto.is_none() {
                    self.updater.started = Instant::now();
                }
            }
            Err(error) => self.fail(format!("没能保存「自动检查更新」：{error}"), cx),
        }
        cx.notify();
    }

    pub(crate) fn set_auto_install(&mut self, enabled: bool, cx: &mut Context<Self>) {
        match persist_auto(AUTO_INSTALL_VALUE, enabled) {
            Ok(()) => {
                self.updater.auto_install = enabled;
                self.updater.tray.attempted = None;
            }
            Err(error) => self.fail(format!("无法保存自动安装设置。{error}"), cx),
        }
        cx.notify();
    }

    fn accept_update_event(&mut self, event: Event, cx: &mut Context<Self>) {
        match event {
            Event::Checked { manual, result } => {
                self.updater.checking = false;
                self.updater.checked_at = Some(Instant::now());
                match result {
                    Ok(Some(release)) => {
                        if self.updater.notified != Some(release.version) {
                            self.updater.notified = Some(release.version);
                            if !manual {
                                self.reminder = Some(Reminder {
                                    message: format!(
                                        "发现新版本 v{}，可以在「设置 › 关于」升级。",
                                        release.version
                                    ),
                                    warning: false,
                                });
                            }
                        }
                        self.updater.error = None;
                        self.updater.release = Some(release);
                    }
                    Ok(None) => {
                        self.updater.error = None;
                        self.updater.release = None;
                        if manual {
                            self.reminder = Some(Reminder {
                                message: format!("已是最新版本（v{}）。", Version::current()),
                                warning: false,
                            });
                        }
                    }
                    Err(error) => self.updater.error = Some(describe(&error)),
                }
            }
            Event::TargetChecked(result) => {
                self.updater.verifying = false;
                // Recheck before starting a download and again before exiting.
                // Do not promote a cancelled background task to a manual one.
                if self.updater.tray.background
                    && (self.updater.tray.interrupted
                        || !super::tray::hidden_in_tray()
                        || !self.updater.auto
                        || !self.updater.auto_install
                        || self.upgrade_blocker(cx).is_some())
                {
                    self.updater.tray.attempted = None;
                    self.updater.tray.since = None;
                    return;
                }
                match result {
                    Ok(CheckedTarget::Install(upgrade)) => self.hand_off(upgrade, cx),
                    Ok(CheckedTarget::Confirm(dir)) if self.updater.tray.background => {
                        if let Some(release) = self.updater.release.clone() {
                            self.start_download(dir, &release, cx);
                        }
                    }
                    Ok(CheckedTarget::Confirm(dir)) => self.updater.confirm = Some(dir),
                    Err(reason) => {
                        let message = format!("当前程序目录未通过升级检查。{reason}");
                        self.updater.error = Some(message.clone());
                        self.fail(message, cx);
                    }
                }
            }
            Event::Progress(done, total) => self.updater.downloading = Some((done, total)),
            Event::Downloaded(directory, result) => {
                self.updater.downloading = None;
                if self.updater.tray.background && self.updater.tray.interrupted {
                    self.updater.tray.attempted = None;
                    self.updater.tray.since = None;
                    return;
                }
                match result {
                    Ok(downloaded) => self.updater.verify_target(directory, Some(downloaded)),
                    Err(error) => {
                        let message = describe(&error);
                        self.updater.error = Some(message.clone());
                        let reason = format!("下载安装包失败，没有安装：{message}");
                        self.system_alert(&super::alerts::upgrade_failed(&reason));
                        self.fail(reason, cx);
                    }
                }
            }
        }
    }

    /// 目录修复后可直接重试，不沿用启动时或上次点击的判断。
    pub(crate) fn prompt_upgrade(&mut self, cx: &mut Context<Self>) {
        if self.updater.release.is_none() || self.updater.busy() {
            return;
        }
        if let Some(reason) = self.upgrade_blocker(cx) {
            self.fail(reason, cx);
            return;
        }
        match wsl_proxyctl::paths::data_dir() {
            Ok(directory) => self.updater.verify_target(directory, None),
            Err(reason) => self.fail(format!("找不到当前程序目录。{reason}"), cx),
        }
        cx.notify();
    }

    /// 退出前保护尚未保存的输入。后端也会独立核对所有环境是否空闲。
    fn upgrade_blocker(&self, cx: &App) -> Option<String> {
        if super::backend::transitioning() {
            return Some("原 WSL 后台仍在运行，完成交接后才能升级。".into());
        }
        if self.vm.editing() || self.environment_editor.is_some() {
            return Some("请先结束环境编辑，再升级程序。".into());
        }
        if !self.vm.upgrade_ready() {
            return Some("请先停止 Hyper-V 接管并确认隔离，再升级程序。".into());
        }
        upgrade_blocker(
            self.status_valid,
            &self.sessions,
            self.management_locked() || self.target_ops.active() || self.exiting,
        )
        .map(str::to_owned)
        .or_else(|| {
            self.drafts_before_leaving(cx)
                .pages()
                .map(|pages| format!("{pages}有未保存的修改。请先保存或放弃修改，再升级。"))
        })
    }

    fn open_upgrade_dialog(
        &mut self,
        install_dir: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(reason) = self.upgrade_blocker(cx) {
            self.fail(reason, cx);
            return;
        }
        let Some(release) = self.updater.release.clone() else {
            return;
        };
        let route = match self.saved_first_hop() {
            Some(proxy) => format!("只经宿主 SOCKS5（{proxy}）访问 GitHub，代理不可用则停止"),
            None => "没有配置宿主 SOCKS5，检查会停止".to_owned(),
        };
        let message = format!(
            "将在原目录 {dir} 升级，保留配置库 desktop.sqlite、开机自启和恢复记录。\n\n下载 {name}（{size}，{route}）并核对 SHA-256 后，程序会关闭空闲后台和窗口，升级完成后自动重新打开。通常需要一两分钟，请不要手动启动程序或开始接管。\n\n安装包没有代码签名。SHA-256 可以检查文件是否与发布页一致，无法证明发布者身份。",
            name = release.package.name,
            size = megabytes(release.package.size),
            dir = install_dir.display(),
        );
        let title = format!("升级到 v{}", release.version);
        let view = cx.entity().clone();
        let spec = MessageDialog::confirm("upgrade", title, "下载并升级", move |_, cx| {
            let install_dir = install_dir.clone();
            view.update(cx, |this, cx| {
                this.start_download(install_dir, &release, cx)
            });
        });
        window.open_dialog(cx, move |dialog, _, cx| {
            spec.render(dialog, div().text_sm().child(message.clone()), cx)
        });
    }

    fn start_download(&mut self, install_dir: PathBuf, release: &Release, cx: &mut Context<Self>) {
        if self.updater.busy() || self.updater.release.as_ref() != Some(release) {
            self.fail("更新信息已变化，请重新确认要升级的版本。", cx);
            return;
        }
        if let Some(reason) = self.upgrade_blocker(cx) {
            self.fail(reason, cx);
            return;
        }
        let release = release.clone();
        let staging = match updates_dir() {
            Ok(updates) => updates.join(release.version.to_string()),
            Err(error) => {
                self.fail(format!("找不到存放安装包的目录：{error}"), cx);
                return;
            }
        };
        self.updater.error = None;
        self.updater.downloading = Some((0, release.package.size));
        let routes = update::routes(self.saved_first_hop());
        let sender = self.updater.sender.clone();
        std::thread::spawn(move || {
            let mut reported = 0;
            let result = update::download(&release, &routes, &staging, &mut |done, total| {
                if done == total || done < reported || done - reported >= PROGRESS_STEP {
                    reported = done;
                    let _ = sender.send(Event::Progress(done, total));
                }
            });
            let _ = sender.send(Event::Downloaded(install_dir, result));
        });
        cx.notify();
    }

    /// 下载并核对完成：再确认一次能升级，拉起安装器助手，然后退出程序。
    fn hand_off(&mut self, upgrade: PreparedUpgrade, cx: &mut Context<Self>) {
        let Some(release) = self.updater.release.clone() else {
            return;
        };
        let kept = format!(
            "安装包已下载并核对（{}），下次点升级不会重新下载。",
            upgrade.downloaded.path.display()
        );
        if let Some(reason) = self.upgrade_blocker(cx) {
            self.fail(format!("{reason}{kept}"), cx);
            return;
        }
        match spawn_installer_helper(upgrade, release.version, self.updater.tray.background) {
            Ok(()) => {
                self.exiting = true;
                self.notice = format!(
                    "正在升级到 v{}：程序即将关闭，装好后会自动重新打开。",
                    release.version
                );
                self.error = false;
                if !super::tray::quit_application() {
                    cx.quit();
                }
            }
            Err(error) => self.fail(format!("没能启动安装器：{error}。{kept}"), cx),
        }
    }

    fn show_outcome(&mut self, outcome: Outcome, window: &mut Window, cx: &mut Context<Self>) {
        let current = Version::current().to_string();
        if outcome.ok && outcome.version == current {
            self.reminder = Some(Reminder {
                message: format!("已从 v{} 升级到 v{current}。", outcome.from),
                warning: false,
            });
            // 只清理本版本的下载文件和升级助手，保留其他版本的恢复包。
            wsl_proxyctl::installer::clean_upgrade_cache();
            cx.notify();
            return;
        }
        let (title, description) = outcome_text(&outcome, &current);
        // 升级没成功：窗口可能还藏着，另发一条系统通知（决策 45）。
        self.system_alert(&super::alerts::upgrade_failed(&format!(
            "{title}。打开 WSL Proxy 查看原因和处理办法。"
        )));
        let spec = MessageDialog::notice("upgrade-outcome", title, "知道了", |_, _| {});
        window.open_dialog(cx, move |dialog, _, cx| {
            spec.render(
                dialog,
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .text_sm()
                    .children(description.iter().map(|(text, mono)| {
                        let line = div().child(text.clone());
                        if *mono {
                            line.font_family(MONO_FONT).text_color(rgb(MUTED))
                        } else {
                            line
                        }
                    })),
                cx,
            )
        });
    }

    /// 设置页「关于」里「更新」一组的内容。
    pub(crate) fn update_panel(&self, cx: &Context<Self>) -> Div {
        let updater = &self.updater;
        let current = Version::current();
        let (label, color, background) = if updater.checking {
            ("检查中", MUTED, SURFACE_SOFT)
        } else if updater.verifying {
            ("正在核对程序文件", AMBER, WARNING_BG)
        } else if updater.downloading.is_some() {
            ("下载中", AMBER, WARNING_BG)
        } else if updater.release.is_some() {
            ("有新版本", AMBER, WARNING_BG)
        } else if updater.error.is_some() {
            ("检查失败", RUST, SURFACE_SOFT)
        } else if updater.checked_at.is_some() {
            ("已是最新", TEAL, SUCCESS_BG)
        } else {
            ("尚未检查", MUTED, SURFACE_SOFT)
        };
        let checked = updater
            .checked_at
            .map(|at| super::views::elapsed_label(at, "检查"));
        let upgrade_label: SharedString = updater
            .release
            .as_ref()
            .map_or_else(
                || "升级".into(),
                |release| format!("升级到 v{}", release.version),
            )
            .into();
        let blocker = updater
            .release
            .as_ref()
            .and_then(|_| self.upgrade_blocker(cx));
        let upgrade_disabled = updater.release.is_none() || updater.busy() || blocker.is_some();
        let page = updater
            .release
            .as_ref()
            .map_or_else(|| RELEASES_PAGE.to_owned(), |release| release.page.clone());
        let buttons = div()
            .flex()
            .items_center()
            .gap_2()
            .child(
                Button::new("settings-update-check")
                    .label("检查更新")
                    .icon(design_icon("refresh", 15., MUTED))
                    .disabled(updater.busy())
                    .on_click(cx.listener(|this, _, _, cx| this.check_update(true, cx))),
            )
            .child(
                Button::new("settings-update-page")
                    .label("发布页")
                    .on_click(move |_, _, cx: &mut App| cx.open_url(&page)),
            )
            .child(
                Button::new("settings-update-upgrade")
                    .label(upgrade_label)
                    .primary()
                    .icon(design_icon("play", 15., SURFACE))
                    .disabled(upgrade_disabled)
                    .on_click(cx.listener(|this, _, _, cx| this.prompt_upgrade(cx))),
            );
        let mut facts = vec![format!("当前版本 v{current}")];
        if updater.auto && updater.auto_install {
            facts.push("自动升级后确认桌面和后台运行正常，失败时恢复原版本。".into());
        }
        if let Some(build) = &updater.build {
            facts.push(format!("构建 {build}"));
        }
        if super::backend::transitioning() {
            facts
                .push("当前 WSL 会话仍由原后台转发。原后台退出后，重新连接会自动完成交接。".into());
        }
        if let Some(release) = &updater.release {
            let date = release.published_at.get(..10).unwrap_or_default();
            facts.push(format!(
                "新版本 v{}{}，安装包 {}",
                release.version,
                if date.is_empty() {
                    String::new()
                } else {
                    format!("（{date} 发布）")
                },
                megabytes(release.package.size)
            ));
        }
        // 有新版本却点不了「升级」时，在这里说明原因。
        let status = blocker.filter(|_| !updater.busy());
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
                            .child(badge(label, color, background))
                            .when_some(checked, |body, checked| {
                                body.child(div().text_sm().text_color(rgb(MUTED)).child(checked))
                            }),
                    )
                    .child(buttons),
            )
            .children(facts.into_iter().map(|fact| div().text_sm().text_color(rgb(INK)).child(fact)))
            .when(!super::backend::separate_updates(), |d| d.child(self.component_panel(cx)))
            .when_some(updater.downloading, |body, (done, total)| {
                let fraction = if total == 0 { 0. } else { done as f32 / total as f32 };
                body.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(
                            div()
                                .h(px(8.))
                                .w_full()
                                .bg(rgb(SURFACE_SOFT))
                                .rounded_full()
                                .child(
                                    div()
                                        .h(px(8.))
                                        .w(relative(fraction.clamp(0., 1.)))
                                        .bg(rgb(ACCENT))
                                        .rounded_full(),
                                ),
                        )
                        .child(div().text_sm().text_color(rgb(MUTED)).child(format!(
                            "已下载 {} / {}",
                            megabytes(done),
                            megabytes(total)
                        ))),
                )
            })
            .when_some(status, |body, status| {
                body.child(div().text_sm().text_color(rgb(MUTED)).child(status))
            })
            .when_some(updater.error.clone(), |body, error| {
                body.child(alert("update-error", AlertTone::Error, error))
            })
            .child(div().text_sm().text_color(rgb(MUTED)).child(
                "安装版和完整解压运行的版本都可以在原目录升级，已保存的配置会保留。请先停止全部接管并处理待恢复的环境。升级前会核对程序文件和下载包的 SHA-256。",
            ))
    }

    /// 底部状态栏版本号旁边的「有新版本」：点了去设置页。
    pub(crate) fn update_chip(&self, cx: &Context<Self>) -> Option<AnyElement> {
        let release = self.updater.release.as_ref()?;
        let label = format!("有新版本 v{}", release.version);
        Some(
            Button::new("status-update")
                .label(label.clone())
                .ghost()
                .compact()
                .tooltip(format!("{label}：到「设置 › 关于」升级"))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.select_page(super::model::Page::Settings);
                    cx.notify();
                }))
                .into_any_element(),
        )
    }
}

/// 现在不能升级的原因：后台状态没确认、任何一个环境有接管或待恢复、有操作在进行。
/// `sessions` 是后台每个环境一项的会话状态。
fn upgrade_blocker(status_valid: bool, sessions: &[Value], locked: bool) -> Option<&'static str> {
    let owned = |session: &Value| {
        session["phase"].as_str() != Some("idle") || !session["active_target"].is_null()
    };
    if !status_valid {
        Some("后台状态未确认，暂时不能升级。请先点底部状态栏的后台图标重新连接。")
    } else if sessions.iter().any(owned) {
        Some("请先停止全部接管，处理需要恢复的环境，再升级。停止接管会恢复直连。")
    } else if locked {
        Some("有操作正在进行，等它结束后再升级。")
    } else {
        None
    }
}

fn describe(error: &UpdateError) -> String {
    match error {
        UpdateError::Network(detail) => format!("连不上 GitHub（{detail}）。"),
        UpdateError::RateLimited => {
            "GitHub 暂时限制了这个出口 IP 的查询（未登录每小时 60 次），稍后再试。".into()
        }
        UpdateError::Response(detail) => format!("GitHub 返回的内容不对（{detail}）。"),
        UpdateError::Checksum => {
            "下载的安装包和发布页公布的 SHA-256 对不上，已删除。可能是下载损坏或被改动，稍后重试。"
                .into()
        }
        UpdateError::Storage(detail) => format!("安装包读写失败（{detail}）。"),
    }
}

fn megabytes(bytes: u64) -> String {
    format!("{:.1} MB", bytes as f64 / 1024. / 1024.)
}

/// 结果框的标题和内容；内容每一项是一段文字和它是否用等宽字体（命令、输出）。
fn outcome_text(outcome: &Outcome, current: &str) -> (String, Vec<(String, bool)>) {
    let quote = |text: &str| format!("'{}'", text.replace('\'', "''"));
    let installer = quote(
        &Path::new(&outcome.package)
            .join("wsl-proxy-installer.exe")
            .display()
            .to_string(),
    );
    let package = quote(&outcome.package);
    let target = quote(&outcome.install_dir);
    let mut lines = Vec::new();
    let title;
    if outcome.ok {
        title = "升级结果和当前版本不一致".to_owned();
        lines.push((
            format!(
                "安装器报告已装好 v{}，但现在运行的是 v{current}。请到安装目录核对 wsl-proxy-desktop.exe 的版本。",
                outcome.version
            ),
            false,
        ));
    } else if outcome.stage == "interrupted" {
        title = "升级没有完成：文件替换中断".to_owned();
        lines.push((
            format!(
                "升级到 v{} 时文件替换中断，安装器保留了事务记录。请关闭本程序，在 PowerShell 中执行下方命令恢复。",
                outcome.version
            ),
            false,
        ));
        lines.push((
            format!("& {installer} recover --source {package} --install-dir {target}"),
            true,
        ));
    } else {
        title = "升级没有完成".to_owned();
        let reason = if outcome.stage == "refused" {
            "安装器拒绝了这次升级，程序文件没有改动。"
        } else {
            "升级助手未能完成所有步骤。"
        };
        lines.push((
            format!("{reason}现在运行的是 v{current}。原因见下面的输出。"),
            false,
        ));
        if Path::new(&outcome.package)
            .join("wsl-proxy-installer.exe")
            .is_file()
        {
            lines.push((
                "若仍需升级，可在「设置 › 关于」重试，也可关闭本程序后在 PowerShell 中执行下方命令。".into(),
                false,
            ));
            lines.push((
                format!("& {installer} install --source {package} --install-dir {target}"),
                true,
            ));
        }
    }
    let output: Vec<&str> = outcome
        .output
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect();
    let tail = &output[output.len().saturating_sub(OUTPUT_LINES)..];
    if !tail.is_empty() {
        lines.push((tail.join("\n"), true));
    }
    (title, lines)
}

fn load_auto() -> bool {
    RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey(PREFERENCES_KEY)
        .and_then(|key| key.get_value::<u32, _>(AUTO_CHECK_VALUE))
        .map_or(true, |value| value != 0)
}

fn persist_auto(name: &str, enabled: bool) -> Result<(), String> {
    let (key, _) = RegKey::predef(HKEY_CURRENT_USER)
        .create_subkey(PREFERENCES_KEY)
        .map_err(|error| error.to_string())?;
    key.set_value(name, &u32::from(enabled))
        .map_err(|error| error.to_string())
}

/// `%LocalAppData%\WSLProxyLab\updates`：下载的安装包、解压出的新包和升级结果。
fn updates_dir() -> Result<PathBuf, String> {
    Ok(wsl_proxyctl::paths::state_dir()?.join("updates"))
}

/// 读出并删掉上一次升级的结果；没有或读不懂时返回 `None`。
fn take_outcome() -> Option<Outcome> {
    let path = updates_dir().ok()?.join(RESULT_NAME);
    let text = fs::read_to_string(&path).ok()?;
    let _ = fs::remove_file(&path);
    Outcome::parse(&text)
}

/// 安装版和解压版都由安装器核对。下载目录必须和程序目录分开。
fn check_target(
    directory: PathBuf,
    downloaded: Option<Downloaded>,
) -> Result<CheckedTarget, String> {
    if overlaps(&directory, &updates_dir()?) {
        return Err("程序目录与更新缓存目录重叠，请把完整发布包解压到独立目录后再试。".into());
    }
    let pin = |name: &str| {
        fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(directory.join(name))
            .map_err(|error| format!("无法锁定 {name}，请检查文件是否完整或正被写入。{error}"))
    };
    let ready = match downloaded {
        Some(package) => Some((
            package,
            [pin("release.json")?, pin("wsl-proxy-installer.exe")?],
        )),
        None => None,
    };
    let from = wsl_proxyctl::installer::components::check_desktop_target(&directory)?;
    Ok(match ready {
        Some((downloaded, pins)) => CheckedTarget::Install(PreparedUpgrade {
            installer: wsl_proxyctl::installer::components::installer_helper(&directory)?,
            from,
            directory,
            downloaded,
            _pins: pins,
        }),
        None => CheckedTarget::Confirm(directory),
    })
}

/// 一个目录是不是另一个本身或在它里面（不区分大小写）。
fn overlaps(left: &Path, right: &Path) -> bool {
    let normal = |path: &Path| {
        let mut text = path.display().to_string().replace('/', "\\").to_lowercase();
        if !text.ends_with('\\') {
            text.push('\\');
        }
        text
    };
    let (left, right) = (normal(left), normal(right));
    left.starts_with(&right) || right.starts_with(&left)
}

fn spawn_installer_helper(
    upgrade: PreparedUpgrade,
    version: Version,
    tray: bool,
) -> Result<(), String> {
    let staging = upgrade
        .downloaded
        .path
        .parent()
        .ok_or("安装包没有所在目录")?;
    if overlaps(staging, &upgrade.directory) {
        return Err("下载目录和程序目录重叠，请将完整发布包解压到独立目录后再试。".into());
    }
    let mut command = Command::new(&upgrade.installer);
    command
        .arg("--upgrade-helper")
        .arg("--tray")
        .arg(if tray { "1" } else { "0" })
        .arg("--zip")
        .arg(&upgrade.downloaded.path)
        .arg("--sha256")
        .arg(&upgrade.downloaded.sha256)
        .arg("--staging")
        .arg(staging)
        .arg("--install-dir")
        .arg(&upgrade.directory)
        .arg("--result")
        .arg(updates_dir()?.join(RESULT_NAME))
        .arg("--desktop-pid")
        .arg(std::process::id().to_string())
        .arg("--desktop-created")
        .arg(wsl_proxyctl::installer::current_process_creation_time()?.to_string())
        .arg("--version")
        .arg(version.to_string())
        .arg("--from")
        .arg(&upgrade.from)
        .current_dir(staging)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW | CREATE_BREAKAWAY_FROM_JOB);
    match command.spawn() {
        Ok(_) => Ok(()),
        Err(error) if error.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32) => command
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .map(|_| ())
            .map_err(|error| error.to_string()),
        Err(error) => Err(error.to_string()),
    }
}

#[cfg(test)]
mod tests;
