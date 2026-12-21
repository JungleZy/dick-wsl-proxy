//! 负责与 wsl-proxyctl 后台通信；不包含窗口状态或页面布局。
use std::sync::mpsc::{self, Receiver, Sender};

use serde_json::{Value, json};

// An explicit attachment can only talk to an existing controller. Normal
// launches (including --tray) use IPC's authenticated sibling and may start it.
static ATTACHED: std::sync::OnceLock<Result<wsl_proxyctl::ipc::RunningController, String>> =
    std::sync::OnceLock::new();

pub(super) fn init_connection() {
    let mut args = std::env::args_os().skip(1);
    if args.any(|arg| arg == "--attach-wsl") {
        let result = args
            .next()
            .ok_or_else(|| "ipc_invalid_executable".to_owned())
            .and_then(|path| {
                wsl_proxyctl::ipc::RunningController::attach(std::path::Path::new(&path))
            });
        let _ = ATTACHED.set(result);
    }
}

pub(super) fn attached() -> bool {
    ATTACHED.get().is_some()
}

// Keep the original peer only while it owns the account lock. A reconnect
// after its exit always starts the sibling packaged with this desktop.
static PREVIOUS: std::sync::RwLock<Option<std::sync::Arc<wsl_proxyctl::ipc::RunningController>>> =
    std::sync::RwLock::new(None);

pub(super) fn transitioning() -> bool {
    PREVIOUS.read().is_ok_and(|peer| peer.is_some())
}
pub(super) fn external_owner() -> bool {
    attached() || transitioning()
}
fn connect() -> Result<(), String> {
    if attached() {
        return Ok(());
    }
    let previous = wsl_proxyctl::deployment::previous_controller()?;
    // Keep the old pin (and the prohibition on shutting it down) until the
    // replacement has passed IPC authentication. Never follow a pipe by name.
    if previous.is_none() {
        wsl_proxyctl::ipc::ensure_daemon()?;
    }
    *PREVIOUS.write().map_err(|_| "handoff_unavailable")? = previous.map(std::sync::Arc::new);
    Ok(())
}

// During a side-by-side upgrade the sibling is a file symlink to the installed
// WSL controller. IPC opens its canonical image and starts it in its original
// directory, keeping the live database in place. Hyper-V commands must always
// use the matching local build, never the older WSL image.
fn split_install() -> bool {
    static SPLIT: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *SPLIT.get_or_init(|| {
        wsl_proxyctl::paths::data_dir().is_ok_and(|dir| dir.join("wsl-proxyctl.exe").is_symlink())
    })
}

pub(super) fn separate_updates() -> bool {
    attached() || split_install()
}

pub(super) fn hyperv_controller() -> Result<std::path::PathBuf, &'static str> {
    let dir = wsl_proxyctl::paths::data_dir().map_err(|_| "无法定位控制器。")?;
    if !split_install() && !attached() {
        let image = wsl_proxyctl::installer::components::hyperv(&dir)
            .map_err(|_| "Hyper-V 组件校验失败，请检查版本目录。")?;
        if image.parent() != Some(&dir) {
            return Ok(image);
        }
    }
    hyperv_image(&dir, split_install())
}

fn hyperv_image(dir: &std::path::Path, split: bool) -> Result<std::path::PathBuf, &'static str> {
    let base = if split {
        dir.join("hyperv")
    } else {
        dir.to_owned()
    };
    let exe = base.join("wsl-proxyctl.exe");
    if !exe.is_file() || exe.is_symlink() {
        return Err("缺少配套的 Hyper-V 控制器，请检查桌面程序的安装目录。");
    }
    Ok(exe)
}

#[test]
fn split_install_never_falls_back_to_the_wsl_image() {
    let root = std::env::temp_dir().join(format!("wpl-layout-{}", std::process::id()));
    std::fs::create_dir(&root).unwrap();
    let wsl = root.join("wsl-proxyctl.exe");
    std::fs::write(&wsl, b"original").unwrap();
    assert_eq!(hyperv_image(&root, false).unwrap(), wsl);
    assert!(hyperv_image(&root, true).is_err());
    let dir = root.join("hyperv");
    std::fs::create_dir(&dir).unwrap();
    let vm = dir.join("wsl-proxyctl.exe");
    std::fs::write(&vm, b"local").unwrap();
    assert_eq!(hyperv_image(&root, true).unwrap(), vm);
    std::fs::remove_dir_all(&root).unwrap();
}

fn transport(value: &Value) -> Result<Value, String> {
    match ATTACHED.get() {
        None => {
            let previous = PREVIOUS.read().map_err(|_| "handoff_unavailable")?.clone();
            match previous {
                Some(peer) => peer.request(value),
                None => wsl_proxyctl::ipc::request(value),
            }
        }
        Some(Ok(peer)) => peer.request(value),
        Some(Err(e)) => Err(e.clone()),
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Kind {
    Bootstrap,
    Status,
    /// Background read of persisted connection records: never locks the UI or touches the notice.
    Connections,
    List,
    Logs,
    /// 首页事件时间线：读取最新几条运行日志。静默读取，不受日志页筛选影响。
    Events,
    Preflight,
    PrepareKernel,
    /// 在目标里用 apt 装 nftables（决策 41：接管的规则用 nft 写）。
    InstallNftables,
    Save,
    Start,
    Stop,
    Export,
    Probe,
    EnvironmentView,
    EnvironmentPeek,
    /// 读环境里装的图形应用：静默，结果只写进环境详情的应用卡片。
    EnvironmentApps,
    /// 启动环境里的一个应用：静默，不锁界面，结果弹成通知。
    EnvironmentLaunch,
    /// 查环境里一个应用的启动命令，给桌面快捷方式用（决策 52）：静默，不锁界面。
    EnvironmentAppCommand,
    /// 读被接管环境里的图形应用，列在状态岛上：静默，和环境页的应用列表互不影响。
    IslandApps,
    /// 从状态岛上启动被接管环境里的一个应用：静默，结果显示在岛上。
    IslandLaunch,
    EnvironmentCreate,
    EnvironmentEdit,
    /// 清理发行版里的可识别身份文件并重启环境。
    EnvironmentFingerprintReset,
    /// 升级环境里的软件包（apt-get update && apt-get -y upgrade）：后台单独执行，
    /// 应用窗口顶部的升级按钮发起，进度和结果显示在应用窗口里。
    EnvironmentUpgrade,
    EnvironmentBackup,
    EnvironmentDelete,
    /// 只读检查 WSL 平台（wsl.exe、内核与默认版本）：和读日志一样静默，不占用界面。
    WslPlatform,
    /// 升级 WSL 平台：后台执行 `wsl --update`，请求立刻返回，结果要轮询。
    WslUpdate,
    /// 用已保存的配置检测住宅代理能否直连、能否经宿主 SOCKS5：静默，结果只写进设置页卡片。
    ResidentialProbe,
    ResetDnsAliases,
    Abandon,
    /// 托盘「退出」的最后一步：关闭空闲的后台。不算变更，回复后不再查询状态。
    Shutdown,
}

impl Kind {
    pub(crate) fn per_target(self) -> bool {
        matches!(self, Self::Start | Self::Stop | Self::Probe)
    }

    pub(crate) fn mutation(self) -> bool {
        matches!(
            self,
            Self::Save
                | Self::PrepareKernel
                | Self::InstallNftables
                | Self::Start
                | Self::Stop
                | Self::Probe
                | Self::EnvironmentCreate
                | Self::EnvironmentEdit
                | Self::EnvironmentFingerprintReset
                | Self::EnvironmentUpgrade
                | Self::EnvironmentBackup
                | Self::EnvironmentDelete
                | Self::WslUpdate
                | Self::ResetDnsAliases
                | Self::Abandon
        )
    }
    /// 环境操作在后台单独执行，请求立刻返回，结果要轮询。
    pub(crate) fn environment_job(self) -> bool {
        matches!(
            self,
            Self::EnvironmentCreate
                | Self::EnvironmentEdit
                | Self::EnvironmentFingerprintReset
                | Self::EnvironmentUpgrade
                | Self::EnvironmentBackup
                | Self::EnvironmentDelete
                | Self::WslUpdate
        )
    }

    pub(crate) fn background_environment(self) -> bool {
        self.environment_job() && self != Self::WslUpdate
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Bootstrap => "连接后台",
            Self::Status => "刷新状态",
            Self::List => "刷新列表",
            Self::Connections => "读取连接记录",
            Self::Logs => "刷新日志",
            Self::Events => "读取运行事件",
            Self::Preflight => "启动前检查",
            Self::PrepareKernel => "准备内核环境",
            Self::InstallNftables => "安装 nftables",
            Self::Save => "保存修改",
            Self::Start => "启动接管",
            Self::Stop => "停止接管并恢复直连",
            Self::Export => "导出诊断",
            Self::Probe => "检测出口",
            Self::EnvironmentView => "查看环境",
            Self::EnvironmentPeek => "自动更新环境详情",
            Self::EnvironmentApps => "读取已安装应用",
            Self::EnvironmentLaunch => "启动应用",
            Self::EnvironmentAppCommand => "放到桌面",
            Self::IslandApps => "读取接管环境的应用",
            Self::IslandLaunch => "启动接管环境的应用",
            Self::EnvironmentCreate => "新增环境",
            Self::EnvironmentEdit => "编辑环境",
            Self::EnvironmentFingerprintReset => "清理环境指纹",
            Self::EnvironmentUpgrade => "升级软件包",
            Self::EnvironmentBackup => "备份环境",
            Self::EnvironmentDelete => "删除环境",
            Self::WslPlatform => "检查 WSL 平台",
            Self::WslUpdate => "升级 WSL 平台",
            Self::ResidentialProbe => "检测住宅代理",
            Self::ResetDnsAliases => "重置 DNS 别名",
            Self::Abandon => "放弃记录",
            Self::Shutdown => "退出程序",
        }
    }
}
/// 只保留进度显示所需的提交参数，切换环境后不再读表单，也不复制密码。
pub(crate) struct EnvironmentTask {
    pub(crate) kind: Kind,
    pub(crate) epoch: u64,
    pub(crate) name: String,
    pub(crate) started: std::time::Instant,
    pub(crate) install: Option<String>,
    pub(crate) timezone_only: bool,
    pub(crate) zsh: bool,
    pub(crate) chrome: bool,
    pub(crate) chinese: bool,
}

impl EnvironmentTask {
    pub(crate) fn new(kind: Kind, epoch: u64, request: &Value) -> Self {
        Self {
            kind,
            epoch,
            name: request["name"].as_str().unwrap_or_default().to_owned(),
            started: std::time::Instant::now(),
            install: request["install_path"].as_str().map(str::to_owned),
            timezone_only: kind == Kind::EnvironmentEdit && request["timezone"].is_string(),
            zsh: request["install_zsh"] == true,
            chrome: request["install_chrome"] == true,
            chinese: request["install_chinese"] == true,
        }
    }

    pub(crate) fn matches(&self, name: &str) -> bool {
        self.name.eq_ignore_ascii_case(name)
    }
}

/// 详情和状态轮询各自编号。即使连续选择 A、B、A，也只收最后一次 A。
#[derive(Default)]
pub(crate) struct DetailRequests {
    next: u64,
    pending: Option<(u64, String)>,
}

impl DetailRequests {
    pub(crate) fn begin(&mut self, name: &str) -> u64 {
        self.next += 1;
        self.pending = Some((self.next, name.to_owned()));
        self.next
    }

    pub(crate) fn cancel(&mut self) {
        self.pending = None;
    }

    pub(crate) fn loading(&self) -> bool {
        self.pending.is_some()
    }

    pub(crate) fn finish(&mut self, epoch: u64, selected: Option<&str>) -> bool {
        if !self.pending.as_ref().is_some_and(|(id, _)| *id == epoch) {
            return false;
        }
        self.pending
            .take()
            .is_some_and(|(_, name)| selected == Some(name.as_str()))
    }
}

pub(crate) struct Job {
    pub(crate) kind: Kind,
    pub(crate) epoch: u64,
    pub(crate) request: Value,
    // 不传给创建命令。只有创建成功且取得 ID 后才发出单独的保存请求。
    pub(crate) create_residential: Option<Value>,
}
pub(crate) struct Reply {
    pub(crate) kind: Kind,
    pub(crate) epoch: u64,
    pub(crate) result: Result<Value, String>,
    pub(crate) status: Option<Result<Value, String>>,
}

/// 升级软件包失败的说明：`步骤:apt 日志最后几行`。
fn upgrade_failure(message: &str) -> String {
    let (step, tail) = message.split_once(':').unwrap_or((message, ""));
    let step = match step {
        "update" => "更新软件源（apt-get update）失败",
        "upgrade" => "升级软件包（apt-get upgrade）失败",
        _ => "升级没有完成",
    };
    // 没跑完（超时、wsl.exe 出错）时尾巴是 wsl.exe 的错误码，照常翻译。
    let tail = if step == "升级没有完成" {
        humanize_error(tail)
    } else {
        tail.trim().to_owned()
    };
    let hint = "如果停在安装中途，在发行版里运行 sudo dpkg --configure -a 修复。";
    if tail.is_empty() {
        format!("{step}。{hint}")
    } else {
        format!("{step}：{tail}。{hint}")
    }
}

pub(crate) fn humanize_error(error: &str) -> String {
    let error = error.trim();
    if let Some(text) = policy_field_error(error) {
        return text;
    }
    if let Some((code, message)) = error.split_once(" · ") {
        return humanize_code(code.trim(), message.trim());
    }
    if let Some((code, message)) = error.split_once(':')
        && code
            .chars()
            .all(|character| character.is_ascii_lowercase() || character == '_')
    {
        return humanize_code(code, message.trim());
    }
    if error
        .chars()
        .all(|character| character.is_ascii_lowercase() || character == '_')
    {
        return humanize_code(error, "");
    }
    humanize_detail(error)
}

/// 保存配置时后台的校验错误以字段名开头、原因是英文（`direct_ips: invalid direct IP CIDR
/// prefix: "10.0.0.1/33"`）。换成页面上的位置和名称，并带上被拒的那一项，用户才知道改哪里。
/// 策略里没有秘密，原值可以显示；住宅凭据的错误本身不带原值。
fn policy_field_error(error: &str) -> Option<String> {
    // (后台字段名, 页面上的位置, 补充说明)
    const FIELDS: &[(&str, &str, &str)] = &[
        ("direct_ips", "规则页「IPv4 / CIDR」", ""),
        ("direct_domains", "规则页「精确域名」", ""),
        ("direct_suffixes", "规则页「域名后缀」", ""),
        (
            "first_hop",
            "设置页「宿主 SOCKS5」",
            "需要是本机回环地址和端口，例如 127.0.0.1:7890。",
        ),
        ("dns_upstream", "设置页「DoH 上游 IPv4:端口」", ""),
        ("dns_tls_name", "设置页受管 DNS 的「TLS 主机名」", ""),
        (
            "direct_dns_upstream",
            "设置页「国内 DoH 上游 IPv4:端口」",
            "需要是公网 IPv4 和端口；留空即关闭。",
        ),
        ("direct_dns_tls_name", "设置页「国内 DoH TLS 主机名」", ""),
        ("health_domain", "设置页「健康检查域名」", ""),
        (
            "max_tcp_connections",
            "设置页「并发 TCP 上限」",
            "范围 16–1024。",
        ),
        (
            "tcp_idle_timeout_seconds",
            "设置页「TCP 空闲断开」",
            "范围 30–86400 秒。",
        ),
        (
            "tcp_half_close_timeout_seconds",
            "设置页「半关闭等待」",
            "范围 5–3600 秒。",
        ),
        (
            "credential ip",
            "环境页住宅代理的「服务器地址」",
            "填 IPv4 或域名，不带 http:// 和端口。",
        ),
        (
            "credential endpoint",
            "环境页住宅代理的「服务器地址」或「服务器端口」",
            "",
        ),
        ("credential port", "环境页住宅代理的「服务器端口」", ""),
    ];
    // 后台另有 `controller_error · ` 之类的外层包装时，取里面的原文。
    let detail = error.rsplit(" · ").next().unwrap_or(error).trim();
    let detail = detail
        .strip_prefix("desktop_request_failed:")
        .unwrap_or(detail)
        .trim();
    let (_, place, hint) = FIELDS.iter().find(|(field, _, _)| {
        detail
            .strip_prefix(field)
            .is_some_and(|rest| rest.starts_with(':') || rest.starts_with(' '))
    })?;
    // 被拒的那一项在末尾，带引号。
    let rejected = detail
        .rfind(": \"")
        .map(|at| detail[at + 2..].trim())
        .filter(|value| value.len() > 2 && value.ends_with('"'))
        .map(|value| format!("：{value}"))
        .unwrap_or_default();
    Some(format!("{place}填写有误{rejected}。{hint}"))
}

/// 接管前改时区或重启目标失败：接管没有启动，说清卡在哪一步。
fn timezone_sync_failure(message: &str) -> String {
    if message.contains("timezone_verify_failed") {
        return "重启后未能确认目标时区或时间查询脚本生效，接管没有启动。请检查 TZ、/etc/localtime 和 PATH 中 /usr/local/bin 的顺序。".into();
    }
    let detail = if message.contains("timezone_lookup_domain_is_direct") {
        "my.ippure.com 在直连例外里，经它查到的是本机出口而不是住宅出口；请把它移出直连例外。"
    } else if message.contains("timezone_lookup_failed") {
        "经代理链查询住宅出口的时区失败（my.ippure.com 试了两次，ip.net.coffee 也没查到），目标没有被改动。请确认住宅代理可用后重试。"
    } else if message.contains("timezone_not_in_target") {
        "目标里没有这个时区的数据（/usr/share/zoneinfo），目标没有被改动。请在目标里安装 tzdata 后重试。"
    } else if message.contains("timezone_command_conflict") {
        "目标的 /usr/local/bin 或 /usr/local/lib 已有同名文件，未覆盖。请检查已有的时间查询脚本。"
    } else if message.contains("timezone_unsafe_directory") {
        "目标里的 /usr/local/bin 或 /usr/local/lib 路径或权限不安全，无法安装时间查询脚本。"
    } else if message.contains("timezone_windows_mapping_missing") {
        "Windows 无法识别这个出口时区，无法为常用时间查询提供对应的 Windows 时区名称。"
    } else if message.contains("timezone_apply_failed") {
        "在目标里写入时区失败，目标没有被重启。请确认目标能正常启动后重试。"
    } else if message.contains("target_restart_failed") {
        "时区已经改好，但重启目标失败。请确认目标能正常启动后重试。"
    } else {
        "请查看日志后重试。"
    };
    format!("没能把目标时区改成住宅出口所在时区，接管没有启动：{detail}")
}

fn humanize_code(code: &str, message: &str) -> String {
    match code {
        // 管道只对同一账户开放；这里还被拒绝，就是后台以管理员身份运行、
        // 而这个界面不是（决策 21）。
        "ipc_unavailable" if message.trim() == "Windows error 5" => {
            "后台正以管理员身份运行，当前界面权限较低，连不上它。请用相同权限打开界面。每台正在接管的虚拟机也有独立后台，请保留这些进程。".into()
        }
        // 后台一次只服务一个管道连接。它在处理长操作（例如命令行发起的启动，要一两分钟）时
        // 管道一直忙，`open_pipe` 等满期限：`WaitNamedPipeW` 超时报 ERROR_SEM_TIMEOUT（121），
        // 等待途中被别的客户端抢先、期限用尽时报 `ipc_timeout`。两种都是连不上，请求没有发出。
        "ipc_unavailable" if matches!(message.trim(), "Windows error 121" | "ipc_timeout") => {
            PIPE_BUSY.into()
        }
        // ERROR_FILE_NOT_FOUND：管道不存在，后台进程没有在运行。
        "ipc_unavailable" if message.trim() == "Windows error 2" && attached() => {
            "原 WSL 后台未运行。仅连接模式不会启动后台，请先从原安装目录启动。".into()
        }
        "ipc_untrusted_server" => {
            "已有 WSL 后台与当前安装不匹配。请核对程序目录，现有接管保持不变。".into()
        }
        "ipc_unavailable" if message.trim() == "Windows error 2" => {
            "后台没有在运行。界面会自动重连，也可以点底部状态栏最左边的后台图标立即重试。".into()
        }
        "desktop_request_failed" | "controller_error" => humanize_error(message),
        "not_registered" => "找不到指定的 WSL 环境，请等列表自动更新后重试。".into(),
        "ambiguous_target" => "目标 WSL 名称不唯一，请等列表自动更新后重试。".into(),
        "not_wsl2" => "该发行版不是 WSL 2，无法执行此操作。".into(),
        "enumeration_failed" => "读取 WSL 环境列表失败，请检查 WSL 服务状态。".into(),
        "probe_failed" => probe_failure(message),
        "target_already_owned" => "当前已有接管任务，请先停止接管并恢复直连。".into(),
        "timezone_sync_failed" => timezone_sync_failure(message),
        "kernel_prepare_requires_idle" => "请先停止接管并恢复直连，再准备内核环境。".into(),
        "nftables_install_requires_idle" => "请先停止这个环境的接管，再安装 nftables。".into(),
        "nftables_install_requires_apt" => {
            "这个发行版没有 apt，程序装不了 nftables。请在发行版里用它自己的包管理器装上 nftables（提供 nft 命令），再启动接管。".into()
        }
        "nftables_install_failed" => format!(
            "在目标里安装 nftables 失败：{}。请检查发行版的网络和软件源后重试，或在发行版里运行 sudo apt install nftables。",
            // The backend's message repeats the code before the apt output.
            Some(
                message
                    .trim()
                    .strip_prefix("nftables_install_failed:")
                    .unwrap_or(message)
                    .trim()
            )
            .filter(|detail| !detail.is_empty())
            .unwrap_or("apt 没有装上")
        ),
        "kernel_prepare_failed" => {
            "内核环境准备失败，请确认目标发行版能启动，并且带有内核模块。".into()
        }
        "residential_credential_incomplete" => {
            "这个环境的住宅代理不完整，请在环境页填写完整的服务器地址、端口、用户名和密码并保存。".into()
        }
        "environment_requires_idle" => "请先停止接管并恢复直连，再管理 WSL 环境。".into(),
        "wsl_platform_failed" => "检查 WSL 平台失败，请确认 WSL 可以正常运行后重试。".into(),
        "wsl_not_installed" => "没有找到 wsl.exe，请先安装 Windows Subsystem for Linux。".into(),
        "wsl_update_requires_idle" => "请先停止接管并恢复直连，再升级 WSL。".into(),
        "wsl_update_failed" => {
            "升级 WSL 失败，请检查网络和 Windows 更新；也可以在以管理员身份打开的终端里运行 wsl --update，或用 wsl --update --web-download 从 GitHub 下载更新。"
                .into()
        }
        // 后台环境任务会把失败原因包成 desktop_request_failed，只有这里保留命令本身的输出。
        "wsl_update_command_failed" => format!(
            "升级 WSL 失败：{} 请检查网络、Windows 更新和权限；也可以在以管理员身份打开的终端里运行 wsl --update，或用 wsl --update --web-download 从 GitHub 下载更新。",
            message.trim()
        ),
        "stale_environment_revision" => {
            "这个环境的住宅代理已在别处改过，请刷新后重新填写。".into()
        }
        "saved_environment_revision_required" => {
            "这个环境的住宅代理和界面上显示的不一致，请刷新后再启动。".into()
        }
        "ingress_port_in_use" => {
            "这个 Windows 入口端口已分给另一个环境；请重新保存这个环境的住宅代理，由程序重新分配。".into()
        }
        "invalid_ingress_port" => "Windows 入口端口需为 1024–65535 的整数。".into(),
        "environment_residential_in_use" => {
            "这个环境正在接管或需要恢复，先停止它的接管再改住宅代理。".into()
        }
        "environment_residential_exists" => {
            "这个环境已经有自己的住宅代理；要换成旧的那一份，先清空这个环境的住宅代理并保存。".into()
        }
        "unassigned_residential_missing" => "没有未分配的住宅代理了，请刷新。".into(),
        "environment_name_invalid" => "环境名称只能使用字母、数字、点、下划线和短横线。".into(),
        "environment_hostname_invalid" => {
            "主机名只能用字母、数字、点和短横线，每段以字母或数字开头结尾，最长 63 个字符。".into()
        }
        "fingerprint_username_required" => "请输入清理后的默认用户名。".into(),
        "fingerprint_username_invalid" => {
            "用户名格式无效，请使用小写字母、数字、下划线或短横线，并以小写字母或下划线开头。".into()
        }
        "fingerprint_hostname_required" => "请输入清理后的主机名。".into(),
        "fingerprint_hostname_invalid" => {
            "主机名格式无效，请使用字母、数字、点和短横线，每段以字母或数字开头结尾。".into()
        }
        "fingerprint_reset_failed" => {
            "清理环境指纹时写入身份文件失败，请检查发行版是否能以 root 运行脚本后重试。".into()
        }
        "fingerprint_restart_failed" => {
            "环境指纹文件已经更新，但重启发行版失败。请先确认 WSL 状态，再重新读取环境详情。".into()
        }
        "environment_name_exists" => "环境名称已经存在，请换一个名称。".into(),
        "environment_distribution_invalid" => "发行版选择无效，请从列表中重新选择。".into(),
        "environment_distribution_download_failed" => {
            "下载发行版失败，请检查网络和 WSL 状态后重试。".into()
        }
        "environment_wsl_update_required" => {
            "当前 WSL 版本不支持按名称和位置安装发行版，请在 Windows 终端运行 wsl --update 后重试。"
                .into()
        }
        "environment_distribution_install_failed" => {
            "安装微软发行版失败，请检查网络、权限和 WSL 状态后重试。".into()
        }
        "environment_not_registered" => "发行版安装完成但没有注册成功，请检查 WSL 状态。".into(),
        "environment_not_wsl2" => "安装的发行版不是 WSL 2，无法继续初始化。".into(),
        "environment_distribution_not_registered" => {
            "发行版下载完成但没有注册成功，请检查 WSL 状态后重试。".into()
        }
        "environment_distribution_export_failed" => {
            "准备发行版文件失败，请检查磁盘空间和 WSL 状态。".into()
        }
        "environment_distribution_cleanup_failed" => {
            "清理临时发行版失败，请检查 WSL 状态后重试。".into()
        }
        "environment_install_dir_exists" => {
            "实际环境目录已经存在，请换一个父目录或环境名称。".into()
        }
        "environment_install_dir_parent_not_found" => {
            "安装目录的父目录不存在，请选择有效的父目录。".into()
        }
        "environment_install_dir_reparse_point" => {
            "安装目录位于链接目录中，请选择普通本地目录。".into()
        }
        "environment_username_required" | "environment_password_required" => {
            "请输入默认用户和密码。".into()
        }
        "environment_username_invalid" => {
            "默认用户名格式无效，请使用小写字母、数字、下划线或短横线。".into()
        }
        "environment_password_invalid" => "默认用户密码不能为空，且不能包含换行。".into(),
        "environment_timezone_invalid" => "时区格式无效，请从时区列表中选择。".into(),
        "environment_timezone_not_found" => "所选时区在发行版中不可用，请换一个时区。".into(),
        "environment_setup_failed" => "环境初始化失败，已尝试撤销本次导入。".into(),
        "environment_import_rolled_back" => "环境初始化失败，本次导入已撤销。".into(),
        "environment_backup_required" | "environment_backup_parent_not_found" => {
            "备份路径无效，请选择存在的父目录。".into()
        }
        "environment_backup_exists" => "备份文件已经存在，请换一个文件名。".into(),
        "environment_backup_output_missing" => "备份没有生成，请检查磁盘空间后重试。".into(),
        "autostart_open_failed" | "autostart_read_failed" | "autostart_write_failed" => {
            "开机自启设置失败，请检查系统权限。".into()
        }
        "stale_profile_revision" => "配置已被其他操作更新，请刷新后重试。".into(),
        "desktop_store_not_saved" => "设置还没有保存过，请先保存设置。".into(),
        "udp_chain_unavailable" => UDP_CHAIN_UNAVAILABLE.into(),
        "tcp_capacity_reached" => tcp_capacity_reached(message),
        "dns_alias_space_exhausted" => {
            "DNS 别名号段已用完，白名单域名暂时解析失败，不会改走直连。请停止接管，在连接页点「重置 DNS 别名」，再重新启动接管。".into()
        }
        "dns_alias_session_full" => {
            "本次接管的 DNS 别名已用满，白名单域名暂时解析失败，不会改走直连。请停止接管后重新启动。".into()
        }
        "dns_alias_ledger_pending" => {
            "DNS 别名记录有一次没写完的修改，白名单域名暂时解析失败，不会改走直连。请停止接管，在连接页点「重置 DNS 别名」，再重新启动接管。".into()
        }
        "confirmation_required" => "需要先确认才能执行。".into(),
        "stop_and_restore_before_daemon_shutdown" => {
            "后台仍在接管或需要恢复，不能关闭；请先停止并恢复直连。".into()
        }
        "environment_apps_failed" => "在环境里读取应用列表失败，请确认发行版能正常启动。".into(),
        "environment_app_invalid" => "应用标识无效，请重新读取应用列表。".into(),
        "environment_app_not_found" => {
            "环境里已经没有这个应用的入口（可能已卸载），请重新读取应用列表。".into()
        }
        "environment_app_entry_invalid" => "这个应用的 .desktop 入口没有可用的启动命令。".into(),
        "environment_app_command_missing" => {
            "环境里找不到这个应用的程序（可能已卸载），请重新读取应用列表。".into()
        }
        "environment_app_exited" => format!("应用刚启动就退出了（退出码 {}）。", message.trim()),
        "environment_app_launch_failed" => "没能在环境里启动应用，请确认 WSL 可以正常运行。".into(),
        "environment_upgrade_requires_apt" => {
            "这个发行版没有 apt，只能在发行版里用它自己的包管理器升级。".into()
        }
        "environment_upgrade_unverified" => {
            "升级脚本没有报告结果，请在发行版里运行 sudo apt upgrade 确认。".into()
        }
        "environment_upgrade_failed" => upgrade_failure(message),
        "environment_job_running" => {
            "后台正在执行环境操作，请等它完成后再试。".into()
        }
        "environment_job_missing" => {
            "后台没有这次环境操作的结果（后台可能重启过），请在列表自动更新后确认。".into()
        }
        "abandon_requires_unregistered_target" => {
            "目标发行版仍在 WSL 注册表里，请用「停止接管」正常停止。".into()
        }
        "abandon_nothing_recorded" => "没有可放弃的接管记录。".into(),
        "journal_distribution_no_longer_matches_registration" => {
            "目标发行版已从 WSL 注销，无法正常停止。请在首页或环境页点这个环境的「放弃记录」。".into()
        }
        "tcp_peer_still_registered" => {
            "同一源端口的上一条连接还没关闭完，新连接被直接断开，不会直连；应用重试即可。".into()
        }
        "managed_install_unverified" if message.contains("container_networks_unavailable") => {
            "目标里的 Docker 网络无法读取，接管已进入断网恢复，不能证明容器流量仍受住宅代理保护。请先停止接管，确认 Docker 正常后再重新启动。".into()
        }
        "managed_install_unverified" => {
            "接管规则安装结果未确认，当前状态需要恢复；请先停止并恢复直连后重试。".into()
        }
        "managed_readiness_failed" => {
            if message.contains("target_https_probe_failed") {
                "目标 HTTPS 健康探测失败，当前状态需要恢复；请先停止并恢复直连后重试。".into()
            } else if message.contains("_dns_") || message.contains("dns_") {
                "系统 DNS 就绪探测失败，当前状态需要恢复；请先停止并恢复直连后重试。".into()
            } else {
                "接管就绪探测未通过，当前状态需要恢复；请先停止并恢复直连后重试。".into()
            }
        }
        "unsupported_platform" => "当前系统不支持此操作。".into(),
        // 没收录的错误码：内部细节不显示，但留下错误码，排查时对得上运行日志和诊断。
        _ => match humanize_detail(message) {
            detail if detail == GENERIC_FAILURE => format!(
                "操作失败（错误码 {code}），请检查当前状态后重试；需要时可到连接页导出诊断。"
            ),
            detail => detail,
        },
    }
}

/// 在目标里跑检查脚本出错（`probe_failed`）：写出是哪一步出的错，再附上原文的
/// 开头，排查时用得上。消息是「环境名: 原因」。
fn probe_failure(message: &str) -> String {
    let reason = message
        .split_once(": ")
        .map_or(message, |(_, reason)| reason)
        .trim();
    let code = reason
        .split_once(':')
        .map_or(reason, |(code, _)| code)
        .trim();
    let step = match code {
        "wsl_deadline_exceeded" => "wsl.exe 在限定时间内没有返回",
        "wsl_exit_failed" => "wsl.exe 运行检查脚本时报错退出",
        "wsl_start_failed" | "wsl_wait_failed" => "没能运行 wsl.exe",
        "wsl_output_limit_exceeded" | "wsl_output_invalid_utf8" => "检查脚本的输出不合规",
        "invalid_distribution_id" => "这个环境的注册 ID 不合规",
        _ if code.starts_with("probe.protocol.") => "检查脚本的输出读不懂",
        _ => "",
    };
    // 原文可能很长（wsl.exe 的输出），只留开头一段。
    let mut detail: String = reason.chars().take(160).collect();
    if reason.chars().count() > 160 {
        detail.push('…');
    }
    let what = if step.is_empty() {
        detail
    } else {
        format!("{step}；原文：{detail}")
    };
    if what.is_empty() {
        return "检查目标 WSL 失败，请确认发行版可以正常启动。".into();
    }
    format!("检查目标 WSL 失败（{what}），请确认发行版可以正常启动后重试。")
}

/// 认不出原因时的兜底说法。
const GENERIC_FAILURE: &str = "操作失败，请检查当前状态后重试。";

/// 这句话也会接在「启动接管失败：」「连接后台失败：」后面，所以只说处处成立的：
/// 请求没有发出，状态轮询会自己恢复，用户发起的操作要自己重试。
const PIPE_BUSY: &str = "后台正在处理另一个操作（例如命令行发起的启动），暂时连不上，这次请求没有发出。等它处理完，状态会自动刷新；需要时再重试刚才的操作。";
const UDP_CHAIN_UNAVAILABLE: &str = "住宅出口没有通过 UDP 探测，UDP（含 QUIC，直连例外也一样）已阻断，不会直连；下次启动或切换目标时重新探测。";
/// 上限来自这次接管的策略，所以从后台的消息里取，不写死。
fn tcp_capacity_reached(message: &str) -> String {
    let limit = message
        .split_whitespace()
        .next()
        .and_then(|value| value.parse::<u32>().ok())
        .map(|limit| format!("（上限 {limit} 条）"))
        .unwrap_or_default();
    format!(
        "并发 TCP 连接已满{limit}，新连接被直接断开，不会直连；现有连接结束后自动恢复。可在设置页调高上限，下次启动接管时生效。"
    )
}

fn humanize_detail(detail: &str) -> String {
    let detail = detail.trim();
    if detail.is_empty() {
        return "操作失败，请重试。".into();
    }
    if detail
        .chars()
        .any(|character| ('\u{4e00}'..='\u{9fff}').contains(&character))
    {
        return detail.to_owned();
    }
    let lower = detail.to_ascii_lowercase();
    // IPv6 flows wrap the code in a longer message, so match it anywhere.
    if lower.contains("udp_chain_unavailable") {
        return UDP_CHAIN_UNAVAILABLE.into();
    }
    // The digit in "ipv6" keeps this code out of the code table above.
    if lower.contains("ipv6_domain_allowlist_unsupported") {
        return "目标启用了 IPv6，而域名直连规则只支持 IPv4，所以不能启动接管。请到规则页清空「精确域名」和「域名后缀」两列并保存，再启动；IP / CIDR 规则不受影响。".into();
    }
    if lower.contains("already exists") {
        return "目标环境或目录已经存在，请换一个名称或路径。".into();
    }
    if lower.contains("access is denied") || lower.contains("requires elevation") {
        return "WSL 需要更高权限，请以管理员身份运行后重试。".into();
    }
    if lower.contains("not found") || lower.contains("no such file") {
        return "找不到所需的 WSL 环境或文件，请检查选择是否正确。".into();
    }
    if lower.starts_with("wsl_exit_failed") || lower.starts_with("wsl_start_failed") {
        return "WSL 命令执行失败，请检查 WSL 状态和网络后重试。".into();
    }
    GENERIC_FAILURE.into()
}

/// 预检阻断项的中文说明：原因和下一步。没收录的写「未知检查项」并带上原码。
pub(crate) fn blocker_text(blocker: &str) -> String {
    match blocker {
        "permission.root_required" => "目标里的检查没有以 root 身份运行".into(),
        "permission.cap_net_admin_missing" => {
            "目标里缺少 CAP_NET_ADMIN 权限，写不了网络规则".into()
        }
        "tooling.iptables_legacy_missing_or_unsuitable" => {
            "目标里没有可用的 iptables-legacy：请在目标里安装 iptables 包".into()
        }
        "tooling.ip6tables_legacy_missing_or_unsuitable" => {
            "目标里没有可用的 ip6tables-legacy：请在目标里安装 iptables 包".into()
        }
        "tooling.python3_missing" => {
            "目标里缺少可执行的 /usr/bin/python3，请安装 Python 3 后重试".into()
        }
        "tooling.nft_missing" => "目标里没有 nft 命令：请在目标里安装 nftables 包".into(),
        NFT_COMPAT_UNVERIFIED => {
            "未确认内核已启用 nft_compat，无法写入接管规则。请准备内核环境，若仍失败请检查目标发行版是否提供与当前内核匹配的模块".into()
        }
        KERNEL_RELEASE_UNVERIFIED => {
            "目标的 WSL 内核低于 6.18.58.1：请在「设置 › WSL 平台」里升级 WSL".into()
        }
        "identity.networking_mode_not_verified_nat" => {
            "WSL 不是 NAT 网络模式：只支持 NAT 模式（.wslconfig 里 networkingMode=nat）".into()
        }
        "identity.registered_guest_name_mismatch" => {
            "WSL 注册的名称和目标里看到的不一致：请等环境列表自动更新后重试".into()
        }
        "network.default_ipv4_gateway_ambiguous_or_absent" => {
            "目标没有唯一的 IPv4 默认网关：请检查目标的网络配置".into()
        }
        "host_gateway_unverified" => {
            "无法确认 Windows 和目标之间的网关地址：请重启这个发行版后重试".into()
        }
        "host_port_unavailable" => {
            "这个环境的入口端口在 Windows 上被别的程序占用：关闭占用它的程序后重试".into()
        }
        _ if blocker.starts_with("capability.") => {
            format!("目标的 WSL 内核缺少所需能力（{blocker}）：请在「设置 › WSL 平台」里升级 WSL")
        }
        _ if blocker.starts_with("identity.") => {
            format!("无法确认目标的身份（{blocker}）：请重启这个发行版后重试")
        }
        _ if blocker.starts_with("baseline.") => {
            format!("读不到目标的网络基线（{blocker}）：请确认这个发行版能正常运行后重试")
        }
        _ => format!("未知检查项（{blocker}）：可到连接页导出诊断"),
    }
}

/// 预检没通过时错误通知里的话：逐项写出原因和下一步。`port` 是这次预检用的入口端口，
/// 知道时写进端口被占用那一项（决策 47）。
pub(crate) fn preflight_failure(blockers: &[String], port: Option<u16>) -> String {
    if blockers.is_empty() {
        return "预检未通过，请检查当前环境。".into();
    }
    let items: Vec<String> = blockers
        .iter()
        .map(|blocker| match (blocker.as_str(), port) {
            ("host_port_unavailable", Some(port)) => format!(
                "这个环境的入口端口 {port} 在 Windows 上被别的程序占用：关闭占用它的程序后重试"
            ),
            _ => blocker_text(blocker),
        })
        .collect();
    format!("预检未通过：{}。", items.join("；"))
}

/// The preflight blocker for a target WSL kernel older than the one
/// cross-distribution isolation was verified on (decision 01).
pub(crate) const KERNEL_RELEASE_UNVERIFIED: &str = "kernel.release_unverified";
pub(crate) const NFT_COMPAT_UNVERIFIED: &str = "capability.kernel.module.nft_compat.unverified";

/// What to tell the user when the preflight refused the target's kernel:
/// nothing in the distribution can fix it, only a newer WSL.
pub(crate) fn kernel_release_notice(blockers: &[String]) -> Option<String> {
    blockers
        .iter()
        .any(|blocker| blocker == KERNEL_RELEASE_UNVERIFIED)
        .then(|| {
            "目标的 WSL 内核低于已验证的 6.18.58.1：在更旧的内核上，接管可能波及别的发行版，所以不接管。请在「设置 › WSL 平台」里升级 WSL 后重试。".into()
        })
}

/// Blockers that only loading the target's own modules and empty tables can
/// clear. Used to decide whether a failed preflight should ask the user to
/// prepare the kernel instead of just listing the codes.
pub(crate) fn kernel_gap(blockers: &[String]) -> bool {
    blockers.iter().any(|blocker| {
        blocker.starts_with("capability.kernel.")
            || blocker.starts_with("baseline.ip6tables")
            || blocker.starts_with("baseline.iptables")
    })
}

/// Whether a failed preflight should ask about preparing the kernel. Only a
/// start from idle can do it, and only once per attempt: repeating the
/// question after a failed attempt is noise.
pub(crate) fn offer_kernel_prepare(kind: Option<Kind>, offered: bool, blockers: &[String]) -> bool {
    // An old kernel stays refused whatever is loaded: asking would only lead
    // to a second refusal.
    kind == Some(Kind::Start)
        && !offered
        && kernel_gap(blockers)
        && kernel_release_notice(blockers).is_none()
}

/// The overview notice for one explicit kernel preparation. `true` means the
/// result still needs attention (modules unavailable or remaining blockers).
pub(crate) fn kernel_prepare_notice(value: &Value) -> (String, bool) {
    let preparation = &value["preparation"];
    let count = |key: &str| preparation[key].as_array().map_or(0, Vec::len);
    if preparation["ok"] != true {
        return (humanize_code("kernel_prepare_failed", ""), true);
    }
    let added = count("modules_added");
    let failed = count("modules_failed");
    let tables = ["v4", "v6"]
        .iter()
        .map(|family| {
            preparation["tables"]["added"][family]
                .as_array()
                .map_or(0, Vec::len)
        })
        .sum::<usize>();
    let blockers = value["blockers"].as_array().map_or(0, Vec::len);
    let mut message = if failed > 0 || blockers > 0 || value["inspection_error"].is_string() {
        format!("已尝试准备内核环境，新增 {added} 个模块、{tables} 个空表。")
    } else if added == 0 && tables == 0 {
        "内核环境已就绪，无需新增模块或空表。".to_owned()
    } else {
        format!("内核环境已准备：新增 {added} 个模块、{tables} 个空表。")
    };
    if failed > 0 {
        message.push_str(&format!("{failed} 个模块不可用，请检查目标内核模块。"));
    }
    if preparation["modules_failed"]
        .as_array()
        .is_some_and(|items| items.iter().any(|item| item["module"] == "nft_compat"))
        || value["blockers"]
            .as_array()
            .is_some_and(|items| items.iter().any(|item| item == NFT_COMPAT_UNVERIFIED))
    {
        message.push_str(&blocker_text(NFT_COMPAT_UNVERIFIED));
        message.push('。');
    }
    let autoload_error = preparation["autoload"]["error"].as_str().is_some()
        || preparation["boot_unit"]["error"].as_str().is_some();
    let autoload_ready = preparation["autoload"]["written"] == true
        && preparation["boot_unit"]["written"] == true
        && preparation["boot_unit"]["enabled"] == true;
    if autoload_ready {
        message.push_str("已设置开机自动加载。");
    } else if autoload_error {
        message.push_str("开机自动加载配置写入失败。");
    }
    let record_error = value["record_error"].as_str().is_some();
    if record_error {
        message.push_str("准备记录写入失败，请检查本机配置目录。");
    }
    if value["inspection_error"].as_str().is_some() {
        message.push_str("无法复核预检结果，再点一次「启动接管」时会重新检查。");
        return (message, true);
    }
    match blockers {
        0 if failed == 0 => message.push_str("可以启动接管了。"),
        0 => {}
        blockers => message.push_str(&format!(
            "仍有 {blockers} 项检查没通过，再点一次「启动接管」时会逐项说明。"
        )),
    }
    (
        message,
        failed > 0 || blockers > 0 || record_error || autoload_error,
    )
}

/// 设置页 WSL 平台卡片的状态标签：`(文字, 色调)`。色调由视图映射成主题色。
pub(crate) fn wsl_platform_badge(
    report: Option<&Value>,
    checking: bool,
    error: Option<&str>,
) -> (&'static str, &'static str) {
    if checking {
        return ("检查中", "checking");
    }
    if error.is_some() {
        return ("检查失败", "failed");
    }
    let Some(report) = report else {
        return ("尚未检查", "untested");
    };
    let count = |key: &str| report[key].as_array().map_or(0, Vec::len);
    if count("blockers") > 0 {
        ("需要处理", "blocked")
    } else if count("warnings") > 0 {
        ("有提醒", "warning")
    } else {
        ("正常", "ok")
    }
}

/// 环境页住宅代理检测的状态标签：`(文字, 色调)`。`stale` 表示检测之后住宅代理或设置又保存过，
/// 旧结果不再对应当前配置。
pub(crate) fn residential_probe_badge(
    report: Option<&Value>,
    checking: bool,
    error: Option<&str>,
    stale: bool,
) -> (&'static str, &'static str) {
    if checking {
        return ("检测中", "checking");
    }
    if error.is_some() {
        return ("检测失败", "failed");
    }
    let Some(report) = report else {
        return ("尚未检测", "untested");
    };
    if stale {
        return ("设置已改，需重新检测", "untested");
    }
    match report["verdict"].as_str() {
        Some("both") => ("可直连，也可经宿主 SOCKS5", "ok"),
        Some("needs_first_hop") => ("需要宿主 SOCKS5", "ok"),
        Some("direct_only") => ("只能直连住宅代理", "warning"),
        Some("credential_rejected") => ("登录被拒绝", "failed"),
        _ => ("两条路都不通", "failed"),
    }
}

/// 检测结论的解释。直连住宅端点和双跳都把最终目的地交给住宅代理，
/// 网站看到的是住宅出口。双跳只在直连路径不可用时使用。
pub(crate) fn residential_probe_summary(verdict: &str) -> &'static str {
    match verdict {
        "both" => {
            "住宅代理从 Windows 直接能连上，经宿主 SOCKS5 也能连上。接管启动时优先直连住宅代理，直连不可用才经宿主 SOCKS5 双跳。"
        }
        "needs_first_hop" => {
            "住宅代理从 Windows 直接连不上，经宿主 SOCKS5 能连上。接管会使用宿主 SOCKS5 作为前置代理。"
        }
        "direct_only" => {
            "住宅代理从 Windows 直接能连上，但经宿主 SOCKS5 连不上。接管会直接连接住宅代理，不需要宿主 SOCKS5。最终网站仍由住宅代理出站。"
        }
        "credential_rejected" => {
            "住宅服务器拒绝了用户名或密码。也可能是服务商只允许白名单里的来源 IP 登录。"
        }
        _ => "直接连接和经宿主 SOCKS5 都没有连上住宅代理，下面是各自停下的位置。",
    }
}

/// 一条路径停在哪一步。阶段码来自后台，措辞留在这里。
pub(crate) fn residential_stage_text(path: &Value) -> String {
    if path["ok"] == true {
        return "能连上，登录和转发都成功".into();
    }
    match path["stage"].as_str() {
        Some("first_hop_unreachable") => "连不上宿主 SOCKS5".into(),
        Some("first_hop_rejected") => "宿主 SOCKS5 拒绝了握手（它需要免认证的 SOCKS5）".into(),
        Some("first_hop_connect_rejected") => "宿主 SOCKS5 没能连到住宅服务器".into(),
        Some("residential_unresolved") => "本机 DNS 没查到住宅服务器域名的 IPv4 地址".into(),
        Some("residential_unreachable") => "连不上住宅服务器".into(),
        Some("residential_method_rejected") => {
            "住宅服务器没有按 SOCKS5 用户名密码方式应答；如果服务商给的是 HTTP 代理端口，把协议改成 HTTP".into()
        }
        Some("residential_speaks_http") => {
            "住宅服务器回的是 HTTP 应答，这个端口是 HTTP 代理；把协议改成 HTTP 再试".into()
        }
        Some("residential_speaks_socks5") => {
            "住宅服务器回的是 SOCKS5 应答，这个端口是 SOCKS5 代理；把协议改成 SOCKS5 再试".into()
        }
        Some("residential_not_http") => "住宅服务器没有按 HTTP 代理方式应答".into(),
        Some("residential_auth_rejected") => "住宅服务器拒绝了登录".into(),
        Some("residential_connect_rejected") => "登录成功，但住宅服务器没能连到外部地址".into(),
        Some(other) => format!("检测出错（{other}）"),
        None => "没有结果".into(),
    }
}

/// 一项检查的说明。目标状态由后台的检查代码决定，措辞留在这里。
pub(crate) fn wsl_check_text(code: &str, level: &str, detail: Option<&str>) -> String {
    let failed = level != "ok";
    match (code, failed) {
        ("wsl.executable", true) => {
            "没有找到 wsl.exe；请先安装 Windows Subsystem for Linux。".into()
        }
        ("wsl.executable", false) => "找到 wsl.exe。".into(),
        ("wsl.version_supported", true) => {
            "wsl --version 不可用，可能是旧版 WSL；升级后再检查。".into()
        }
        ("wsl.version_supported", false) => "wsl --version 可用。".into(),
        ("wsl.default_version_2", true) => match detail {
            Some("1") => "默认版本是 WSL 1；新建的发行版不能作为接管目标。".into(),
            _ => "没有读到默认版本；可以先升级 WSL 再检查。".into(),
        },
        ("wsl.default_version_2", false) => "新发行版默认使用 WSL 2。".into(),
        ("wsl.no_wsl1_distribution", true) => match detail {
            Some(names) => format!("{names} 是 WSL 1，不能作为接管目标。"),
            None => "有发行版是 WSL 1，不能作为接管目标。".into(),
        },
        ("wsl.no_wsl1_distribution", false) => "所有发行版都是 WSL 2。".into(),
        (_, true) => "这项检查没有通过。".into(),
        (_, false) => "这项检查已通过。".into(),
    }
}

/// 一次 WSL 升级结果的说明。是否升级按版本前后变化判断，不解析本地化输出。
pub(crate) fn wsl_update_notice(update: &Value) -> String {
    let before = update["before"]["version"].as_str();
    let after = update["after"]["version"].as_str();
    match (before, after) {
        (Some(before), Some(after)) if update["updated"] == true => {
            format!("WSL 已升级：{before} → {after}。")
        }
        (Some(_), Some(after)) => format!("WSL 已是最新（{after}），升级命令执行成功。"),
        _ => "升级命令执行成功，但没有读到版本变化，无法确认是否已升级。".to_owned(),
    }
}

/// 打开命名管道时报「文件不存在」（Windows 错误 2）：当前用户没有后台在运行。
const DAEMON_ABSENT: &str = "ipc_unavailable: Windows error 2";

/// 关闭后台。后台只在空闲且没有环境任务时接受，否则如实返回拒绝原因；
/// 后台本来就不在运行时没有东西要关，同样算关闭成功。
fn shutdown_daemon() -> Result<Value, String> {
    if !separate_updates() {
        wsl_proxyctl::hyperv_desktop::manager::shutdown()
            .map_err(|_| "自动任务后台仍在运行，请稍后再试。".to_string())?;
    }
    match request(&json!({"command":"shutdown_daemon"})) {
        Err(error) if error == DAEMON_ABSENT => Ok(json!({"shutdown":true,"absent":true})),
        result => result,
    }
}

pub(crate) fn request(value: &Value) -> Result<Value, String> {
    let reply = transport(value)?;
    if let Some(message) = reply.get("message").and_then(Value::as_str)
        && let Some(code) = reply.get("code").and_then(Value::as_str)
    {
        return Err(humanize_code(code, message));
    }
    Ok(reply)
}

/// 等后台环境任务结束，返回和以前同步执行时一样的结果。通信偶尔失败时重试，
/// 任务本身失败才结束；后台一直连不上约 30 秒后放弃（后台可能已退出）。
fn wait_environment_job(started: Value) -> Result<Value, String> {
    // 带 job 的回复只表示「已开始」或「进行中」，结果只能从 environment_job 取。
    if started.get("job").is_none() {
        return Ok(started);
    }
    let mut transport_failures = 0;
    loop {
        std::thread::sleep(std::time::Duration::from_secs(1));
        match transport(&json!({"command":"environment_job"})) {
            Err(error) => {
                transport_failures += 1;
                if transport_failures >= 30 {
                    return Err(error);
                }
            }
            Ok(reply) => {
                transport_failures = 0;
                if reply.get("job").is_some() {
                    continue;
                }
                if let (Some(code), Some(message)) =
                    (reply["code"].as_str(), reply["message"].as_str())
                {
                    return Err(humanize_code(code, message));
                }
                return Ok(reply);
            }
        }
    }
}

/// A status refresh has a dedicated worker. The small target pool leaves
/// room on the pipe server for status and ordinary desktop requests.
pub(crate) struct Jobs {
    ordinary: Sender<Job>,
    environment: Sender<Job>,
    latest_detail: std::sync::Arc<std::sync::atomic::AtomicU64>,
    targets: Sender<Job>,
    status: Sender<Job>,
}

impl Jobs {
    pub(crate) fn send(&self, job: Job) -> Result<(), ()> {
        let worker = if job.kind == Kind::Status {
            &self.status
        } else if job.kind.background_environment() {
            &self.environment
        } else if job.kind == Kind::EnvironmentView {
            self.latest_detail
                .store(job.epoch, std::sync::atomic::Ordering::Release);
            &self.ordinary
        } else if job.kind.per_target() || matches!(job.kind, Kind::Preflight | Kind::Abandon) {
            &self.targets
        } else {
            &self.ordinary
        };
        worker.send(job).map_err(drop)
    }
}

fn pool(
    count: usize,
    replies: &Sender<Reply>,
    execute: impl Fn(Job) -> Reply + Clone + Send + 'static,
) -> Sender<Job> {
    let (tx, rx) = mpsc::channel();
    let rx = std::sync::Arc::new(std::sync::Mutex::new(rx));
    for _ in 0..count {
        let rx = rx.clone();
        let execute = execute.clone();
        let replies = replies.clone();
        std::thread::spawn(move || {
            loop {
                let job = rx.lock().unwrap_or_else(|e| e.into_inner()).recv();
                let Ok(job) = job else { break };
                if replies.send(execute(job)).is_err() {
                    break;
                }
            }
        });
    }
    tx
}

pub(crate) fn worker() -> (Jobs, Receiver<Reply>) {
    worker_with(execute)
}

const TARGET_WORKERS: usize = 4;

fn worker_with(execute: impl Fn(Job) -> Reply + Clone + Send + 'static) -> (Jobs, Receiver<Reply>) {
    let (replies, receive) = mpsc::channel();
    let latest_detail = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    let latest = latest_detail.clone();
    let read = execute.clone();
    let jobs = Jobs {
        environment: pool(1, &replies, execute.clone()),
        latest_detail,
        // 上一次读取可能还在唤醒发行版。允许新选择先返回，跳过队列里已经过时的请求。
        // 2 个普通请求、4 个按目标执行的请求、1 个管理任务和 1 个状态请求，共 8 个管道实例。
        ordinary: pool(2, &replies, move |job| {
            if job.kind == Kind::EnvironmentView
                && job.epoch != latest.load(std::sync::atomic::Ordering::Acquire)
            {
                return Reply {
                    kind: job.kind,
                    epoch: job.epoch,
                    result: Ok(Value::Null),
                    status: None,
                };
            }
            read(job)
        }),
        targets: pool(TARGET_WORKERS, &replies, execute.clone()),
        status: pool(1, &replies, execute),
    };
    (jobs, receive)
}

/// 新建环境的保存不排进界面的全局保存队列，因而不会被同时进行的停止、放弃或切换环境打断。
fn save_created_environment(
    expected_name: &str,
    value: &mut Value,
    residential: Value,
    save: impl FnOnce(&Value) -> Result<Value, String>,
) -> Result<(), String> {
    if !value["environment"]["name"]
        .as_str()
        .is_some_and(|name| name.eq_ignore_ascii_case(expected_name))
    {
        return Err(
            "后台返回的环境名与新建请求不符，未保存住宅代理。请在列表自动更新后确认。".into(),
        );
    }
    let Some(id) = value["environment"]["id"]
        .as_str()
        .filter(|id| !id.is_empty())
    else {
        return Err("后台未返回新建环境的 ID，未保存住宅代理。请在列表自动更新后确认。".into());
    };
    let request = super::drafts::environment_save_request(id, residential, None, &Value::Null);
    if let Ok(record) = save(&request)
        && let Some(rows) = record["environments"].as_array()
        && let Some(row) = super::drafts::environment_row(rows, id)
    {
        value["saved_environment"] = row.clone();
    }
    Ok(())
}

fn execute(job: Job) -> Reply {
    let result = if job.kind == Kind::Bootstrap {
        let connected = connect();
        connected.and_then(|()| {
            // 读日志失败不影响连接后台，但要把原因带回去，日志页和首页时间线显示读取失败，
            // 而不是「暂无记录」。
            let logs = request(&json!({"command":"runtime_logs","limit":500})).unwrap_or_else(
                |error| json!({"logs":[],"total":0,"has_more":false,"error":error}),
            );
            let mut bootstrap = json!({});
            bootstrap["distributions"] = request(&json!({"command":"list"}))?;
            bootstrap["profile"] = request(&json!({"command":"profile_get"}))?;
            bootstrap["status"] = request(&json!({"command":"status"}))?;
            bootstrap["logs"] = logs;
            Ok(bootstrap)
        })
    } else if job.kind == Kind::Shutdown {
        shutdown_daemon()
    } else {
        request(&job.request)
    };
    let mut result = if job.kind.environment_job() {
        result.and_then(wait_environment_job)
    } else {
        result
    };
    if job.kind == Kind::EnvironmentCreate
        && let (Ok(value), Some(residential)) = (&mut result, job.create_residential)
        && let Err(error) = save_created_environment(
            job.request["name"].as_str().unwrap_or_default(),
            value,
            residential,
            request,
        )
    {
        result = Err(error);
    }
    // A failed mutation may still have advanced recovery state. Never replay it.
    let status = (job.kind.mutation() && !job.kind.background_environment())
        .then(|| request(&json!({"command":"status"})));
    Reply {
        kind: job.kind,
        epoch: job.epoch,
        result,
        status,
    }
}

/// Key each operation by normalized GUID and correlate out-of-order replies
/// with the epoch assigned on submission.
#[derive(Default)]
pub(crate) struct TargetOperations(std::collections::BTreeMap<String, (Kind, u64)>);

impl TargetOperations {
    pub(crate) fn active(&self) -> bool {
        !self.0.is_empty()
    }

    pub(crate) fn preflighting(&self) -> bool {
        self.0.values().any(|(kind, _)| *kind == Kind::Preflight)
    }

    pub(crate) fn kind(&self, target: &str) -> Option<Kind> {
        self.0
            .get(&super::actions::record_scope(target))
            .map(|v| v.0)
    }

    pub(crate) fn begin(&mut self, target: &str, kind: Kind, epoch: u64) -> bool {
        let scope = super::actions::record_scope(target);
        if self.0.contains_key(&scope) {
            return false;
        }
        self.0.insert(scope, (kind, epoch));
        true
    }

    pub(crate) fn finish(&mut self, kind: Kind, epoch: u64) -> Option<String> {
        let scope = self
            .0
            .iter()
            .find(|(_, op)| **op == (kind, epoch))?
            .0
            .clone();
        self.0.remove(&scope);
        Some(scope)
    }
}

pub(crate) fn target_status(mut status: Value, scope: &str) -> Result<Value, String> {
    status
        .get_mut("sessions")
        .and_then(Value::as_array_mut)
        .and_then(|rows| rows.iter_mut().find(|row| row["scope"] == scope))
        .map(Value::take)
        .ok_or_else(|| "后台未返回这个环境的状态".to_owned())
}

#[cfg(test)]
mod tests {
    use super::Kind;
    use super::{
        KERNEL_RELEASE_UNVERIFIED, PIPE_BUSY, blocker_text, humanize_error, kernel_gap,
        kernel_prepare_notice, kernel_release_notice, offer_kernel_prepare, preflight_failure,
        residential_probe_badge, residential_stage_text, wsl_check_text, wsl_platform_badge,
        wsl_update_notice,
    };
    use serde_json::json;

    #[test]
    fn target_replies_are_matched_by_epoch_and_only_update_their_own_session() {
        let mut ops = super::TargetOperations::default();
        assert!(ops.begin("{FIRST}", Kind::Start, 5));
        assert!(!ops.begin("first", Kind::Stop, 6));
        assert!(ops.begin("second", Kind::Start, 7));
        assert!(ops.kind("FIRST") == Some(Kind::Start));
        assert!(ops.finish(Kind::Stop, 5).is_none());
        assert_eq!(ops.finish(Kind::Start, 7).as_deref(), Some("second"));
        let scope = ops.finish(Kind::Start, 5).unwrap();
        assert!(!ops.active());
        let old = json!({"sessions":[{"scope":"first","operation_generation":10},
                                    {"scope":"second","operation_generation":2}]});
        let row = super::target_status(old, &scope).unwrap();
        assert_eq!(row["operation_generation"], 10);
        assert_eq!(row["scope"], "first");
        assert!(super::target_status(json!({"sessions":[]}), &scope).is_err());
    }

    #[test]
    fn only_the_latest_detail_for_the_selected_environment_can_finish() {
        let mut requests = super::DetailRequests::default();
        let old = requests.begin("Alpha");
        let other = requests.begin("Beta");
        let latest = requests.begin("Alpha");
        assert!(!requests.finish(old, Some("Alpha")));
        assert!(!requests.finish(other, Some("Alpha")));
        assert!(requests.loading());
        assert!(requests.finish(latest, Some("Alpha")));
        assert!(!requests.loading());
        let cancelled = requests.begin("Beta");
        requests.cancel();
        assert!(!requests.finish(cancelled, Some("Beta")));
        let removed = requests.begin("Beta");
        assert!(!requests.finish(removed, None));
        assert!(!requests.loading());
    }

    #[test]
    fn creation_saves_only_the_new_environments_row_and_never_retries_creation() {
        let created = json!({"environment":{"id":"{NEW}","name":"Alpha"}});
        let mut result = created.clone();
        super::save_created_environment("Alpha", &mut result, json!({"port":1234}), |request| {
            assert_eq!(request["command"], "environment_residential_save");
            assert_eq!(request["distro_id"], "{NEW}");
            assert_eq!(request["residential"]["port"], 1234);
            assert!(request["expected_revision"].is_null());
            Ok(
                json!({"environments":[{"distro_id":"{OTHER}"},{"distro_id":"{new}","ingress_port":43531}]}),
            )
        }).unwrap();
        assert_eq!(result["saved_environment"]["ingress_port"], 43531);
        assert!(result.get("environments").is_none());
        let mut failed = created.clone();
        super::save_created_environment("Alpha", &mut failed, json!({}), |_| {
            Err("save failed".into())
        })
        .unwrap();
        assert_eq!(failed, created);
        for mut unrelated in [
            json!({"environment":{"name":"Alpha"}}),
            json!({"environment":{"name":"Other","id":"{OTHER}"}}),
        ] {
            assert!(
                super::save_created_environment("Alpha", &mut unrelated, json!({}), |_| {
                    panic!("unrelated or incomplete result")
                })
                .is_err()
            );
        }
    }

    #[test]
    fn preflight_and_environment_progress_survive_a_stop_elsewhere() {
        let mut ops = super::TargetOperations::default();
        assert!(ops.begin("alpha", Kind::Preflight, 3));
        assert!(!ops.begin("ALPHA", Kind::Stop, 4));
        assert!(ops.begin("beta", Kind::Stop, 4));
        assert!(ops.finish(Kind::Stop, 4).is_some());
        assert!(ops.preflighting());
        assert!(ops.finish(Kind::Preflight, 3).is_some());
        assert!(!ops.preflighting());
        let mut request = json!({"name":"Alpha","install_path":"root","install_zsh":true});
        let task = super::EnvironmentTask::new(Kind::EnvironmentCreate, 5, &request);
        request["name"] = json!("Beta");
        assert!(task.matches("alpha"));
        assert!(!task.matches(request["name"].as_str().unwrap()));
        assert!(task.zsh && !task.chrome && !task.chinese);
        assert_eq!(task.install.as_deref(), Some("root"));
        assert!(!Kind::WslUpdate.background_environment());
    }

    #[test]
    fn background_tasks_and_detail_reads_leave_other_workers_available() {
        use std::sync::{Arc, Mutex, mpsc};
        use std::time::Duration;
        let (entered, started) = mpsc::channel();
        let (release, wait) = mpsc::channel();
        let wait = Arc::new(Mutex::new(wait));
        let timeout = Duration::from_secs(3);
        let (jobs, replies) = super::worker_with(move |job| {
            if job.epoch <= 2 {
                entered.send(job.epoch).unwrap();
                wait.lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(8))
                    .unwrap();
            }
            super::Reply {
                kind: job.kind,
                epoch: job.epoch,
                result: Ok(job.request),
                status: None,
            }
        });
        let send = |kind, epoch| {
            jobs.send(super::Job {
                kind,
                epoch,
                request: json!({"epoch":epoch}),
                create_residential: None,
            })
            .unwrap()
        };
        send(Kind::EnvironmentBackup, 1);
        assert_eq!(started.recv_timeout(timeout).unwrap(), 1);
        send(Kind::EnvironmentView, 2);
        assert_eq!(started.recv_timeout(timeout).unwrap(), 2);
        for (i, kind) in [
            Kind::EnvironmentView,
            Kind::Status,
            Kind::Stop,
            Kind::Abandon,
            Kind::Logs,
        ]
        .into_iter()
        .enumerate()
        {
            let epoch = 3 + i as u64;
            send(kind, epoch);
            let reply = replies.recv_timeout(timeout).unwrap();
            assert_eq!(reply.result.unwrap()["epoch"], epoch);
        }
        release.send(()).unwrap();
        release.send(()).unwrap();
        let mut finished = [
            replies.recv_timeout(timeout).unwrap().epoch,
            replies.recv_timeout(timeout).unwrap().epoch,
        ];
        finished.sort();
        assert_eq!(finished, [1, 2]);
    }

    #[test]
    fn another_target_and_status_finish_before_a_stalled_request() {
        use std::sync::{Arc, Mutex, mpsc};
        use std::time::Duration;
        let (entered, started) = mpsc::channel();
        let (release, wait) = mpsc::channel();
        let wait = Arc::new(Mutex::new(wait));
        let (worker, replies) = super::worker_with(move |job| {
            if job.epoch == 1 {
                entered.send(()).unwrap();
                wait.lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap();
            }
            super::Reply {
                kind: job.kind,
                epoch: job.epoch,
                result: Ok(job.request),
                status: None,
            }
        });
        let send = |kind, epoch| {
            worker
                .send(super::Job {
                    kind,
                    epoch,
                    create_residential: None,
                    request: json!({}),
                })
                .unwrap()
        };
        send(Kind::Start, 1);
        started.recv_timeout(Duration::from_secs(2)).unwrap();
        send(Kind::Stop, 2);
        send(Kind::Status, 3);
        let next = || replies.recv_timeout(Duration::from_secs(2)).unwrap().epoch;
        let mut done = [next(), next()];
        done.sort();
        assert_eq!(done, [2, 3]);
        release.send(()).unwrap();
        assert_eq!(next(), 1);
    }

    #[test]
    fn saturated_target_workers_leave_polls_responsive_and_drain_after_failures() {
        use super::{Job, Reply, TARGET_WORKERS, TargetOperations, worker_with};
        use std::sync::{Arc, Mutex, mpsc};
        use std::time::Duration;
        let timeout = Duration::from_secs(5);
        let (entered, started) = mpsc::channel();
        let (release, gate) = mpsc::channel();
        let gate = Arc::new(Mutex::new(gate));
        let (jobs, replies) = worker_with(move |job| {
            let result = if job.kind == Kind::Start {
                entered.send(()).unwrap();
                gate.lock().unwrap().recv_timeout(timeout).unwrap();
                Err("start failed".to_owned())
            } else {
                Ok(job.request)
            };
            Reply {
                kind: job.kind,
                epoch: job.epoch,
                result,
                status: None,
            }
        });
        let send = |kind, epoch| {
            jobs.send(Job {
                kind,
                epoch,
                create_residential: None,
                request: json!({"target":format!("env-{epoch}")}),
            })
            .unwrap()
        };
        let mut pending = TargetOperations::default();
        let count = TARGET_WORKERS as u64;
        for epoch in 1..=count {
            assert!(pending.begin(&format!("env-{epoch}"), Kind::Start, epoch));
            send(Kind::Start, epoch);
        }
        for _ in 0..count {
            started.recv_timeout(timeout).unwrap();
        }
        send(Kind::Stop, count + 1);
        for epoch in count + 2..count + 34 {
            send(Kind::Status, epoch);
            let reply = replies.recv_timeout(timeout).unwrap();
            assert!(reply.kind == Kind::Status && reply.epoch == epoch);
        }
        for _ in 0..count {
            release.send(()).unwrap();
        }
        let mut stopped = 0;
        for _ in 0..=count {
            let reply = replies.recv_timeout(timeout).unwrap();
            if reply.kind == Kind::Stop {
                assert!(reply.result.is_ok());
                stopped += 1;
            } else {
                assert!(reply.result.is_err());
                assert_eq!(
                    pending.finish(reply.kind, reply.epoch),
                    Some(format!("env-{}", reply.epoch))
                );
            }
        }
        assert_eq!(stopped, 1);
        assert!(!pending.active());
        drop(jobs);
        assert!(matches!(
            replies.recv_timeout(timeout),
            Err(mpsc::RecvTimeoutError::Disconnected)
        ));
    }

    #[test]
    fn offers_kernel_preparation_only_once_for_a_start() {
        // The blockers an actual cold Target produced on 2026-11-24.
        let gap: Vec<String> = [
            "capability.kernel.module.xt_cgroup.unverified",
            "capability.kernel.module.ip6table_nat.unverified",
            "capability.kernel.matches_v4.cgroup.unverified",
            "capability.kernel.matches_v6.cgroup.unverified",
            "capability.kernel.targets_v6.DNAT.unverified",
            "capability.kernel.tables_v6.nat.unverified",
            "baseline.ip6tables_legacy.unavailable",
        ]
        .iter()
        .map(|code| (*code).to_owned())
        .collect();
        assert!(offer_kernel_prepare(Some(Kind::Start), false, &gap));
        assert!(!offer_kernel_prepare(Some(Kind::Start), true, &gap));
        assert!(!offer_kernel_prepare(Some(Kind::Stop), false, &gap));
        assert!(!offer_kernel_prepare(None, false, &gap));
        assert!(!offer_kernel_prepare(
            Some(Kind::Start),
            false,
            &["host_port_unavailable".to_owned()]
        ));
    }

    #[test]
    fn an_old_kernel_gets_its_own_notice_and_no_kernel_preparation() {
        let blockers = vec![KERNEL_RELEASE_UNVERIFIED.to_string()];
        assert!(
            kernel_release_notice(&blockers)
                .unwrap()
                .contains("WSL 平台")
        );
        assert!(!kernel_gap(&blockers));
        let both = vec![
            KERNEL_RELEASE_UNVERIFIED.to_string(),
            "capability.kernel.module.xt_cgroup.unverified".to_string(),
        ];
        assert!(!offer_kernel_prepare(Some(Kind::Start), false, &both));
        assert!(offer_kernel_prepare(Some(Kind::Start), false, &both[1..]));
        assert_eq!(
            kernel_release_notice(&["capability.kernel.module.xt_cgroup.unverified".into()]),
            None
        );
    }

    #[test]
    fn recognizes_kernel_capability_blockers() {
        assert!(kernel_gap(&[
            "capability.kernel.module.xt_cgroup.unverified".into()
        ]));
        assert!(kernel_gap(
            &["baseline.ip6tables_legacy.unavailable".into()]
        ));
        assert!(kernel_gap(&["baseline.iptables_legacy.unavailable".into()]));
        assert!(!kernel_gap(&[
            "identity.pid_namespace_unverified".into(),
            "host_port_unavailable".into()
        ]));
        assert!(!kernel_gap(&[]));
    }

    #[test]
    fn nft_compat_offers_preparation_once_and_a_failure_never_claims_readiness() {
        let gap = [super::NFT_COMPAT_UNVERIFIED.to_owned()];
        assert!(offer_kernel_prepare(Some(Kind::Start), false, &gap));
        assert!(!offer_kernel_prepare(Some(Kind::Start), true, &gap));
        assert!(preflight_failure(&gap, None).contains("nft_compat"));
        for report in [
            json!({"preparation":{"ok":true, "modules_failed":[{"module":"nft_compat","reason":"not_available"}]}, "blockers":[]}),
            json!({"preparation":{"ok":true, "modules_failed":[]}, "blockers":gap}),
        ] {
            let (message, error) = kernel_prepare_notice(&report);
            assert!(error && message.contains("nft_compat"), "{message}");
            assert!(
                !message.contains("已就绪") && !message.contains("可以启动"),
                "{message}"
            );
        }
    }

    #[test]
    fn summarizes_kernel_preparation_and_keeps_failures_visible() {
        let ready = json!({
            "preparation": {
                "ok": true,
                "modules_added": ["xt_cgroup"],
                "modules_failed": [],
                "tables": {"added": {"v4": ["filter"], "v6": ["filter", "nat"]}},
                "autoload": {"written": true, "error": null},
                "boot_unit": {"written": true, "enabled": true, "error": null}
            },
            "blockers": [],
            "inspection_error": null
        });
        let (message, error) = kernel_prepare_notice(&ready);
        assert!(message.contains("新增 1 个模块、3 个空表"), "{message}");
        assert!(message.contains("已设置开机自动加载"), "{message}");
        assert!(message.contains("可以"), "{message}");
        assert!(!error);

        let autoload_failed = json!({
            "preparation": {
                "ok": true,
                "modules_added": ["xt_cgroup"],
                "modules_failed": [],
                "tables": {"added": {"v4": [], "v6": []}},
                "autoload": {"written": false, "error": "PermissionError: denied"}
            },
            "blockers": [],
            "inspection_error": null
        });
        let (message, error) = kernel_prepare_notice(&autoload_failed);
        assert!(message.contains("开机自动加载配置写入失败"), "{message}");
        assert!(error);

        let incomplete = json!({
            "preparation": {
                "ok": true,
                "modules_added": [],
                "modules_failed": [{"module": "xt_cgroup", "reason": "not_available"}],
                "tables": {"added": {"v4": [], "v6": []}}
            },
            "blockers": ["capability.kernel.module.xt_cgroup.unverified"],
            "inspection_error": null
        });
        let (message, error) = kernel_prepare_notice(&incomplete);
        assert!(message.contains("1 个模块不可用"), "{message}");
        assert!(message.contains("仍有 1 项检查没通过"), "{message}");
        assert!(error);

        let unrecorded = json!({
            "preparation": {
                "ok": true,
                "modules_added": [],
                "modules_failed": [],
                "tables": {"added": {"v4": [], "v6": []}}
            },
            "record_error": "kernel_env_record_rename: denied",
            "blockers": [],
            "inspection_error": null
        });
        let (message, error) = kernel_prepare_notice(&unrecorded);
        assert!(message.contains("准备记录写入失败"), "{message}");
        assert!(error);

        let refused = json!({
            "preparation": {"ok": false, "error": "root_required"},
            "blockers": [],
            "inspection_error": null
        });
        let (message, error) = kernel_prepare_notice(&refused);
        assert_eq!(
            message,
            "内核环境准备失败，请确认目标发行版能启动，并且带有内核模块。"
        );
        assert!(error);
    }

    #[test]
    fn translates_kernel_preparation_errors_for_the_ui() {
        assert_eq!(
            humanize_error("kernel_prepare_requires_idle"),
            "请先停止接管并恢复直连，再准备内核环境。"
        );
        assert_eq!(
            humanize_error("kernel_prepare_failed: Target"),
            "内核环境准备失败，请确认目标发行版能启动，并且带有内核模块。"
        );
    }

    #[test]
    fn translates_nftables_install_errors_for_the_ui() {
        assert!(humanize_error("nftables_install_requires_apt").contains("没有 apt"));
        let failed =
            humanize_error("nftables_install_failed: E: Unable to locate package nftables");
        assert!(
            failed.contains("E: Unable to locate package nftables"),
            "{failed}"
        );
        assert!(failed.contains("sudo apt install nftables"), "{failed}");
        assert!(humanize_error("nftables_install_requires_idle").contains("先停止这个环境的接管"));
    }

    #[test]
    fn explains_timezone_command_conflicts_and_failed_restart_checks() {
        for (detail, expected) in [
            ("timezone_apply_failed: timezone_command_conflict", "未覆盖"),
            (
                "timezone_apply_failed: timezone_windows_mapping_missing",
                "Windows 时区",
            ),
            ("timezone_verify_failed: timezone_command_shadowed", "PATH"),
        ] {
            let text = super::humanize_code("timezone_sync_failed", detail);
            assert!(
                text.contains(expected) && text.contains("接管没有启动"),
                "{text}"
            );
        }
    }

    #[test]
    fn translates_environment_errors_for_the_ui() {
        assert_eq!(
            humanize_error("desktop_request_failed · environment_install_dir_exists"),
            "实际环境目录已经存在，请换一个父目录或环境名称。"
        );
        assert_eq!(
            humanize_error("environment_distribution_download_failed:wsl_exit_failed: denied"),
            "下载发行版失败，请检查网络和 WSL 状态后重试。"
        );
    }

    #[test]
    fn asks_for_a_wsl_update_when_install_arguments_are_rejected() {
        assert_eq!(
            humanize_error(
                "desktop_request_failed · environment_wsl_update_required:wsl_exit_failed: 1: Invalid command line argument: --location;environment_import_rolled_back"
            ),
            "当前 WSL 版本不支持按名称和位置安装发行版，请在 Windows 终端运行 wsl --update 后重试。"
        );
    }

    #[test]
    fn explains_blocked_udp_from_ipv4_and_ipv6_flow_errors() {
        let expected = super::UDP_CHAIN_UNAVAILABLE;
        assert_eq!(
            humanize_error(
                "udp_chain_unavailable: chained UDP failed its readiness probe; application UDP, whitelisted or not, is refused until the next start or switch"
            ),
            expected
        );
        assert_eq!(
            humanize_error(
                "IPv6 UDP chain setup failed: udp_chain_unavailable: chained UDP failed its readiness probe"
            ),
            expected
        );
    }

    #[test]
    fn explains_a_full_tcp_connection_table_with_its_actual_limit() {
        let message = humanize_error(
            "tcp_capacity_reached: 512 concurrent TCP connections in use; new connection closed",
        );
        assert!(
            message.starts_with("并发 TCP 连接已满（上限 512 条）"),
            "{message}"
        );
        assert!(humanize_error("tcp_capacity_reached").starts_with("并发 TCP 连接已满，"));
    }

    #[test]
    fn an_ipv6_target_with_domain_rules_points_to_the_rules_page() {
        assert!(
            humanize_error("controller_error · ipv6_domain_allowlist_unsupported")
                .contains("规则页清空")
        );
    }

    #[test]
    fn dns_alias_ledger_states_point_to_the_fix() {
        assert!(
            humanize_error("dns_alias_space_exhausted: the durable DNS alias range is used up")
                .contains("重置 DNS 别名")
        );
        assert!(
            humanize_error("dns_alias_session_full: this takeover has used all of its DNS aliases")
                .contains("重新启动")
        );
    }

    #[test]
    fn explains_why_the_daemon_refused_to_shut_down() {
        assert_eq!(
            humanize_error("desktop_request_failed · stop_and_restore_before_daemon_shutdown"),
            "后台仍在接管或需要恢复，不能关闭；请先停止并恢复直连。"
        );
        assert_eq!(
            humanize_error("environment_job_running · environment_create is still running for Dev"),
            "后台正在执行环境操作，请等它完成后再试。"
        );
    }

    #[test]
    fn translates_app_launch_failures_for_the_ui() {
        assert_eq!(
            humanize_error("desktop_request_failed · environment_app_exited:3"),
            "应用刚启动就退出了（退出码 3）。"
        );
        assert_eq!(
            humanize_error("desktop_request_failed · environment_app_command_missing"),
            "环境里找不到这个应用的程序（可能已卸载），请重新读取应用列表。"
        );
        assert_eq!(
            humanize_error(
                "desktop_request_failed · environment_apps_failed:wsl_exit_failed: exit code: 1: boom"
            ),
            "在环境里读取应用列表失败，请确认发行版能正常启动。"
        );
    }

    #[test]
    fn names_the_page_field_and_entry_a_saved_policy_was_refused_for() {
        assert_eq!(
            humanize_error(
                "desktop_request_failed · direct_ips: invalid direct IP CIDR prefix: \"10.0.0.1/33\""
            ),
            "规则页「IPv4 / CIDR」填写有误：\"10.0.0.1/33\"。"
        );
        assert_eq!(
            humanize_error(
                "direct_suffixes: policy domain must be an ASCII DNS hostname: \"bad name\""
            ),
            "规则页「域名后缀」填写有误：\"bad name\"。"
        );
        assert_eq!(
            humanize_error(
                "desktop_request_failed · direct_dns_upstream must be a literal public IPv4:port or null"
            ),
            "设置页「国内 DoH 上游 IPv4:端口」填写有误。需要是公网 IPv4 和端口；留空即关闭。"
        );
        assert_eq!(
            humanize_error("dns_upstream must be a literal unicast IPv4:port"),
            "设置页「DoH 上游 IPv4:端口」填写有误。"
        );
        assert_eq!(
            humanize_error("credential ip must be an IPv4 address or a host name"),
            "环境页住宅代理的「服务器地址」填写有误。填 IPv4 或域名，不带 http:// 和端口。"
        );
        // A code that merely starts with a field name is not a field error.
        assert!(!humanize_error("first_hop_unreachable").contains("填写有误"));
    }

    #[test]
    fn explains_a_start_that_could_not_read_the_targets_docker_networks() {
        assert!(
            humanize_error(
                "controller_error · managed_install_unverified:container_networks_unavailable:docker_networks_unavailable; ingress_stop:None"
            )
            .starts_with("目标里的 Docker 网络无法读取，接管已进入断网恢复")
        );
        assert!(
            humanize_error(
                "managed_install_unverified:container_networks_unavailable:docker_networks_unavailable"
            )
            .contains("不能证明容器流量仍受住宅代理保护")
        );
        assert!(
            humanize_error("managed_install_unverified:install:wsl_exit_failed")
                .starts_with("接管规则安装结果未确认")
        );
    }

    #[test]
    fn explains_an_elevated_controller_the_window_cannot_reach() {
        assert!(
            humanize_error("ipc_unavailable: Windows error 5")
                .starts_with("后台正以管理员身份运行")
        );
        // A missing controller is still told apart (`DAEMON_ABSENT`).
        assert!(!humanize_error("ipc_unavailable: Windows error 2").contains("管理员"));
    }

    #[test]
    fn explains_a_controller_busy_with_another_request() {
        // `report()` formats `WaitNamedPipeW`'s ERROR_SEM_TIMEOUT and `open_pipe`'s own
        // deadline error like this.
        for error in [
            "ipc_unavailable: Windows error 121",
            "ipc_unavailable: ipc_timeout",
        ] {
            assert_eq!(humanize_error(error), PIPE_BUSY, "{error}");
        }
        assert!(PIPE_BUSY.starts_with("后台正在处理另一个操作"));
        // The other pipe errors keep their own explanations.
        for error in [
            "ipc_unavailable: Windows error 2",
            "ipc_unavailable: Windows error 5",
            "ipc_untrusted_server: Windows error 121",
        ] {
            assert_ne!(humanize_error(error), PIPE_BUSY, "{error}");
        }
    }

    #[test]
    fn hides_unrecognized_internal_error_details_but_keeps_the_code() {
        assert_eq!(
            humanize_error("transition_commit: os error 5"),
            "操作失败（错误码 transition_commit），请检查当前状态后重试；需要时可到连接页导出诊断。"
        );
    }

    #[test]
    fn a_probe_that_did_not_run_says_which_step_failed() {
        let message =
            humanize_error("probe_failed: Test-Alpha: wsl_exit_failed: exit status: 1: boom");
        assert!(
            message.contains("wsl.exe 运行检查脚本时报错退出"),
            "{message}"
        );
        assert!(message.contains("exit status: 1: boom"), "{message}");
        let message = humanize_error(
            "desktop_request_failed · probe_failed: Test-Alpha: wsl_deadline_exceeded",
        );
        assert!(message.contains("没有返回"), "{message}");
        let long = format!(
            "probe_failed: Test-Alpha: wsl_exit_failed: {}",
            "x".repeat(400)
        );
        assert!(humanize_error(&long).contains('…'));
    }

    #[test]
    fn says_the_backend_is_not_running() {
        assert!(humanize_error("ipc_unavailable: Windows error 2").starts_with("后台没有在运行。"));
    }

    #[test]
    fn explains_preflight_blockers_in_chinese() {
        assert_eq!(
            preflight_failure(
                &["host_port_unavailable".into(), "tooling.nft_missing".into()],
                None
            ),
            "预检未通过：这个环境的入口端口在 Windows 上被别的程序占用：关闭占用它的程序后重试；目标里没有 nft 命令：请在目标里安装 nftables 包。"
        );
        assert!(
            blocker_text("capability.kernel.module.nf_nat.unverified").contains("WSL 内核缺少")
        );
        assert_eq!(
            blocker_text("something.new"),
            "未知检查项（something.new）：可到连接页导出诊断"
        );
        assert_eq!(preflight_failure(&[], None), "预检未通过，请检查当前环境。");
        assert!(
            preflight_failure(&["host_port_unavailable".into()], Some(43531))
                .contains("入口端口 43531 在 Windows 上被别的程序占用")
        );
    }

    #[test]
    fn explains_recovery_required_readiness_failures_without_raw_details() {
        assert_eq!(
            humanize_error(
                "controller_error:managed_readiness_failed:target_https_probe_failed; forwarding:{\"last_error\":\"secret\"}"
            ),
            "目标 HTTPS 健康探测失败，当前状态需要恢复；请先停止并恢复直连后重试。"
        );
    }

    #[test]
    fn residential_probe_badge_follows_the_latest_result_and_saved_settings() {
        assert_eq!(
            residential_probe_badge(None, false, None, false).0,
            "尚未检测"
        );
        assert_eq!(residential_probe_badge(None, true, None, false).0, "检测中");
        assert_eq!(
            residential_probe_badge(None, false, Some("后台离线"), false).0,
            "检测失败"
        );
        let report = |verdict: &str| json!({"verdict": verdict});
        assert_eq!(
            residential_probe_badge(Some(&report("needs_first_hop")), false, None, false),
            ("需要宿主 SOCKS5", "ok")
        );
        assert_eq!(
            residential_probe_badge(Some(&report("direct_only")), false, None, false).1,
            "warning"
        );
        assert_eq!(
            residential_probe_badge(Some(&report("credential_rejected")), false, None, false).1,
            "failed"
        );
        // 检测之后又保存过设置，旧结论不能再当成当前配置的结果。
        assert_eq!(
            residential_probe_badge(Some(&report("both")), false, None, true).0,
            "设置已改，需重新检测"
        );
        assert_eq!(
            residential_stage_text(&json!({"ok": false, "stage": "first_hop_unreachable"})),
            "连不上宿主 SOCKS5"
        );
        assert_eq!(
            residential_stage_text(&json!({"ok": true})),
            "能连上，登录和转发都成功"
        );
    }

    #[test]
    fn wsl_platform_badge_follows_the_latest_check() {
        assert_eq!(wsl_platform_badge(None, false, None).0, "尚未检查");
        assert_eq!(wsl_platform_badge(None, true, None).0, "检查中");
        assert_eq!(
            wsl_platform_badge(None, false, Some("后台离线")).0,
            "检查失败"
        );
        let blocked = json!({"blockers": ["wsl.executable"], "warnings": []});
        assert_eq!(
            wsl_platform_badge(Some(&blocked), false, None).0,
            "需要处理"
        );
        let warned = json!({"blockers": [], "warnings": ["wsl.default_version_2"]});
        assert_eq!(wsl_platform_badge(Some(&warned), false, None).0, "有提醒");
        let ready = json!({"blockers": [], "warnings": []});
        assert_eq!(wsl_platform_badge(Some(&ready), false, None).0, "正常");
    }

    #[test]
    fn wsl_check_text_matches_each_reported_state() {
        assert!(wsl_check_text("wsl.version_supported", "blocker", None).contains("旧版 WSL"));
        assert!(wsl_check_text("wsl.version_supported", "ok", None).contains("可用"));
        assert!(wsl_check_text("wsl.default_version_2", "warning", Some("1")).contains("WSL 1"));
        assert!(wsl_check_text("wsl.default_version_2", "warning", None).contains("没有读到"));
        assert!(
            wsl_check_text("wsl.no_wsl1_distribution", "warning", Some("Legacy"))
                .contains("Legacy")
        );
        assert!(wsl_check_text("wsl.no_wsl1_distribution", "ok", None).contains("都是 WSL 2"));
        assert_eq!(
            wsl_check_text("wsl.unknown", "blocker", None),
            "这项检查没有通过。"
        );
    }

    #[test]
    fn wsl_update_notice_reports_only_measured_changes() {
        let upgraded =
            json!({"before":{"version":"3.0.5.0"},"after":{"version":"3.0.6.0"},"updated":true});
        assert!(wsl_update_notice(&upgraded).contains("3.0.5.0 → 3.0.6.0"));
        let current =
            json!({"before":{"version":"3.0.5.0"},"after":{"version":"3.0.5.0"},"updated":false});
        assert!(wsl_update_notice(&current).contains("已是最新"));
        let unread = json!({"before":{"version":null},"after":{"version":null},"updated":false});
        assert!(wsl_update_notice(&unread).contains("无法确认"));
    }

    #[test]
    fn keeps_the_wsl_update_command_output_and_adds_the_fix() {
        let message = humanize_error(
            "desktop_request_failed · wsl_update_command_failed: wsl_exit_failed: exit code: 0xffffffff: 正在检查更新。已禁止(403)。",
        );
        assert!(message.starts_with("升级 WSL 失败："), "{message}");
        assert!(message.contains("已禁止(403)"), "{message}");
        assert!(message.contains("管理员"), "{message}");
        assert!(message.contains("--web-download"), "{message}");
    }
}
