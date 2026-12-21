//! 持有 GPUI 视图的运行时状态；字段只服务于桌面控制台内部模块。

use std::sync::mpsc::Receiver;
use std::time::Instant;

use gpui_kit::base::VirtualListScrollHandle;
use gpui_kit::{FocusHandle, Subscription};
use serde_json::Value;

use super::backend::{Jobs, Kind, Reply, TargetOperations};
use super::drafts::{FailedSaves, SaveScope, Unsaved};
use super::model::{
    Confirmation, ConnectionFilter, ConnectionHistory, ConnectionRow,
    EnvironmentDistributionSelectState, EnvironmentEditor, EnvironmentProgress, EnvironmentResult,
    Fields, LogFilter, Page, PendingPrepare, RuntimeLog, TimezoneSelectState, TrafficSample,
};

/// 岛上同一份应用列表会显示很多帧，收到回复时只解析一次。
pub(crate) struct IslandApps {
    pub(crate) name: Option<String>,
    pub(crate) tiles: std::rc::Rc<[super::launcher::AppTile]>,
}

pub(crate) struct Desktop {
    pub(crate) vm: super::hyperv::Fleet,
    pub(crate) page: Page,
    pub(crate) log_filter: LogFilter,
    pub(crate) logs: Vec<RuntimeLog>,
    pub(crate) logs_total: u64,
    pub(crate) logs_has_more: bool,
    pub(crate) logs_refresh_pending: bool,
    pub(crate) logs_before_id: Option<i64>,
    pub(crate) logs_loading_more: bool,
    /// 日志是后台静默读取：同一时间只有一个在途请求，不置 `reading`，不改页面提示。
    pub(crate) logs_in_flight: bool,
    /// 最近一次读取日志失败的原因，只显示在日志页。
    pub(crate) logs_error: Option<String>,
    /// 首页事件时间线：最新几条运行日志，不受日志页筛选和搜索影响。
    pub(crate) events: Vec<RuntimeLog>,
    /// 至少读到过一次（含连接后台时一起读到的），用来区分「读取中」和「没有事件」。
    pub(crate) events_loaded: bool,
    pub(crate) events_in_flight: bool,
    /// 最近一次读取失败的原因，只显示在时间线卡片里。
    pub(crate) events_error: Option<String>,
    pub(crate) logs_scroll: VirtualListScrollHandle,
    /// 由 `accept_status` 从最近一次有效快照解析；状态未确认时页面不显示它们。
    pub(crate) live_connections: Vec<ConnectionRow>,
    /// 后台写进 SQLite 的已结束连接，按页读取。
    pub(crate) connection_history: ConnectionHistory,
    pub(crate) connection_filter: ConnectionFilter,
    /// 连接历史的环境名称筛选；`None` 表示全部环境。
    pub(crate) connection_environment: Option<String>,
    pub(crate) connections_scroll: VirtualListScrollHandle,
    pub(crate) nav_focus: [FocusHandle; 7],
    pub(crate) fields: Fields,
    pub(crate) timezone_select: gpui_kit::Entity<TimezoneSelectState>,
    pub(crate) environment_distribution_select:
        gpui_kit::Entity<EnvironmentDistributionSelectState>,
    pub(crate) _subscriptions: Vec<Subscription>,
    pub(crate) sender: Jobs,
    pub(crate) target_ops: TargetOperations,
    pub(crate) stopping_all: bool,
    pub(crate) show_performance: bool,
    pub(crate) replies: Receiver<Reply>,
    pub(crate) epoch: u64,
    pub(crate) busy: Option<Kind>,
    pub(crate) reading: bool,
    /// `reading` 为真时是哪一种读取；加载框据此显示文字，不借用页面提示。
    pub(crate) reading_kind: Option<Kind>,
    pub(crate) refreshing: bool,
    pub(crate) last_poll: Instant,
    pub(super) reconnect: super::bootstrap::Reconnect,
    pub(crate) environment_refresh: super::environment_refresh::Refresh,
    pub(crate) primary_session: Option<usize>,
    pub(crate) status_at: Option<Instant>,
    pub(crate) status_valid: bool,
    pub(crate) traffic_history: Vec<TrafficSample>,
    pub(crate) dns_history: Vec<f32>,
    pub(crate) dns_checked_at: Option<u64>,
    pub(crate) distributions: Vec<Value>,
    /// 环境页正在看的环境的 ID。住宅代理和入口端口输入框装的是它的配置，
    /// 详情页上的「启动接管」也是启动它。
    pub(crate) selected: Option<String>,
    /// Every environment the backend has records for (decision 40), each
    /// with its `scope`, `phase` and `operation_generation`. `primary_session` indexes the
    /// one the pages show.
    pub(crate) sessions: Vec<Value>,
    /// 「停止全部」还没停的环境（scope），上一个停下来后依次发出。
    pub(crate) stop_queue: Vec<String>,
    /// 正在进行（或刚结束）的修改类操作针对哪个环境，显示名；不针对某个环境的操作
    /// 为空。进度、成功和失败的提示都以它开头，多个环境时才分得清是哪个。
    pub(crate) operation_target: Option<String>,
    /// 编辑表单的「保存」先存住宅代理时，存好之后还要做什么（决策 47）：
    /// `Some(request)` 是接着发的重装组件请求，`None` 表示存好就关表单。
    pub(crate) pending_edit: Option<Option<Value>>,
    /// 住宅代理检测有了结果、还没弹结果框：进度框开着时要等它关掉再弹，否则关进度框时
    /// 关掉的是压在上面的结果框，进度框就关不掉了。
    pub(crate) residential_probe_dialog_pending: bool,
    /// 进度框里的操作从什么时候开始，用来显示已用时间（审查第 18 条）；
    /// 以及上次画的是第几秒，变了才重画。
    pub(crate) operation_started: Option<Instant>,
    pub(crate) operation_seconds_shown: u64,
    /// 每个发行版安装目录下有没有发行版自带的图标（`shortcut.ico`）。按安装目录记一次，
    /// 不在每次重画时都去查磁盘。
    /// 正在放到桌面的应用（桌面文件 ID）：后台查启动命令、本机写快捷方式期间不为空。
    pub(crate) shortcut_pending: Option<String>,
    /// 应用窗口里隐藏的应用：发行版 ID → 桌面文件 ID（决策 52），记在注册表的偏好里。
    pub(crate) hidden_apps: std::collections::BTreeMap<String, std::collections::BTreeSet<String>>,
    pub(crate) distro_icons:
        std::cell::RefCell<std::collections::HashMap<String, Option<std::path::PathBuf>>>,
    pub(crate) profile: Value,
    /// 配置库里各环境的住宅代理和入口端口（决策 40），每项带 `distro_id`、`revision`、
    /// `residential`、`ingress_port`。
    pub(crate) environments: Vec<Value>,
    /// 旧版本留下、还没分给任何环境的那一份住宅代理（`residential` 和当时的 `target`）；
    /// 没有时为 `null`。
    pub(crate) unassigned_residential: Value,
    pub(crate) profile_path: Option<String>,
    pub(crate) revision: Value,
    pub(crate) profile_exists: bool,
    /// 规则页、设置页各自有没有没保存的输入；每页的保存按钮只保存自己这一页。
    pub(crate) unsaved: Unsaved,
    /// 正在保存的是哪一页；回复到了只重置这一页的输入框。
    pub(crate) saving: Option<SaveScope>,
    pub(crate) loading_fields: bool,
    pub(crate) preflight: Option<Value>,
    pub(crate) pending_prepare: Option<PendingPrepare>,
    pub(crate) notice: String,
    pub(crate) error: bool,
    /// 保存失败、之后还没重新保存或编辑过的页面；只在那一页显示「保存失败」。
    pub(crate) failed_saves: FailedSaves,
    /// 备份、时区对话框里的校验错误；显示在对话框内，打开对话框时清空。
    pub(crate) dialog_error: Option<String>,
    pub(crate) autostart_enabled: bool,
    /// 设置页「远端解析」勾选框的当前值；保存设置时写进策略的 `fake_ip`。
    pub(crate) fake_ip_draft: bool,
    /// 环境页住宅代理「协议」的当前选择（`socks5` 或 `http`）；保存时随住宅代理写入。
    pub(crate) residential_protocol_draft: &'static str,
    pub(crate) confirmation: Option<Confirmation>,
    pub(crate) confirmation_pending: bool,
    /// 本次启动尝试已经就缺少的内核能力问过一次；避免预检失败后反复弹框。
    pub(crate) kernel_prepare_offered: bool,
    /// 本次启动尝试已经就缺 nftables 问过一次。
    pub(crate) nftables_install_offered: bool,
    /// 新建环境时填的住宅代理，创建成功、有了发行版 ID 后保存给它。
    pub(crate) create_residential: Option<Value>,
    /// 托盘「退出」进行中：停止接管成功后接着关闭后台，后台关闭后退出程序。
    pub(crate) exiting: bool,
    /// 托盘「退出」时没有接管：等加载框关掉后弹退出确认框。
    pub(crate) exit_confirm_pending: bool,
    /// 退出时联系不上后台：等加载框关掉后询问是否只退出界面。
    pub(crate) exit_anyway_pending: bool,
    /// 询问「仍然退出界面」时的标题和说明；`None` 用联系不上后台的通用说明。
    pub(crate) exit_anyway_reason: Option<(&'static str, &'static str)>,
    pub(crate) export_path: Option<String>,
    pub(crate) environment_editor: Option<EnvironmentEditor>,
    pub(crate) environment_edit_target: Option<String>,
    pub(crate) environment_selected: Option<String>,
    pub(crate) environment_detail: Option<Value>,
    /// 「已安装应用」窗口（[`super::launcher`]）显示的内容：最近一次读到的列表（带环境名）、
    /// 失败原因、是否在读。
    pub(crate) environment_apps: Option<Value>,
    pub(crate) environment_apps_error: Option<String>,
    pub(crate) environment_apps_loading: bool,
    /// 在途的应用列表请求是读哪个环境的；回复（包括失败）不是当前环境的就丢掉。
    pub(crate) environment_apps_requested: Option<String>,
    /// 正在启动的应用（桌面文件 ID）；同一时间只启动一个。
    pub(crate) environment_launching: Option<String>,
    /// 最近一次启动的结果，显示在应用窗口里：`Ok` 是成功说明，`Err` 是失败原因。
    pub(crate) environment_launch_result: Option<Result<String, String>>,
    /// 状态岛上列的被接管环境的应用，和上面环境页那一份分开：那一份跟着环境页正在看的
    /// 环境走，这一份只跟着接管目标走。`island_apps_for` 是这一份属于哪个接管目标
    /// （后台的 `active_target`），接管结束时清空；每次接管只读一次，失败了等用户在岛上点重试。
    pub(crate) island_apps_for: Option<String>,
    pub(crate) island_apps: Option<IslandApps>,
    pub(crate) island_apps_error: Option<String>,
    pub(crate) island_apps_loading: bool,
    /// 在途的岛上应用列表请求是读哪个接管目标的。
    pub(crate) island_apps_requested: Option<String>,
    /// 正在从岛上启动的应用（桌面文件 ID）。
    pub(crate) island_launching: Option<String>,
    pub(crate) environment_task: Option<super::backend::EnvironmentTask>,
    pub(crate) detail_requests: super::backend::DetailRequests,
    pub(crate) deferred_preflight: Option<Reply>,
    /// 最近一次在后台读到的环境操作进度，见 [`EnvironmentProgress`]。
    pub(crate) environment_progress_snapshot: Option<EnvironmentProgress>,
    /// 正在后台读进度。同一时间只读一次：路径不可达时一次读取会卡到 SMB 超时，
    /// 不能每 200 毫秒再叠一个。
    pub(crate) environment_progress_reading: bool,
    pub(crate) loading_dialog_open: bool,
    pub(crate) environment_result_dialog_open: bool,
    pub(crate) environment_result_pending: Option<EnvironmentResult>,
    pub(crate) backup_dialog_open: bool,
    pub(crate) environment_backup_target: Option<String>,
    pub(crate) backup_result_path: Option<String>,
    pub(crate) fingerprint_dialog_open: bool,
    pub(crate) timezone_dialog_open: bool,
    pub(crate) environment_zsh: bool,
    pub(crate) environment_chrome: bool,
    pub(crate) environment_chinese: bool,
    /// 最近一次 WSL 平台检查的报告、失败原因和开始检查的时刻。
    pub(crate) wsl_platform: Option<Value>,
    pub(crate) wsl_platform_error: Option<String>,
    pub(crate) wsl_platform_at: Option<Instant>,
    pub(crate) wsl_platform_checking: bool,
    /// 最近一次 WSL 升级的结果，含升级前后的版本。
    pub(crate) wsl_update_result: Option<Value>,
    /// 最近一次住宅代理检测的结果（带检测的环境 `distro_id` 和那时的配置版本）、失败原因、
    /// 完成时刻和是否在检测中。只在环境页看的是同一个环境时显示。
    pub(crate) residential_probe: Option<Value>,
    pub(crate) residential_probe_error: Option<String>,
    pub(crate) residential_probe_at: Option<Instant>,
    pub(crate) residential_probe_checking: bool,
    /// 还没弹出的保存结果（规则页、设置页、环境页住宅代理的保存）：`Ok` 是成功提示，
    /// `Err` 是可读的失败原因。推通知要用 `Window`，所以先记在这里，下一次界面刷新时用
    /// gpui-kit 的 Notification 弹出，弹出后清空。
    pub(crate) save_notice: Option<Result<String, String>>,
    /// 正在显示的错误通知：序号和写的那句话。操作失败（`error` 和 `notice`）由 tick
    /// 对照它弹出、顶替或撤下错误通知；序号让旧通知退场时的回调认得出自己已经过时。
    pub(crate) error_notice_shown: Option<(u64, String)>,
    pub(crate) error_notice_seq: u64,
    /// 不是错误、但用户需要看到的结果（UDP 已阻断、目标已自动清除等），由 tick 弹成通知。
    /// 错误通知只显示错误，没有它这些话只写进 `notice`，哪里都看不到。
    pub(crate) reminder: Option<Reminder>,
    /// 右上角「刷新状态失败」通知里正在显示的那句话；没有这条通知时为 `None`。
    /// 连续失败、原因不变时不重推：重推会重播入场动画，后台不在时每 2 秒闪一次。
    pub(crate) status_notice: Option<String>,
    /// 屏幕顶部状态岛是否打开，见 [`super::island`]。
    pub(crate) island_enabled: bool,
    /// 是否发 Windows 系统通知（决策 45），见 [`super::alerts`]。
    pub(crate) system_notifications: bool,
    /// 已经发过哪些系统通知，免得同一原因反复弹。
    pub(crate) alerts: super::alerts::Alerts,
    /// 设置页的全局不透明度滑块（状态岛和应用窗口共用），见 [`super::opacity`]。
    pub(crate) opacity: gpui_kit::Entity<gpui_kit::component::slider::SliderState>,
    /// 检查更新与一键升级，见 [`super::update`]。
    pub(crate) updater: super::update::Updater,
    /// 使用引导进行到第几步（[`super::onboarding::STEPS`] 的下标）；没在引导时为 `None`。
    pub(crate) onboarding: Option<usize>,
}

/// 一条待弹出的提醒。`warning` 的要用户自己关掉；其余几秒后自动消失。
pub(crate) struct Reminder {
    pub(crate) message: String,
    pub(crate) warning: bool,
}
