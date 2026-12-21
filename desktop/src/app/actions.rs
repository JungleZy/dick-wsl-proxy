//! 处理用户发起的校验、策略保存、接管、停止和凭据操作。

use gpui_kit::component::WindowExt;
use gpui_kit::{prelude::*, *};
use serde_json::{Value, json};

use super::backend::Kind;
use super::drafts::{
    PageDraft, ProfileField, SaveScope, Saved, Unsaved, environment_row, environment_save_request,
    names_target, profile_changed, residential_configured, residential_value, save_request,
    saved_fake_ip, saved_residential_protocol, saved_residential_text,
};
use super::model::{Confirmation, EnvironmentEditor, Field, Page, PendingPrepare};
use super::state::Desktop;
use super::views::MessageDialog;
use std::path::Path;

/// 转发限制输入框、策略字段名、允许范围、出错提示。
type LimitField<'a> = (
    &'a Field,
    &'static str,
    std::ops::RangeInclusive<u64>,
    &'static str,
);

const DEFAULT_DISTRIBUTION: &str = "Ubuntu-24.04";
const DEFAULT_USER: &str = "dev";

/// 已安装的组件不能从编辑表单卸载。初始值也用于判断用户是否勾选了新组件。
pub(crate) fn installed_components(features: &Value) -> [bool; 3] {
    [
        features["zsh"] == true,
        features["chrome"] == true,
        features["chinese"] == true || features["input_method"] == true,
    ]
}

pub(crate) const UNKNOWN_TRAFFIC: &str = "后台状态未确认，暂时无法判断应用的联网方式";

fn traffic_hint(phase: Option<&str>) -> Option<&'static str> {
    match phase {
        Some("forwarding_managed") => None,
        Some("idle") => Some("这个环境没在接管，应用直连上网"),
        Some("recovery_required") => Some("这个环境需要恢复，应用可能上不了网"),
        Some("forwarding_scoped") => Some("这个环境正在诊断，应用的联网方式未确认"),
        Some("unknown") => Some(UNKNOWN_TRAFFIC),
        _ => Some("环境状态未确认，暂时无法判断应用的联网方式"),
    }
}

fn valid_environment_name(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    first.is_ascii_alphanumeric()
        && name.len() <= 64
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

/// An empty hostname is allowed: the controller then uses the environment name.
fn valid_environment_hostname(hostname: &str) -> bool {
    hostname.is_empty()
        || (hostname.len() <= 63
            && !hostname.starts_with('.')
            && !hostname.ends_with('.')
            && hostname.split('.').all(|label| {
                !label.is_empty()
                    && !label.starts_with('-')
                    && !label.ends_with('-')
                    && label
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
            }))
}

fn valid_fingerprint_username(username: &str) -> bool {
    let mut chars = username.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    matches!(first, 'a'..='z' | '_')
        && username.len() <= 32
        && chars.all(|character| matches!(character, 'a'..='z' | '0'..='9' | '_' | '-'))
}

fn valid_fingerprint_hostname(hostname: &str) -> bool {
    !hostname.is_empty() && valid_environment_hostname(hostname)
}

impl Desktop {
    pub(crate) fn environment_install_path(base: &str, name: &str) -> String {
        let base_path = std::path::PathBuf::from(base);
        let already_named = base_path
            .file_name()
            .and_then(|value| value.to_str())
            .is_some_and(|value| value.eq_ignore_ascii_case(name));
        let path = if already_named {
            base_path
        } else {
            base_path.join(name)
        };
        path.to_string_lossy().into_owned()
    }

    pub(crate) fn set_autostart(&mut self, enabled: bool, cx: &mut Context<Self>) {
        if super::backend::attached() {
            self.fail(
                "当前连接的是另一个目录的 WSL 后台，请在原安装目录中管理开机自启。",
                cx,
            );
            return;
        }
        match super::autostart::set_enabled(enabled) {
            Ok(()) => {
                self.autostart_enabled = enabled;
                self.notice = if enabled {
                    "已启用开机自动启动。".into()
                } else {
                    "已关闭开机自动启动。".into()
                };
                self.error = false;
                cx.notify();
            }
            Err(error) => self.fail(
                format!(
                    "开机自启设置失败：{}",
                    super::backend::humanize_error(&error)
                ),
                cx,
            ),
        }
    }

    /// 打开或关掉屏幕顶部状态岛。偏好写不进去时照样切换这一次，只是下次启动恢复原样。
    pub(crate) fn set_island(&mut self, enabled: bool, cx: &mut Context<Self>) {
        if enabled {
            super::island::open(cx);
        } else {
            super::island::close(cx);
        }
        self.island_enabled = enabled;
        match super::island::persist_enabled(enabled) {
            Ok(()) => {
                self.notice = if enabled {
                    "已打开屏幕顶部状态岛。".into()
                } else {
                    "已关闭屏幕顶部状态岛。".into()
                };
                self.error = false;
                cx.notify();
            }
            Err(error) => self.fail(
                format!(
                    "状态岛设置没能保存，下次启动会恢复原样：{}",
                    super::backend::humanize_error(&error)
                ),
                cx,
            ),
        }
    }

    /// 弹一条 Windows 系统通知；设置里关掉了就不弹（决策 45）。
    pub(crate) fn system_alert(&self, alert: &super::alerts::Alert) {
        if self.system_notifications {
            super::tray::notify_system(&alert.title, &alert.text);
        }
    }

    /// 打开或关掉 Windows 系统通知，立即生效、记进偏好。
    pub(crate) fn set_system_notifications(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.system_notifications = enabled;
        match super::alerts::persist_enabled(enabled) {
            Ok(()) => {
                self.notice = if enabled {
                    "已打开系统通知。".into()
                } else {
                    "已关闭系统通知。".into()
                };
                self.error = false;
                cx.notify();
            }
            Err(error) => self.fail(
                format!(
                    "系统通知的设置没能保存，下次启动会恢复原样：{}",
                    super::backend::humanize_error(&error)
                ),
                cx,
            ),
        }
    }

    /// 设置页的全局不透明度滑块：拖动中立即重画状态岛和应用窗口；松手（`save`）时
    /// 再写注册表，拖动过程中不反复写。
    pub(crate) fn set_opacity(&mut self, percent: u32, save: bool, cx: &mut Context<Self>) {
        if super::opacity::percent() != percent {
            super::opacity::apply(percent);
            super::island::refresh(cx);
            // 应用窗口观察主界面，快照里的不透明度变了就重画。
            cx.notify();
        }
        if save && let Err(error) = super::opacity::save() {
            self.fail(
                format!(
                    "不透明度没能保存，下次启动会恢复原样：{}",
                    super::backend::humanize_error(&error)
                ),
                cx,
            );
        }
    }

    pub(crate) fn fail(&mut self, error: impl Into<String>, cx: &mut Context<Self>) {
        self.notice = super::backend::humanize_error(&error.into());
        self.error = true;
        cx.notify();
    }

    /// 对话框里的校验错误：显示在对话框内，紧挨着要改的输入。
    fn dialog_fail(&mut self, error: &str, cx: &mut Context<Self>) {
        self.dialog_error = Some(error.to_owned());
        cx.notify();
    }
    pub(crate) fn phase(&self) -> &str {
        if self.status_valid {
            self.status()["phase"].as_str().unwrap_or("unknown")
        } else {
            "unknown"
        }
    }
    /// 提示开头的「环境名：」：当前操作针对某个环境时才有。
    pub(crate) fn target_prefix(&self) -> String {
        self.operation_target
            .as_ref()
            .map(|name| format!("{name}："))
            .unwrap_or_default()
    }
    pub(crate) fn idle(&self) -> bool {
        self.status_valid && self.phase() == "idle"
    }
    pub(crate) fn generation(&self) -> Option<u64> {
        self.status_valid
            .then(|| self.status()["operation_generation"].as_u64())
            .flatten()
    }

    /// The operation generation of one environment (decision 40: each has
    /// its own). An environment the backend has no records for is at 0.
    pub(crate) fn generation_for(&self, distro_id: &str) -> Option<u64> {
        if !self.status_valid {
            return None;
        }
        let scope = record_scope(distro_id);
        Some(
            self.sessions
                .iter()
                .find(|session| session["scope"].as_str() == Some(scope.as_str()))
                .and_then(|session| session["operation_generation"].as_u64())
                .unwrap_or(0),
        )
    }

    /// The generation a confirmation was made against: its target
    /// environment's, or for requests that name none the current takeover's.
    fn confirmation_generation(&self, request: &Value) -> Option<u64> {
        match request["target"].as_str() {
            Some(target) => self.generation_for(target),
            None => self.generation(),
        }
    }
    pub(crate) fn target_progress(&self, target: &str) -> Option<&'static str> {
        if self
            .environment_task
            .as_ref()
            .is_some_and(|task| task.matches(&self.environment_display_name(target)))
        {
            return Some("处理中");
        }
        match self.target_ops.kind(target) {
            Some(Kind::Preflight) => Some("预检中"),
            Some(Kind::Start) => Some("启动中"),
            Some(Kind::Stop) => Some("停止中"),
            Some(Kind::Probe) => Some("检测中"),
            _ if self
                .session_for(target)
                .is_some_and(|s| s["operation_in_progress"] == true) =>
            {
                Some("处理中")
            }
            _ => None,
        }
    }

    pub(crate) fn environment_timezone_only(&self) -> bool {
        self.environment_task
            .as_ref()
            .is_some_and(|task| task.timezone_only)
    }

    pub(crate) fn management_locked(&self) -> bool {
        self.locked() || self.environment_task.is_some() || self.target_ops.preflighting()
    }

    pub(crate) fn locked(&self) -> bool {
        self.busy.is_some() || self.reading || self.confirmation.is_some()
    }
    pub(crate) fn field_value(field: &Field, cx: &App) -> String {
        field.value(cx)
    }
    /// 策略字段对应的输入框。
    pub(crate) fn profile_input(&self, field: ProfileField) -> &Field {
        match field {
            ProfileField::FirstHop => &self.fields.first_hop,
            ProfileField::DnsUpstream => &self.fields.dns_upstream,
            ProfileField::DnsTlsName => &self.fields.dns_tls_name,
            ProfileField::HealthDomain => &self.fields.health_domain,
            ProfileField::DirectDnsUpstream => &self.fields.direct_dns_upstream,
            ProfileField::DirectDnsTlsName => &self.fields.direct_dns_tls_name,
            ProfileField::DirectIps => &self.fields.direct_ips,
            ProfileField::DirectDomains => &self.fields.direct_domains,
            ProfileField::DirectSuffixes => &self.fields.direct_suffixes,
            ProfileField::MaxTcpConnections => &self.fields.max_tcp_connections,
            ProfileField::TcpIdleTimeout => &self.fields.tcp_idle_timeout,
            ProfileField::TcpHalfCloseTimeout => &self.fields.tcp_half_close_timeout,
        }
    }

    /// 勾选或取消设置页的「远端解析」。
    pub(crate) fn set_fake_ip_draft(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.fake_ip_draft = enabled;
        self.input_edited(Some(SaveScope::Settings), cx);
        cx.notify();
    }

    /// 选择环境页住宅代理的协议。
    pub(crate) fn set_residential_protocol_draft(
        &mut self,
        protocol: &'static str,
        cx: &mut Context<Self>,
    ) {
        self.residential_protocol_draft = protocol;
        self.input_edited(Some(SaveScope::Environment), cx);
        cx.notify();
    }

    /// 配置库里环境页正在看的那个环境的一行；没保存过时为 `None`。
    pub(crate) fn selected_row(&self) -> Option<&Value> {
        self.selected
            .as_deref()
            .and_then(|id| environment_row(&self.environments, id))
    }

    /// 正在看的环境已保存的住宅代理；没保存过时为 `null`。
    pub(crate) fn selected_residential(&self) -> Value {
        self.selected_row()
            .map(|row| row["residential"].clone())
            .unwrap_or(Value::Null)
    }

    /// 发行版名称对应的 ID；列表里没有时为 `None`。
    pub(crate) fn distro_id(&self, name: &str) -> Option<String> {
        self.distributions
            .iter()
            .find(|distro| names_target(distro, name))
            .and_then(|distro| distro["id"].as_str())
            .map(str::to_owned)
    }

    /// The backend's session of one environment, if it has records for it
    /// (decision 40: every environment has its own).
    pub(crate) fn session_for(&self, distro_id: &str) -> Option<&Value> {
        let scope = record_scope(distro_id);
        self.sessions
            .iter()
            .find(|session| session["scope"].as_str() == Some(scope.as_str()))
    }

    /// One environment's phase: `idle` when the backend has no records for
    /// it, `unknown` while the status is unconfirmed.
    pub(crate) fn phase_for(&self, distro_id: &str) -> &str {
        if !self.status_valid {
            return "unknown";
        }
        self.session_for(distro_id)
            .and_then(|session| session["phase"].as_str())
            .unwrap_or("idle")
    }

    /// Every environment that is taken over or needs recovery, the ones that
    /// need recovery first (decision 44): lists that run out of room, and
    /// 「停止全部接管」, reach them before the ones that work.
    pub(crate) fn owned_sessions(&self) -> Vec<&Value> {
        if !self.status_valid {
            return Vec::new();
        }
        let mut owned: Vec<&Value> = self
            .sessions
            .iter()
            .filter(|session| session["phase"].as_str() != Some("idle"))
            .collect();
        owned.sort_by_key(|session| session["phase"] != "recovery_required");
        owned
    }

    /// The worst phase over every environment (decision 44): what the status
    /// bar, the DNS icon, the UDP cell, the tray and the island show.
    pub(crate) fn overall_phase(&self) -> &'static str {
        super::recovery::worst_phase(self.status_valid, &self.sessions)
    }

    /// Environments that need recovery and are still registered in WSL, so
    /// their page can be opened.
    pub(crate) fn recovering_sessions(&self) -> Vec<&Value> {
        self.owned_sessions()
            .into_iter()
            .filter(|session| {
                session["phase"] == "recovery_required" && session["target_registered"] != false
            })
            .collect()
    }

    /// The name a session goes by: its live, recorded or last target.
    pub(crate) fn session_name(session: &Value) -> String {
        session["active_target"]
            .as_str()
            .or_else(|| session["recorded_target"].as_str())
            .or_else(|| session["last_target"].as_str())
            .unwrap_or("未知环境")
            .to_owned()
    }

    pub(crate) fn residential_inputs(&self) -> [(&Field, &'static str); 4] {
        [
            (&self.fields.residential_ip, "ip"),
            (&self.fields.residential_port, "port"),
            (&self.fields.residential_username, "username"),
            (&self.fields.residential_password, "password"),
        ]
    }

    /// 环境页、规则页、设置页各自有没有改过还没保存的输入。环境页比的是正在看的那个环境。
    pub(crate) fn draft_unsaved(&self, cx: &App) -> Unsaved {
        let draft = |field| Self::field_value(self.profile_input(field), cx);
        let settings = self.fake_ip_draft != saved_fake_ip(&self.profile)
            || profile_changed(&self.profile, SaveScope::Settings, draft);
        let residential = self.selected_residential();
        let environment = self.selected.is_some()
            && (self.residential_protocol_draft != saved_residential_protocol(&residential)
                || self.residential_inputs().into_iter().any(|(field, key)| {
                    Self::field_value(field, cx) != saved_residential_text(&residential, key)
                }));
        Unsaved {
            environment,
            policy: profile_changed(&self.profile, SaveScope::Policy, draft),
            settings,
        }
    }

    /// 离开表单时还要保护创建参数和组件选择。它们不参与住宅代理的单独保存。
    pub(crate) fn drafts_before_leaving(&self, cx: &App) -> Unsaved {
        // 第一次收到配置之前，空输入框和带默认值的配置不同。沿用编辑事件记录的状态。
        let mut unsaved = self.unsaved;
        let components = [
            self.environment_zsh,
            self.environment_chrome,
            self.environment_chinese,
        ];
        unsaved.environment |= match self.environment_editor {
            Some(EnvironmentEditor::Create) => {
                let f = &self.fields;
                components != [true; 3]
                    || f.environment_distribution.value(cx) != DEFAULT_DISTRIBUTION
                    || f.environment_username.value(cx) != DEFAULT_USER
                    || [
                        &f.environment_name,
                        &f.environment_hostname,
                        &f.environment_install,
                        &f.environment_password,
                    ]
                    .iter()
                    .any(|field| !field.value(cx).is_empty())
                    || self.residential_protocol_draft != saved_residential_protocol(&Value::Null)
                    || self
                        .residential_inputs()
                        .iter()
                        .any(|(field, _)| !field.value(cx).is_empty())
            }
            Some(EnvironmentEditor::Edit) => self
                .environment_detail
                .as_ref()
                .is_some_and(|detail| components != installed_components(&detail["features"])),
            None => false,
        };
        unsaved
    }

    /// 编辑了某一页的输入框：重算各页的未保存状态；改的是保存失败那一页时，
    /// 标签从「保存失败」回到「有未保存修改」。
    pub(crate) fn input_edited(&mut self, scope: Option<SaveScope>, cx: &App) {
        self.unsaved = self.draft_unsaved(cx);
        if let Some(scope) = scope {
            // 切换详情也会写入表单，只有实际改变待保存配置时才取消正在进行的预检。
            if self.unsaved.contains(scope) {
                self.preflight = None;
                self.pending_prepare = None;
            }
            self.failed_saves.remove(scope);
        }
    }

    /// 启动接管前还没保存的内容；全部保存过时为 `None`。
    pub(crate) fn unsaved_message(&self) -> Option<String> {
        if let Some(pages) = self.unsaved.pages() {
            Some(format!(
                "{pages}有未保存的修改，请先在该页保存。未保存的内容不会生效。"
            ))
        } else if !self.profile_exists || self.profile_path.is_none() {
            Some("代理链设置还没有保存过，请先到设置页确认第一跳等设置并保存。".into())
        } else {
            None
        }
    }

    /// 要启动的环境和它已保存的入口端口：环境页正在看的那个，住宅代理要已经保存好。
    /// 启动某个环境要用的 ID 和它已保存的入口端口；住宅代理没保存时说明原因。
    pub(crate) fn start_selection(&self, distro_id: &str) -> Result<(String, u16), String> {
        let name = self.environment_display_name(distro_id);
        let row = environment_row(&self.environments, distro_id);
        if !residential_configured(row) {
            return Err(format!(
                "{name} 还没有配置住宅代理：打开它的详情，填写住宅代理并保存后再启动。"
            ));
        }
        let port = row
            .and_then(|row| row["ingress_port"].as_u64())
            .and_then(|port| u16::try_from(port).ok())
            .ok_or_else(|| format!("{name} 保存的 Windows 入口端口无效，请重新保存一次它的住宅代理，由程序重新分配端口。"))?;
        Ok((distro_id.to_owned(), port))
    }

    /// 托盘和状态岛的「去恢复」：只有一个需要恢复的环境时打开它的页面，多个时打开环境页。
    pub(crate) fn open_recovery_environment(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // 只有一个需要恢复时直接打开它；多个时打开环境页，由用户自己选（决策 44）。
        let recovering = self.recovering_sessions();
        match recovering.as_slice() {
            [session] => {
                let name = Self::session_name(session);
                self.open_page(super::model::Page::Environment, cx);
                self.environment_view(name, window, cx);
            }
            [] => self.open_page(super::model::Page::Overview, cx),
            _ => self.open_page(super::model::Page::Environment, cx),
        }
    }

    pub(crate) fn environment_display_name(&self, target: &str) -> String {
        let scope = record_scope(target);
        self.distributions
            .iter()
            .find(|distro| {
                distro["id"]
                    .as_str()
                    .is_some_and(|id| record_scope(id) == scope)
            })
            .or_else(|| {
                self.distributions
                    .iter()
                    .find(|distro| names_target(distro, target))
            })
            .and_then(|distro| distro["name"].as_str())
            .unwrap_or(target)
            .to_owned()
    }

    /// 转发限制的输入框、策略字段名、允许范围和出错提示。
    fn limit_fields(&self) -> [LimitField<'_>; 3] {
        [
            (
                &self.fields.max_tcp_connections,
                "max_tcp_connections",
                16..=1024,
                "并发 TCP 上限需为 16–1024 的整数，留空为默认 256。",
            ),
            (
                &self.fields.tcp_idle_timeout,
                "tcp_idle_timeout_seconds",
                30..=86_400,
                "TCP 空闲断开时间需为 30–86400 秒的整数，留空为默认 1800。",
            ),
            (
                &self.fields.tcp_half_close_timeout,
                "tcp_half_close_timeout_seconds",
                5..=3_600,
                "半关闭等待时间需为 5–3600 秒的整数，留空为默认 60。",
            ),
        ]
    }

    fn limits_valid(&self, cx: &App) -> Result<(), &'static str> {
        for (field, _, range, message) in self.limit_fields() {
            let text = Self::field_value(field, cx);
            if !text.is_empty()
                && !text
                    .parse::<u64>()
                    .is_ok_and(|value| range.contains(&value))
            {
                return Err(message);
            }
        }
        Ok(())
    }

    /// 住宅代理四项都空时按「还没配置」保存，否则端口必须有效。协议随选择一起保存。
    pub(crate) fn residential_draft(&self, cx: &App) -> Result<Value, &'static str> {
        residential_value(
            self.residential_protocol_draft,
            &Self::field_value(&self.fields.residential_ip, cx),
            &Self::field_value(&self.fields.residential_port, cx),
            &Self::field_value(&self.fields.residential_username, cx),
            &Self::field_value(&self.fields.residential_password, cx),
        )
    }

    pub(crate) fn open_confirmation_dialog(&self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(confirmation) = self.confirmation.as_ref() else {
            return;
        };
        let drafts = if confirmation.exit {
            self.drafts_before_leaving(cx)
        } else {
            Unsaved::default()
        };
        let draft_pages = drafts.pages();
        let mut message = confirmation.message.clone();
        if let Some(pages) = &draft_pages {
            message.push_str(&format!("\n\n{pages}有未保存的修改，退出后会丢失。"));
        }
        let kernel_prompt = confirmation.kind == Kind::PrepareKernel;
        let nft_prompt = confirmation.kind == Kind::InstallNftables;
        let (title, ok_text) = if kernel_prompt {
            ("准备内核环境".to_owned(), "加载并继续")
        } else if nft_prompt {
            ("安装 nftables".to_owned(), "安装并继续")
        } else if confirmation.exit {
            (
                "退出 WSL Proxy".to_owned(),
                if draft_pages.is_some() {
                    "放弃修改，停止接管并退出"
                } else {
                    "停止接管并退出"
                },
            )
        } else {
            // 标题写具体动作和环境名，按钮写动作本身（决策 48）。
            let name = confirmation.request["target"]
                .as_str()
                .map(|target| self.environment_display_name(target));
            confirmation_wording(confirmation.kind, name, confirmation.queue.len())
        };
        let ok_view = cx.entity().clone();
        let cancel_view = ok_view.clone();
        let spec = MessageDialog::confirm("confirmation", title, ok_text, move |_, cx| {
            ok_view.update(cx, |this, cx| this.confirm(cx));
        })
        .on_cancel(move |_, cx| {
            cancel_view.update(cx, |this, cx| {
                this.confirmation = None;
                this.return_to_drafts(drafts, cx);
                if kernel_prompt {
                    this.pending_prepare = None;
                    this.notice = "已取消加载内核能力；缺少这些能力时无法启动接管。".into();
                    this.error = true;
                }
                if nft_prompt {
                    this.pending_prepare = None;
                    this.notice = "已取消安装 nftables；目标没有 nft 命令时无法启动接管。".into();
                    this.error = true;
                }
                cx.notify();
            });
        });
        let spec = if draft_pages.is_some() {
            spec.cancel_text("返回编辑").danger()
        } else {
            spec
        };
        window.open_dialog(cx, move |dialog, _, cx| {
            spec.render(dialog, div().text_sm().child(message.clone()), cx)
        });
    }

    pub(crate) fn open_prepare_confirmation(
        &mut self,
        pending: PendingPrepare,
        cx: &mut Context<Self>,
    ) {
        let PendingPrepare {
            kind,
            generation,
            target,
            port: _,
        } = pending;
        // 不带端口：后台用这个环境保存的入口端口。两个版本号让后台确认启动的正是
        // 界面上显示为已保存的共用配置和这个环境的住宅代理。
        let residential_revision = environment_row(&self.environments, &target)
            .map(|row| row["revision"].clone())
            .unwrap_or(Value::Null);
        let request = json!({
            "command":"start",
            "target":target,
            "profile":self.profile_path,
            "profile_revision":self.revision,
            "residential_revision":residential_revision,
            "expected_generation":generation
        });
        let target_name = self.environment_display_name(&target);
        let message = format!(
            "将用 {target_name} 自己的住宅代理接管 TCP、UDP 和系统 DNS。白名单 TCP 直连，其余流量经住宅代理，链路失败就断网，不会回落到本机出口。启动前会改成住宅出口时区，安装常用时间查询脚本并重启该发行版，结束其中的程序。停止后保留时区和脚本。通过绝对路径或自定义脚本仍可能读到宿主机时区。"
        );
        self.confirmation = Some(Confirmation {
            kind,
            generation,
            request,
            message,
            exit: false,
            queue: Vec::new(),
        });
        self.confirmation_pending = true;
        cx.notify();
    }

    /// Stop or abandon one environment's takeover, named by its scope or
    /// registry GUID (decision 40).
    pub(crate) fn prepare_for(
        &mut self,
        kind: Kind,
        target: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.locked() || self.target_progress(&target).is_some() {
            return;
        }
        match self.single_confirmation(kind, &target) {
            Ok(Some(confirmation)) => {
                self.confirmation = Some(confirmation);
                self.open_confirmation_dialog(window, cx);
            }
            Ok(None) => return,
            Err(message) => self.fail(message, cx),
        }
        cx.notify();
    }

    /// 停止或放弃某一个环境要确认的内容。后台状态没确认时返回原因；
    /// 别的操作不在这里确认，返回 `None`。
    fn single_confirmation(
        &self,
        kind: Kind,
        target: &str,
    ) -> Result<Option<Confirmation>, &'static str> {
        let scope = record_scope(target);
        let Some(generation) = self.generation_for(&scope) else {
            return Err("后台状态未确认，请先点底部状态栏最左边的后台图标重新连接。");
        };
        let name = self
            .session_for(&scope)
            .map(Self::session_name)
            .unwrap_or_else(|| self.environment_display_name(target));
        let (request, message) = match kind {
            Kind::Abandon => (
                json!({"command":"abandon","confirm":true,"expected_generation":generation,"target":scope}),
                format!(
                    "{name} 已不在 WSL 注册表里，无法在它里面清理规则。将释放它占用的端口并清掉恢复记录；还有别的环境在接管时，后台会在那个环境里删掉它的规则表，否则下次启动接管前请先在终端执行一次 wsl --shutdown（会关闭所有发行版）。"
                ),
            ),
            Kind::Stop => (
                json!({"command":"stop","expected_generation":generation,"target":scope}),
                format!(
                    "将停止 {name} 的接管并恢复直连，随后关闭这个环境，它里面运行的程序都会退出；别的环境的接管不受影响。"
                ),
            ),
            _ => return Ok(None),
        };
        Ok(Some(Confirmation {
            kind,
            generation,
            request,
            message,
            exit: false,
            queue: Vec::new(),
        }))
    }

    /// 托盘里原地确认过的停止某一个环境：不弹确认框，直接停（决策 51）。
    /// 主窗口这时多半藏着，停不了的原因用警告提醒说。
    pub(crate) fn stop_one_now(&mut self, distro_id: String, cx: &mut Context<Self>) {
        let message = if self.locked() || self.target_progress(&distro_id).is_some() {
            "有操作在进行或等待确认，没有停止接管；完成后再试。"
        } else if self.phase_for(&distro_id) == "idle" {
            "这个环境已经没有在接管。"
        } else {
            match self.single_confirmation(Kind::Stop, &distro_id) {
                Ok(Some(confirmation)) => {
                    self.confirmation = Some(confirmation);
                    self.confirm(cx);
                    return;
                }
                Ok(None) => return,
                Err(message) => message,
            }
        };
        self.reminder = Some(super::state::Reminder {
            message: message.to_owned(),
            warning: true,
        });
        cx.notify();
    }

    /// 停止全部接管：一次确认，然后按确认的顺序逐个停止。
    /// 没有在接管的环境时为 `None`；`exit` 表示是托盘「退出」发起的。
    pub(crate) fn stop_all_confirmation(&self, exit: bool) -> Option<Confirmation> {
        // An unregistered environment has nothing left to stop: a stop of it
        // fails and would end the queue. It is abandoned on its own.
        let gone: Vec<String> = self
            .owned_sessions()
            .into_iter()
            .filter(|session| session["target_registered"] == false)
            .map(Self::session_name)
            .collect();
        let owned: Vec<(String, String)> = self
            .owned_sessions()
            .into_iter()
            .filter(|session| session["target_registered"] != false)
            .filter_map(|session| {
                Some((
                    session["scope"].as_str()?.to_owned(),
                    Self::session_name(session),
                ))
            })
            .collect();
        let ((first, _), rest) = owned.split_first()?;
        let generation = self.generation_for(first)?;
        let names = owned
            .iter()
            .map(|(_, name)| name.as_str())
            .collect::<Vec<_>>()
            .join("、");
        let message = match (exit, owned.len()) {
            (true, 1) => format!(
                "退出程序会先停止 {names} 的接管并恢复直连、关闭这个环境（里面运行的程序都会退出），再关闭后台。停止没有完成时程序不会退出。"
            ),
            (true, _) => format!(
                "退出程序会先依次停止 {names} 的接管并恢复直连、关闭这些环境（里面运行的程序都会退出），再关闭后台。有一个没停下来，程序就不会退出。"
            ),
            (false, 1) => {
                format!(
                    "将停止 {names} 的接管并恢复直连，随后关闭这个环境，它里面运行的程序都会退出。"
                )
            }
            (false, _) => format!(
                "将依次停止 {names} 的接管并恢复直连，每停下一个就关闭那个环境，里面运行的程序都会退出；有一个没停下来就不再往下停。"
            ),
        };
        let message = if gone.is_empty() {
            message
        } else {
            format!(
                "{message}{} 已不在 WSL 注册表里，停止不了，请在它那一行单独点「放弃记录」。",
                gone.join("、")
            )
        };
        Some(Confirmation {
            kind: Kind::Stop,
            generation,
            request: json!({"command":"stop","expected_generation":generation,"target":first}),
            message,
            exit,
            queue: rest.iter().map(|(scope, _)| scope.clone()).collect(),
        })
    }

    /// 托盘、首页的「停止全部接管」。
    pub(crate) fn prompt_stop_all(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.vm.in_use() {
            self.prompt_vm_first(super::hyperv::Follow::StopAll, window, cx);
            return;
        }
        if self.locked() || self.target_ops.active() {
            return;
        }
        match self.stop_all_confirmation(false) {
            Some(confirmation) => {
                self.confirmation = Some(confirmation);
                self.open_confirmation_dialog(window, cx);
            }
            None => {
                self.notice = "当前没有正在接管的环境。".into();
                self.error = false;
                self.reminder = Some(super::state::Reminder {
                    message: self.notice.clone(),
                    warning: false,
                });
            }
        }
        cx.notify();
    }

    /// 托盘或状态岛上原地确认过的停止全部：不弹确认框，直接按顺序停（决策 48）。
    /// 主窗口这时多半藏着，停不了的原因用警告提醒说，状态岛和右上角都看得到。
    pub(crate) fn stop_all_now(&mut self, cx: &mut Context<Self>) {
        let message = if self.locked() || self.target_ops.active() {
            "有操作在进行或等待确认，没有停止接管；完成后再试。"
        } else if let Some(confirmation) = self.stop_all_confirmation(false) {
            self.confirmation = Some(confirmation);
            self.confirm(cx);
            return;
        } else {
            "当前没有正在接管的环境。"
        };
        self.reminder = Some(super::state::Reminder {
            message: message.to_owned(),
            warning: true,
        });
        cx.notify();
    }

    /// 停止全部时，上一个停下来后接着停下一个；发出了请求返回 `true`。
    pub(crate) fn continue_stop_queue(&mut self, cx: &mut Context<Self>) -> bool {
        while !self.stop_queue.is_empty() {
            let scope = self.stop_queue.remove(0);
            if self.phase_for(&scope) == "idle" {
                continue;
            }
            let Some(generation) = self.generation_for(&scope) else {
                self.stop_queue.clear();
                return false;
            };
            self.send(
                Kind::Stop,
                json!({"command":"stop","expected_generation":generation,"target":scope}),
                cx,
            );
            return self.busy == Some(Kind::Stop);
        }
        false
    }

    /// 启动某个环境的接管（环境列表的按钮、详情的按钮都走这里）：按钮不置灰，
    /// 不能启动时直接说明原因。
    pub(crate) fn start_environment(&mut self, distro_id: String, cx: &mut Context<Self>) {
        if self.locked() || self.target_progress(&distro_id).is_some() {
            return;
        }
        if self.environment_task.is_some() || self.target_ops.preflighting() {
            self.fail("请等待当前环境操作或启动前检查完成后再启动接管。", cx);
            return;
        }
        let name = self.environment_display_name(&distro_id);
        match self.phase_for(&distro_id) {
            "unknown" => {
                self.fail(
                    "后台状态未确认，请先点底部状态栏最左边的后台图标重新连接。",
                    cx,
                );
                return;
            }
            "idle" => {}
            _ => {
                self.fail(format!("{name} 已经在接管或需要恢复。"), cx);
                return;
            }
        }
        if let Some(message) = self.unsaved_message() {
            self.fail(message, cx);
            return;
        }
        let kind = Kind::Start;
        self.pending_prepare = None;
        self.kernel_prepare_offered = false;
        self.nftables_install_offered = false;
        let (target, port) = match self.start_selection(&distro_id) {
            Ok(value) => value,
            Err(error) => {
                self.fail(error, cx);
                return;
            }
        };
        let Some(generation) = self.generation_for(&target) else {
            self.fail(
                "后台状态未确认，请先点底部状态栏最左边的后台图标重新连接。",
                cx,
            );
            return;
        };
        self.preflight = None;
        self.pending_prepare = Some(PendingPrepare {
            kind,
            generation,
            target: target.clone(),
            port,
        });
        self.send(
            Kind::Preflight,
            json!({"command":"preflight","target":target,"port":port}),
            cx,
        );
    }

    /// 启动前预检发现目标没有 nft 命令时，询问是否用 apt 装上 nftables（决策 41）；
    /// 确认后由 InstallNftables 的结果处理重新预检。
    pub(crate) fn prompt_nftables_install(
        &mut self,
        pending: PendingPrepare,
        cx: &mut Context<Self>,
    ) {
        let target_name = self.environment_display_name(&pending.target);
        self.notice = format!("预检未通过：{target_name} 里没有 nft 命令。");
        self.error = true;
        self.confirmation = Some(Confirmation {
            kind: Kind::InstallNftables,
            generation: pending.generation,
            request: json!({
                "command":"install_nftables",
                "target":pending.target.clone(),
                "confirm":true
            }),
            message: format!(
                "接管的规则要用 nft 命令写进 {target_name} 里，它还没装 nftables。是否现在以 root 在 {target_name} 里运行 apt-get install nftables？会从这个发行版自己的网络下载软件包，通常不到一分钟；只装这一个包，不改别的设置，也不启动接管。装好后自动重新预检。"
            ),
            exit: false,
            queue: Vec::new(),
        });
        self.pending_prepare = Some(pending);
        self.confirmation_pending = true;
        cx.notify();
    }

    /// 启动前预检发现目标内核缺少所需能力时，把「加载目标已有模块」作为一次
    /// 确认，而不是常驻按钮；确认后由 PrepareKernel 的结果处理重新预检。
    pub(crate) fn prompt_kernel_prepare(
        &mut self,
        pending: PendingPrepare,
        blockers: &[String],
        cx: &mut Context<Self>,
    ) {
        let PendingPrepare {
            kind,
            generation,
            target,
            port,
        } = pending;
        let target_name = self.environment_display_name(&target);
        let reason = if blockers
            .iter()
            .any(|item| item == super::backend::NFT_COMPAT_UNVERIFIED)
        {
            format!("无法确认 {target_name} 的内核已启用写入接管规则所需的 nft_compat。")
        } else {
            format!("预检发现 {target_name} 缺少所需的内核能力。")
        };
        self.notice = reason.clone();
        self.error = true;
        self.confirmation = Some(Confirmation {
            kind: Kind::PrepareKernel,
            generation,
            request: json!({
                "command":"prepare_kernel",
                "target":target.clone(),
                "confirm":true
            }),
            message: format!(
                "{reason}是否现在加载发行版已有的模块、注册空的 filter/nat 表，并设置开机自动加载？程序会写入 /etc/modules-load.d/wsl-proxy.conf 和一个注册空表的 systemd 服务。这些文件会保留在发行版里，可手工删除。此操作不会安装软件包或启动接管。"
            ),
            exit: false,
            queue: Vec::new(),
        });
        self.pending_prepare = Some(PendingPrepare {
            kind,
            generation,
            target,
            port,
        });
        self.confirmation_pending = true;
        cx.notify();
    }

    /// 只在空闲时可用。清空别名记录可能让旧别名分给别的域名，先确认。
    pub(crate) fn prepare_reset_dns_aliases(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.locked() {
            return;
        }
        if !self.owned_sessions().is_empty() || !self.status_valid || self.vm.in_use() {
            self.fail("请先停止全部环境的接管并恢复直连，再重置 DNS 别名。", cx);
            return;
        }
        let Some(generation) = self.generation() else {
            self.fail(
                "后台状态未确认，请先点底部状态栏最左边的后台图标重新连接。",
                cx,
            );
            return;
        };
        self.confirmation = Some(Confirmation {
            kind: Kind::ResetDnsAliases,
            generation,
            request: json!({"command":"reset_dns_aliases","confirm":true}),
            message: "将清空白名单域名的 DNS 别名记录（包括没写完的那次修改），只在提示 DNS 别名号段已用完或别名记录异常时使用。重置后旧别名可能分给别的域名：请先确认目标发行版里没有还在用旧解析结果的程序，例如重启目标发行版，或等几分钟再重置。".into(),
            exit: false,
            queue: Vec::new(),
        });
        self.open_confirmation_dialog(window, cx);
        cx.notify();
    }

    pub(crate) fn confirm(&mut self, cx: &mut Context<Self>) {
        let Some(confirmation) = self.confirmation.take() else {
            return;
        };
        self.confirmation_pending = false;
        if confirmation.kind == Kind::ResetDnsAliases && self.vm.in_use() {
            self.fail("请先停止虚拟机接管，再重置 DNS 别名。", cx);
            return;
        }
        if self.confirmation_generation(&confirmation.request) != Some(confirmation.generation) {
            self.fail("确认期间后台状态已变化，请刷新后重试。", cx);
            return;
        }
        self.stopping_all = confirmation.kind == Kind::Stop
            && (confirmation.exit || !confirmation.queue.is_empty());
        let epoch = self.epoch;
        self.send(confirmation.kind, confirmation.request, cx);
        // Only an accepted stop can start the exit or stop-all sequence.
        let sent = self.epoch != epoch && (self.busy.is_some() || self.target_ops.active());
        self.stopping_all &= sent;
        self.stop_queue = if sent { confirmation.queue } else { Vec::new() };
        self.exiting = confirmation.exit && sent;
    }

    /// 检查 WSL 平台：进入设置页和点「检查」时调用。只读，不占界面，不发页面提示。
    pub(crate) fn check_wsl_platform(&mut self, cx: &mut Context<Self>) {
        if self.wsl_platform_checking || self.busy.is_some() {
            return;
        }
        // 后台状态未确认时检查发不出去；在卡片上说明原因，免得「检查」按钮点了没反应。
        if !self.status_valid {
            self.wsl_platform_error =
                Some("后台状态未确认，暂时无法检查；请先点底部状态栏的后台图标重新连接。".into());
            cx.notify();
            return;
        }
        self.send(Kind::WslPlatform, json!({"command":"wsl_platform"}), cx);
    }

    /// 升级 WSL 会替换 WSL 包并可能重启 WSL，先说明影响再交给后台任务。
    pub(crate) fn prompt_wsl_update(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.management_locked() {
            return;
        }
        if !self.idle() {
            self.fail("请先停止接管并恢复直连，再升级 WSL。", cx);
            return;
        }
        let report = self.wsl_platform.clone();
        if report
            .as_ref()
            .is_some_and(|report| report["wsl"]["installed"].as_bool() == Some(false))
        {
            self.fail(
                "没有找到 wsl.exe，请先安装 Windows Subsystem for Linux。",
                cx,
            );
            return;
        }
        let version = report
            .as_ref()
            .and_then(|report| report["wsl"]["version"].as_str())
            .unwrap_or("未读取");
        // 没检查过平台时不知道权限，不能当成标准用户。
        let elevated = report
            .as_ref()
            .and_then(|report| report["elevated"].as_bool());
        let mut message = format!(
            "将运行 wsl --update 升级 WSL 平台（当前 WSL {version}）。它会替换 WSL 包，并可能重启 WSL：所有发行版里的程序和后台服务都会停止。不修改发行版里的文件和配置，也不启动接管。\n\n升级可能要很久，最多等 30 分钟；超过 30 分钟会结束 wsl --update，WSL 可能停在升级到一半。等待期间请不要关闭本程序、不要退出后台，也不要做别的环境操作，否则结果可能看不到或被误报为失败。如果升级失败、超时或没看到结果，请在 PowerShell 里运行 wsl --version 核对版本，必要时自己再运行一次 wsl --update。"
        );
        match elevated {
            Some(false) => {
                message.push_str("当前以标准用户运行，Windows 可能弹出管理员权限提示。");
            }
            None => message.push_str("还没有读到当前权限，Windows 可能弹出管理员权限提示。"),
            Some(true) => {}
        }
        let ok_view = cx.entity().clone();
        let cancel_view = ok_view.clone();
        let spec =
            MessageDialog::confirm("wsl-update", "升级 WSL 平台", "升级", move |_, cx| {
                ok_view.update(cx, |this, cx| {
                    this.send(
                        Kind::WslUpdate,
                        json!({"command":"wsl_platform_update","confirm":true}),
                        cx,
                    );
                });
            })
            .on_cancel(move |_, cx| cancel_view.update(cx, |_this, cx| cx.notify()));
        window.open_dialog(cx, move |dialog, _, cx| {
            spec.render(dialog, div().text_sm().child(message.clone()), cx)
        });
    }

    /// 检测住宅代理：用已保存的配置，从 Windows 直连和经宿主 SOCKS5 各登录一次。
    /// 直连那一路会把账号密码不经前置代理发出去，先说明再发。
    pub(crate) fn prompt_residential_probe(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.locked() || self.residential_probe_checking {
            return;
        }
        if !self.status_valid {
            self.fail(
                "后台状态未确认，暂时无法检测；请先点底部状态栏的后台图标重新连接。",
                cx,
            );
            return;
        }
        // 检测只读配置库，输入框里没保存的值不会被用上。
        if self.unsaved.contains(SaveScope::Environment)
            || self.unsaved.contains(SaveScope::Settings)
        {
            self.fail(
                "住宅代理或设置有未保存的修改；检测只用已保存的配置，请先保存。",
                cx,
            );
            return;
        }
        let Some(distro_id) = self.selected.clone() else {
            return;
        };
        if !self.profile_exists || !residential_configured(self.selected_row()) {
            self.fail(
                "这个环境还没有保存住宅代理，或者代理链设置还没保存过；请先保存。",
                cx,
            );
            return;
        }
        let residential = self.selected_residential();
        let credentials = if saved_residential_protocol(&residential) == "http" {
            "HTTP 代理的用户名和密码只做 Base64 编码，等于明文"
        } else {
            "SOCKS5 的用户名和密码是明文"
        };
        let lookup = if residential["ip"]
            .as_str()
            .is_some_and(|ip| ip.trim().parse::<std::net::Ipv4Addr>().is_err())
        {
            "服务器填的是域名，直连那一路还会用本机 DNS 查它的地址。"
        } else {
            ""
        };
        let message = format!(
            "将用这个环境已保存的住宅代理检测两条路：一条从 Windows 直接连住宅服务器，一条经宿主 SOCKS5 连过去。两条都会登录，并让住宅代理连一次 DNS 上游，各自最多 8 秒。直连那一条不经前置代理：{credentials}，会经本地网络直接发出，住宅服务商会看到本机公网 IP，但最终网站仍由住宅代理出站。{lookup}检测不改变接管状态和规则。"
        );
        let ok_view = cx.entity().clone();
        let cancel_view = ok_view.clone();
        let spec = MessageDialog::confirm(
            "residential-probe",
            "检测住宅代理",
            "检测",
            move |_, cx| {
                let distro_id = distro_id.clone();
                ok_view.update(cx, move |this, cx| {
                    this.send(
                        Kind::ResidentialProbe,
                        json!({"command":"residential_probe","confirm":true,"distro_id":distro_id}),
                        cx,
                    );
                });
            },
        )
        .on_cancel(move |_, cx| cancel_view.update(cx, |_this, cx| cx.notify()));
        window.open_dialog(cx, move |dialog, _, cx| {
            spec.render(dialog, div().text_sm().child(message.clone()), cx)
        });
    }

    /// 托盘「退出」。总要用户先确认：空闲或状态未知时问一句是否退出，确认后请求
    /// 关闭后台，由后台自己核对是否空闲；接管中或需要恢复时确认框说明会先停止并恢复
    /// 直连，停止成功、后台回到空闲后再关闭后台。任何一步没成功，程序都不退出，并提示原因。
    pub(crate) fn request_exit(&mut self, cx: &mut Context<Self>) {
        if self.management_locked() || self.target_ops.active() {
            self.fail("当前操作还没完成，程序没有退出；完成后再从托盘退出。", cx);
            return;
        }
        if self.vm.in_use() {
            self.fail("虚拟机仍在接管或需要恢复，请先停止并确认隔离。", cx);
            return;
        }
        if super::backend::external_owner() || matches!(self.phase(), "idle" | "unknown") {
            // 由 tick 在加载框关掉后打开确认框（打开对话框要用 `Window`）。
            self.exit_confirm_pending = true;
            cx.notify();
            return;
        }
        self.request_stop_and_exit(cx);
    }

    fn return_to_drafts(&mut self, drafts: Unsaved, cx: &mut Context<Self>) {
        let page = match self.page {
            Page::Environment if drafts.environment => return,
            Page::Policy if drafts.policy => return,
            Page::Settings if drafts.settings => return,
            _ if drafts.environment => Page::Environment,
            _ if drafts.policy => Page::Policy,
            _ if drafts.settings => Page::Settings,
            _ => return,
        };
        self.open_page(page, cx);
    }

    /// 空闲时的退出确认框。
    pub(crate) fn open_exit_confirm_dialog(&self, window: &mut Window, cx: &mut Context<Self>) {
        let drafts = self.drafts_before_leaving(cx);
        let pages = drafts.pages();
        let view = cx.entity().clone();
        let action = if pages.is_some() {
            "放弃修改并退出"
        } else {
            "退出"
        };
        let mut spec = MessageDialog::confirm("exit", "退出 WSL Proxy", action, move |_, cx| {
            view.update(cx, |this, cx| this.exit_confirmed(cx));
        });
        let mut message = if super::backend::external_owner() {
            "将关闭本次打开的界面，保留已连接的 WSL 后台和它管理的会话。"
        } else {
            "会关闭后台、状态岛和应用窗口，程序完全退出。"
        }
        .to_owned();
        if let Some(pages) = pages {
            message.push_str(&format!("\n\n{pages}有未保存的修改，退出后会丢失。"));
            let view = cx.entity().clone();
            spec = spec
                .cancel_text("返回编辑")
                .danger()
                .on_cancel(move |_, cx| {
                    view.update(cx, |this, cx| this.return_to_drafts(drafts, cx));
                });
        }
        window.open_dialog(cx, move |dialog, _, cx| {
            spec.render(dialog, div().text_sm().child(message.clone()), cx)
        });
    }

    /// 用户在退出确认框里点了「退出」。确认框开着的时候状态可能变了（例如别处启动了
    /// 接管），所以按现在的状态再判断一次；已经不空闲就改走停止并退出的确认。
    fn exit_confirmed(&mut self, cx: &mut Context<Self>) {
        if self.management_locked() || self.target_ops.active() {
            self.fail("当前操作还没完成，程序没有退出；完成后再从托盘退出。", cx);
            return;
        }
        if self.vm.in_use() {
            self.fail("虚拟机状态已变化，程序没有退出。", cx);
            return;
        }
        if super::backend::external_owner() {
            if !super::tray::quit_application() {
                cx.quit();
            }
        } else if matches!(self.phase(), "idle" | "unknown") {
            self.send_shutdown(cx);
        } else {
            self.request_stop_and_exit(cx);
        }
    }

    /// 有接管或需要恢复时的退出：先确认停止全部接管并恢复直连。
    fn request_stop_and_exit(&mut self, cx: &mut Context<Self>) {
        let Some(confirmation) = self.stop_all_confirmation(true) else {
            self.fail(
                "后台状态未确认，程序没有退出；请先点底部状态栏最左边的后台图标重新连接。",
                cx,
            );
            return;
        };
        self.confirmation = Some(confirmation);
        // 由 tick 在加载框关掉后再打开，免得被同一帧关加载框时一并关掉。
        self.confirmation_pending = true;
        cx.notify();
    }

    /// 发出关闭后台请求。连发都发不出去（界面的通信线程已退出）时，
    /// 后台状态无从确认，交给用户决定是否只退出界面。
    fn send_shutdown(&mut self, cx: &mut Context<Self>) {
        if self.vm.in_use() {
            self.exiting = false;
            self.fail("虚拟机状态已变化，程序没有退出。", cx);
            return;
        }
        self.send(Kind::Shutdown, json!({"command":"shutdown_daemon"}), cx);
        self.exiting = self.reading;
        if !self.exiting {
            self.exit_anyway_pending = true;
        }
    }

    /// 退出流程中的停止有了结果。停止成功且后台回到空闲才关闭后台；
    /// 否则结束退出流程，保留原因提示，程序继续运行。
    pub(crate) fn continue_exit_after_stop(&mut self, succeeded: bool, cx: &mut Context<Self>) {
        if succeeded && self.idle() {
            self.send_shutdown(cx);
            return;
        }
        self.exiting = false;
        let reason = if succeeded {
            "停止后后台没有回到空闲状态，请到首页查看各环境的状态。".to_owned()
        } else {
            self.notice.clone()
        };
        self.fail(format!("程序没有退出。{reason}"), cx);
    }

    /// 关闭后台的结果。成功（或后台本来就不在运行）就退出程序。
    /// 后台拒绝关闭（仍在接管、需要恢复或有环境操作）时不退出，提示原因并重新读取状态。
    /// 联系不上后台时无法确认它是否还在运行，由用户决定是否只退出界面，避免程序无法退出。
    pub(crate) fn finish_exit(&mut self, result: Result<Value, String>, cx: &mut Context<Self>) {
        match result {
            // 后台进程已经不在（例如接管中崩溃或被结束）：没有谁关闭过接管，
            // 它最后报告的阶段不是空闲时，目标里的规则可能还在，不能说成「已关闭」。
            Ok(value)
                if value["absent"] == true
                    && self.status()["phase"]
                        .as_str()
                        .is_some_and(|phase| phase != "idle") =>
            {
                self.exiting = false;
                self.fail(
                    "后台已经不在运行，而它最后报告的状态不是空闲，接管可能没有停止，程序没有退出。请点底部状态栏最左边的后台图标重新连接，再停止接管。",
                    cx,
                );
                self.exit_anyway_reason = Some((
                    "后台已经不在运行",
                    "后台最后报告的状态是接管中或需要恢复，之后进程没了，没有人停止过接管：目标 WSL 里的接管规则可能还在，新连接会不通。重新打开程序（或点「刷新」）会重新拉起后台，再停止接管就能恢复直连。仍然退出的话，只关闭界面。",
                ));
                self.exit_anyway_pending = true;
            }
            Ok(_) => {
                self.notice = "后台已关闭，正在退出。".into();
                self.error = false;
                if !super::tray::quit_application() {
                    cx.quit();
                }
            }
            // 后台的拒绝已由 `backend::request` 译成中文；`ipc_` 开头的只会是通信失败。
            Err(error) if error.starts_with("ipc_") => {
                self.exiting = false;
                self.fail("联系不上后台，无法确认它是否还在运行，程序没有退出。", cx);
                self.exit_anyway_pending = true;
            }
            Err(error) => {
                self.exiting = false;
                self.fail(
                    format!("程序没有退出。{}", super::backend::humanize_error(&error)),
                    cx,
                );
                self.send(Kind::Status, json!({"command":"status"}), cx);
            }
        }
    }

    pub(crate) fn open_exit_anyway_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (title, description) = self.exit_anyway_reason.take().unwrap_or((
            "联系不上后台",
            "无法确认后台是否还在运行。仍然退出的话，只关闭界面：后台如果还在运行会保留，接管不会停止。之后可以重新打开程序再从托盘退出。",
        ));
        let spec = MessageDialog::confirm("exit-anyway", title, "仍然退出界面", |_, cx| {
            if !super::tray::quit_application() {
                cx.quit();
            }
        });
        window.open_dialog(cx, move |dialog, _, cx| {
            spec.render(dialog, div().text_sm().child(description), cx)
        });
    }

    pub(crate) fn probe(&mut self, cx: &mut Context<Self>) {
        // 托盘也能触发检测。确认框开着时发出修改类请求会清掉待确认的操作，
        // 之后点「确认」不会有任何反应，所以先拒绝。
        if self.locked() {
            self.fail(
                "当前有操作在进行或等待确认，完成或取消后再检测公网出口。",
                cx,
            );
            return;
        }
        // 只有一个完整接管的环境时直接检测。多个目标由连接页菜单选择。
        let Some(scope) = self
            .owned_sessions()
            .into_iter()
            .find(|session| session["phase"] == "forwarding_managed")
            .and_then(|session| session["scope"].as_str().map(str::to_owned))
        else {
            self.fail("只有接管中的环境才能检测公网出口。", cx);
            return;
        };
        self.probe_session(&scope, cx);
    }

    /// 保存一页：规则页、设置页只发这一页的输入，其他页的字段用已保存的值；
    /// 环境页只保存正在看的那个环境的住宅代理和入口端口。
    pub(crate) fn save(&mut self, scope: SaveScope, cx: &mut Context<Self>) {
        let request = match scope {
            SaveScope::Environment => match self.environment_request(cx) {
                Ok(request) => request,
                Err(error) => {
                    self.pending_edit = None;
                    self.save_notice = Some(Err(super::backend::humanize_error(&error)));
                    cx.notify();
                    return;
                }
            },
            SaveScope::Policy => self.page_request(PageDraft::Policy, cx),
            SaveScope::Settings => match self.limits_valid(cx) {
                Ok(()) => self.page_request(
                    PageDraft::Settings {
                        fake_ip: self.fake_ip_draft,
                    },
                    cx,
                ),
                // 校验结果和保存结果一样，用保存结果通知弹出。
                Err(error) => {
                    self.save_notice = Some(Err(super::backend::humanize_error(error)));
                    cx.notify();
                    return;
                }
            },
        };
        self.send_save(scope, request, cx);
    }

    fn page_request(&self, page: PageDraft, cx: &App) -> Value {
        let saved = Saved {
            profile: &self.profile,
            revision: &self.revision,
        };
        save_request(&saved, page, |field| {
            Self::field_value(self.profile_input(field), cx)
        })
    }

    /// 环境页的保存请求；输入框的值不合格时返回原因。
    fn environment_request(&self, cx: &App) -> Result<Value, String> {
        let distro_id = self.selected.clone().ok_or("请先选一个环境。")?;
        let residential = self.residential_draft(cx)?;
        let revision = self
            .selected_row()
            .map(|row| row["revision"].clone())
            .unwrap_or(Value::Null);
        // 入口端口由后台沿用或分配，界面上不设置。
        Ok(environment_save_request(
            &distro_id,
            residential,
            None,
            &revision,
        ))
    }

    /// 把旧版本留下的那一份住宅代理分给正在看的环境，或者丢掉它。
    pub(crate) fn settle_unassigned_residential(&mut self, assign: bool, cx: &mut Context<Self>) {
        if self.locked() {
            return;
        }
        if self.unsaved.contains(SaveScope::Environment) {
            self.fail("这个环境的住宅代理有未保存的修改，请先保存。", cx);
            return;
        }
        let request = match (assign, self.selected.clone()) {
            (true, Some(distro_id)) => {
                json!({"command":"environment_residential_assign","distro_id":distro_id})
            }
            (true, None) => return,
            (false, _) => json!({"command":"environment_residential_discard"}),
        };
        if !self.send_save(SaveScope::Environment, request, cx) {
            self.fail("有操作正在进行，请稍后再试。", cx);
        }
    }

    /// 发出一页的保存。有别的操作在进行、请求没有发出时返回 `false`。
    pub(crate) fn send_save(
        &mut self,
        scope: SaveScope,
        request: Value,
        cx: &mut Context<Self>,
    ) -> bool {
        // 发出的修改类请求都会让 `epoch` 加一；没加说明请求被丢弃了，
        // 这时可能还有一次保存在途，不能覆盖它记下的页面。
        let epoch = self.epoch;
        let previous = self.saving.replace(scope);
        self.send(Kind::Save, request, cx);
        let sent = self.epoch != epoch;
        if !sent {
            self.saving = previous;
        }
        sent
    }

    /// 新建环境还缺什么必填项；都填了时为 `None`。
    pub(crate) fn create_missing(&self, cx: &App) -> Option<&'static str> {
        let filled = |field: &Field| !Self::field_value(field, cx).trim().is_empty();
        if !filled(&self.fields.environment_username) || !filled(&self.fields.environment_password)
        {
            return Some("新增环境需要默认用户名和密码。");
        }
        if !self
            .residential_inputs()
            .into_iter()
            .all(|(field, _)| filled(field))
        {
            return Some("新增环境需要填写住宅代理：服务器、端口、用户名和密码。");
        }
        None
    }

    pub(crate) fn environment_create(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.vm.editing() {
            self.fail("请先完成或取消 Hyper-V 配置。", cx);
            return;
        }
        self.vm.selected = false;
        if self.management_locked() {
            return;
        }
        self.environment_editor = Some(EnvironmentEditor::Create);
        self.environment_edit_target = None;
        self.environment_selected = None;
        self.select_environment(None, window, cx);
        self.environment_detail = None;
        self.detail_requests.cancel();
        self.environment_backup_target = None;
        self.backup_result_path = None;
        self.environment_zsh = true;
        self.environment_chrome = true;
        self.environment_chinese = true;
        self.fields.environment_name.set_value("", window, cx);
        self.fields.environment_hostname.set_value("", window, cx);
        self.fields
            .environment_distribution
            .set_value(DEFAULT_DISTRIBUTION, window, cx);
        self.environment_distribution_select
            .update(cx, |state, cx| {
                state.set_selected_value(&DEFAULT_DISTRIBUTION, window, cx);
            });
        self.fields.environment_install.set_value("", window, cx);
        self.fields.environment_backup.set_value("", window, cx);
        self.fields
            .environment_username
            .set_value(DEFAULT_USER, window, cx);
        self.fields.environment_password.set_value("", window, cx);
        self.fields.environment_timezone.set_value("", window, cx);
        self.environment_backup_target = None;
        self.notice = "选择发行版、安装目录、默认用户和主机名，然后创建环境。".into();
        self.error = false;
        cx.notify();
    }

    pub(crate) fn environment_edit(
        &mut self,
        name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.management_locked() {
            return;
        }
        self.environment_detail = None;
        self.environment_editor = Some(EnvironmentEditor::Edit);
        self.environment_edit_target = Some(name.clone());
        self.environment_selected = Some(name.clone());
        self.select_environment(Some(&name), window, cx);
        self.fields
            .environment_name
            .set_value(name.clone(), window, cx);
        self.fields.environment_hostname.set_value("", window, cx);
        self.fields
            .environment_distribution
            .set_value(DEFAULT_DISTRIBUTION, window, cx);
        self.fields.environment_install.set_value("", window, cx);
        self.fields.environment_backup.set_value("", window, cx);
        self.fields.environment_username.set_value("", window, cx);
        self.fields.environment_password.set_value("", window, cx);
        self.fields.environment_timezone.set_value("", window, cx);
        self.send(
            Kind::EnvironmentView,
            json!({"command":"environment_view","name":name,"wake":true}),
            cx,
        );
    }

    pub(crate) fn environment_view(
        &mut self,
        name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.vm.editing() {
            self.fail("请先完成或取消 Hyper-V 配置。", cx);
            return;
        }
        if self.locked() {
            return;
        }
        if self
            .environment_task
            .as_ref()
            .is_some_and(|task| task.matches(&name))
        {
            return;
        }
        if self.environment_editor.is_some() {
            if self.drafts_before_leaving(cx).environment {
                self.prompt_leave_editor(name, window, cx);
                return;
            }
            self.environment_cancel(window, cx);
        }
        self.environment_selected = Some(name.clone());
        self.select_environment(Some(&name), window, cx);
        self.environment_editor = None;
        self.vm.selected = false;
        self.environment_edit_target = None;
        self.environment_detail = None;
        self.fields.environment_backup.set_value("", window, cx);
        self.fields.environment_timezone.set_value("", window, cx);
        self.environment_backup_target = None;
        self.send(
            Kind::EnvironmentView,
            json!({"command":"environment_view","name":name}),
            cx,
        );
    }

    /// 新增环境必须显式提交，切换时只允许继续填写或放弃。编辑时另有保存选项。
    /// 保存后留在表单里，存好了再点别的环境；丢弃则关掉表单、打开点的那个环境。
    fn prompt_leave_editor(&mut self, next: String, window: &mut Window, cx: &mut Context<Self>) {
        if self.environment_editor == Some(EnvironmentEditor::Create) {
            let view = cx.entity().clone();
            let spec = MessageDialog::confirm(
                "environment-discard-create",
                "放弃新增环境的草稿？",
                "放弃草稿",
                move |window, cx| {
                    view.update(cx, |this, cx| {
                        this.environment_cancel(window, cx);
                        this.environment_view(next.clone(), window, cx);
                    });
                },
            )
            .cancel_text("继续填写")
            .danger();
            window.open_dialog(cx, move |dialog, _, cx| {
                spec.render(
                    dialog,
                    div().text_sm().child("切换环境会清空已填写的内容。"),
                    cx,
                )
            });
            return;
        }
        let current = self
            .environment_edit_target
            .as_deref()
            .map(|target| self.environment_display_name(target))
            .unwrap_or_else(|| "这个环境".to_owned());
        let message = format!("保存后可再次切换环境。丢弃修改将直接打开 {next}。");
        let save_view = cx.entity().clone();
        let discard_view = save_view.clone();
        let spec = MessageDialog::confirm(
            "environment-leave",
            format!("{current} 有未保存的修改"),
            "保存",
            move |window, cx| {
                save_view.update(cx, |this, cx| this.environment_submit(window, cx));
            },
        )
        .secondary("丢弃修改", move |window, cx| {
            let next = next.clone();
            discard_view.update(cx, |this, cx| {
                this.environment_cancel(window, cx);
                this.environment_view(next, window, cx);
            });
        });
        window.open_dialog(cx, move |dialog, _, cx| {
            spec.render(dialog, div().text_sm().child(message.clone()), cx)
        });
    }

    /// 环境页换到另一个环境（`None` 表示不看任何环境）：住宅代理和入口端口输入框换成它
    /// 保存的值，检测结果清掉。`environment_selected` 每次改动都经过这里，`selected`
    /// 才总是详情里显示的那个环境。上一个环境没保存的修改会丢掉，所以提醒一句。
    pub(crate) fn select_environment(
        &mut self,
        name: Option<&str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let id = name.and_then(|name| self.distro_id(name));
        if id.as_deref().map(str::to_ascii_lowercase)
            == self.selected.as_deref().map(str::to_ascii_lowercase)
        {
            return;
        }
        if self.unsaved.contains(SaveScope::Environment) {
            let previous = self
                .selected
                .as_deref()
                .map(|id| self.environment_display_name(id))
                .unwrap_or_default();
            self.reminder = Some(super::state::Reminder {
                message: format!("{previous} 的住宅代理有没保存的修改，换环境时已丢弃。"),
                warning: false,
            });
        }
        self.selected = id;
        self.residential_probe = None;
        self.residential_probe_error = None;
        self.residential_probe_at = None;
        self.load_environment_fields(window, cx);
    }

    /// 用户主动打开应用窗口或点击重新读取时可以启动发行版。
    pub(crate) fn refresh_environment_apps(&mut self, cx: &mut Context<Self>) {
        self.request_environment_apps(true, cx);
    }

    pub(super) fn refresh_open_launcher(&mut self, cx: &mut Context<Self>) {
        if super::launcher::is_open() {
            self.request_environment_apps(false, cx);
        }
    }

    fn request_environment_apps(&mut self, wake: bool, cx: &mut Context<Self>) {
        if self.environment_apps_loading {
            return;
        }
        let Some(name) = self
            .environment_detail
            .as_ref()
            .filter(|detail| wake || detail["deferred"] != true)
            .and_then(|detail| detail["name"].as_str())
            .map(str::to_owned)
        else {
            return;
        };
        self.environment_apps_requested = Some(name.clone());
        self.send(
            Kind::EnvironmentApps,
            json!({"command":"environment_apps","name":name,"wake":wake}),
            cx,
        );
    }

    /// 应用列表里这个 ID 的显示名；列表里没有时用 ID 去掉 `.desktop`。
    pub(crate) fn environment_app_name(&self, id: &str) -> String {
        self.environment_apps
            .as_ref()
            .and_then(|apps| apps["apps"].as_array())
            .into_iter()
            .flatten()
            .find(|app| app["id"].as_str() == Some(id))
            .and_then(|app| app["name"].as_str())
            .unwrap_or_else(|| id.trim_end_matches(".desktop"))
            .to_owned()
    }

    /// 详情页的「已安装应用」按钮：打开（或叫到前面）应用窗口，并重读当前环境的列表。
    pub(crate) fn open_app_launcher(&mut self, cx: &mut Context<Self>) {
        if self.environment_detail.is_none() {
            return;
        }
        self.environment_launch_result = None;
        self.refresh_environment_apps(cx);
        let snapshot = self.launcher_snapshot();
        super::launcher::open(cx.entity(), snapshot, cx);
        cx.notify();
    }

    /// 没有环境 ID 或后台状态未确认时，不能推断应用的实际联网方式。
    pub(crate) fn environment_traffic_hint(&self, name: &str) -> Option<&'static str> {
        let id = self.distro_id(name);
        traffic_hint(id.as_deref().map(|id| self.phase_for(id)))
    }

    /// 应用列表所属环境有没有 WSLg。只在确定不可用时返回 `false`；没读到（旧后台、
    /// 详情已换成别的环境）时照样让用户试。
    pub(crate) fn environment_apps_graphics(&self) -> bool {
        let listed = self
            .environment_apps
            .as_ref()
            .and_then(|apps| apps["name"].as_str());
        let detail = self.environment_detail.as_ref();
        let same = listed
            .zip(detail.and_then(|detail| detail["name"].as_str()))
            .is_some_and(|(listed, name)| listed.eq_ignore_ascii_case(name));
        !(same
            && detail.is_some_and(|detail| {
                super::environment_facts::graphics(&detail["features"]) == "WSLg 不可用"
            }))
    }

    /// 在环境里以默认用户启动一个应用。不要求空闲：在接管中的环境里开应用正是用途。
    pub(crate) fn environment_launch(&mut self, app: String, cx: &mut Context<Self>) {
        if self.environment_launching.is_some() || self.busy.is_some() {
            return;
        }
        let Some(name) = self
            .environment_apps
            .as_ref()
            .and_then(|apps| apps["name"].as_str())
            .map(str::to_owned)
        else {
            return;
        };
        self.environment_launching = Some(app.clone());
        self.environment_launch_result = None;
        self.send(
            Kind::EnvironmentLaunch,
            json!({"command":"environment_launch","name":name,"app":app}),
            cx,
        );
    }

    /// 应用窗口顶部的升级按钮：在应用窗口当前的环境里以 root 运行
    /// `apt-get update` 和 `apt-get -y upgrade`（决策 53）。不弹确认框；接管中也能升级，
    /// 下载走这个环境的接管。进度和结果显示在应用窗口里。
    pub(crate) fn environment_upgrade(&mut self, cx: &mut Context<Self>) {
        if self.management_locked()
            || self.detail_requests.loading()
            || self.environment_editor.is_some()
            || self.environment_launching.is_some()
            || self.shortcut_pending.is_some()
        {
            return;
        }
        let Some(name) = self
            .environment_apps
            .as_ref()
            .and_then(|apps| apps["name"].as_str())
            .or_else(|| {
                self.environment_detail
                    .as_ref()
                    .and_then(|detail| detail["name"].as_str())
            })
            .map(str::to_owned)
        else {
            return;
        };
        self.environment_launch_result = None;
        self.send(
            Kind::EnvironmentUpgrade,
            json!({"command":"environment_upgrade","name":name}),
            cx,
        );
    }

    /// 应用窗口右键「放到桌面」（决策 52）：先请后台在环境里查出这个应用的启动命令，
    /// 回来后在本机写快捷方式（见 [`Self::accept_app_command`]）。
    pub(crate) fn environment_app_to_desktop(&mut self, app: String, cx: &mut Context<Self>) {
        if self.shortcut_pending.is_some() || self.environment_launching.is_some() {
            return;
        }
        let Some(name) = self
            .environment_apps
            .as_ref()
            .and_then(|apps| apps["name"].as_str())
            .map(str::to_owned)
        else {
            return;
        };
        self.shortcut_pending = Some(app.clone());
        self.environment_launch_result = None;
        self.send(
            Kind::EnvironmentAppCommand,
            json!({"command":"environment_app_command","name":name,"app":app}),
            cx,
        );
        cx.notify();
    }

    /// 后台查出了启动命令：在后台线程里通过 Windows Shell COM 写快捷方式，
    /// 写完把结果显示在应用窗口里。
    pub(crate) fn accept_app_command(
        &mut self,
        result: Result<Value, String>,
        cx: &mut Context<Self>,
    ) {
        let Some(app) = self.shortcut_pending.clone() else {
            return;
        };
        let label = self.environment_app_name(&app);
        let value = match result {
            Ok(value) => value,
            Err(error) => {
                self.shortcut_pending = None;
                self.environment_launch_result = Some(Err(format!(
                    "没能把 {label} 放到桌面：{}",
                    super::backend::humanize_error(&error)
                )));
                return;
            }
        };
        let distro = value["name"].as_str().unwrap_or_default().to_owned();
        let argv: Vec<String> = value["argv"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|arg| arg.as_str().map(str::to_owned))
            .collect();
        let icon = self
            .environment_apps
            .as_ref()
            .and_then(super::launcher::tiles)
            .and_then(|tiles| tiles.into_iter().find(|tile| tile.id == app))
            .and_then(|tile| tile.icon);
        let distro_icon = self
            .distributions
            .iter()
            .find(|entry| entry["name"].as_str() == Some(distro.as_str()))
            .and_then(|distro| distro["base_path"].as_str())
            .and_then(|base| self.distro_icon(base));
        let request = super::shortcut::Request {
            distro,
            app_name: label.clone(),
            app_id: app,
            argv,
            icon,
            distro_icon,
        };
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { super::shortcut::create(&request) })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.shortcut_pending = None;
                this.environment_launch_result = Some(match result {
                    Ok(_) => Ok(format!("已把 {label} 放到桌面")),
                    Err(error) => Err(format!("没能把 {label} 放到桌面：{error}")),
                });
                cx.notify();
            });
        })
        .detach();
    }

    /// 应用窗口右键「隐藏」/「取消隐藏」（决策 52）：按环境记住，存进注册表的偏好。
    pub(crate) fn toggle_app_hidden(&mut self, app: String, cx: &mut Context<Self>) {
        let Some(id) = self
            .environment_apps
            .as_ref()
            .and_then(|apps| apps["name"].as_str())
            .and_then(|name| self.distro_id(name))
        else {
            return;
        };
        let hidden = self.hidden_apps.entry(id.clone()).or_default();
        if !hidden.remove(&app) {
            hidden.insert(app);
        }
        if hidden.is_empty() {
            self.hidden_apps.remove(&id);
        }
        if let Err(error) = super::launcher::save_hidden_apps(&self.hidden_apps) {
            self.environment_launch_result = Some(Err(format!(
                "隐藏的应用没能记下来，下次打开会恢复原样：{error}"
            )));
        }
        cx.notify();
    }

    /// 后台确认正在接管时的接管目标（`active_target`，发行版 ID 或名称）；其余情况为空。
    pub(crate) fn island_target(&self) -> Option<&str> {
        if !self.status_valid || self.phase() != "forwarding_managed" {
            return None;
        }
        self.status()["active_target"].as_str()
    }

    /// 每次刷新调用：接管目标变了就换一份岛上的应用列表并读一次，接管结束就清空。
    /// 清空要紧：图标是 `\\wsl.localhost` 下的文件，停止后还去读会把发行版又拉起来。
    pub(crate) fn sync_island_apps(&mut self, cx: &mut Context<Self>) {
        if self.island_target() == self.island_apps_for.as_deref() {
            return;
        }
        let target = self.island_target().map(str::to_owned);
        self.island_apps = None;
        self.island_apps_error = None;
        self.island_apps_for = target;
        if self.island_apps_for.is_some() {
            self.request_island_apps(cx);
        }
    }

    pub(crate) fn request_island_apps(&mut self, cx: &mut Context<Self>) {
        if self.island_apps_loading {
            return;
        }
        let Some(target) = self.island_apps_for.clone() else {
            return;
        };
        self.island_apps_requested = Some(target.clone());
        self.send(
            Kind::IslandApps,
            json!({"command":"environment_apps","name":target}),
            cx,
        );
    }

    /// 岛上的应用胶囊该画什么。
    pub(crate) fn island_apps_state(&self) -> super::island::Apps {
        use super::island::Apps;
        if let Some(error) = &self.island_apps_error {
            return Apps::Failed(error.clone());
        }
        match &self.island_apps {
            Some(apps) => Apps::Listed(apps.tiles.clone()),
            None => Apps::Loading,
        }
    }

    /// 处理岛上的点击：启动应用，或者重读失败的列表。
    pub(crate) fn handle_island_request(
        &mut self,
        request: super::island::Request,
        cx: &mut Context<Self>,
    ) {
        match request {
            super::island::Request::RetryApps => {
                if self.island_apps_for.is_some() {
                    self.island_apps_error = None;
                    self.request_island_apps(cx);
                }
            }
            super::island::Request::Launch(app) => {
                // 停止、切换进行中阶段还是「接管中」，这时启动的应用可能落在已经恢复直连的
                // 环境里；和环境页一样等操作结束。
                if self.island_launching.is_some() || self.busy.is_some() {
                    return;
                }
                let Some(name) = self.island_apps.as_ref().and_then(|apps| apps.name.clone())
                else {
                    return;
                };
                self.island_launching = Some(app.clone());
                self.send(
                    Kind::IslandLaunch,
                    json!({"command":"environment_launch","name":name,"app":app}),
                    cx,
                );
            }
        }
        cx.notify();
    }

    pub(crate) fn environment_submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.management_locked() {
            return;
        }
        let name = Self::field_value(&self.fields.environment_name, cx);
        if !valid_environment_name(&name) {
            self.fail(
                "环境名称只能使用字母、数字、点、下划线和短横线，且必须以字母或数字开头。",
                cx,
            );
            return;
        }
        let Some(editor) = self.environment_editor else {
            self.fail("请先点击新增环境或编辑。", cx);
            return;
        };
        let (kind, request) = match editor {
            EnvironmentEditor::Create => {
                let distribution = Self::field_value(&self.fields.environment_distribution, cx);
                let install_base = Self::field_value(&self.fields.environment_install, cx);
                let install = Self::environment_install_path(&install_base, &name);
                let username = Self::field_value(&self.fields.environment_username, cx);
                let password = Self::field_value(&self.fields.environment_password, cx);
                let hostname = Self::field_value(&self.fields.environment_hostname, cx);
                if !valid_environment_hostname(&hostname) {
                    self.fail(
                        "主机名只能用字母、数字、点和短横线，每段以字母或数字开头结尾，最长 63 个字符。",
                        cx,
                    );
                    return;
                }
                if distribution.is_empty() || install_base.is_empty() {
                    self.fail("新增环境需要发行版和安装目录。", cx);
                    return;
                }
                if let Some(missing) = self.create_missing(cx) {
                    self.fail(missing, cx);
                    return;
                }
                // 后台线程取得新环境的 ID 后再保存给它。
                match self.residential_draft(cx) {
                    Ok(residential) => self.create_residential = Some(residential),
                    Err(error) => {
                        self.fail(error, cx);
                        return;
                    }
                }
                (
                    Kind::EnvironmentCreate,
                    json!({
                        "command":"environment_create",
                        "name":name,
                        "distribution":distribution,
                        "install_path":install,
                        "username":username,
                        "password":password,
                        "hostname":hostname,
                        "install_zsh":self.environment_zsh,
                        "install_chrome":self.environment_chrome,
                        "install_chinese":self.environment_chinese
                    }),
                )
            }
            EnvironmentEditor::Edit => {
                let target = self
                    .environment_edit_target
                    .clone()
                    .unwrap_or_else(|| name.clone());
                self.submit_environment_edit(target, window, cx);
                return;
            }
        };
        self.send(kind, request, cx);
    }

    pub(crate) fn environment_timezone_save(&mut self, cx: &mut Context<Self>) -> bool {
        if self.management_locked() {
            return false;
        }
        let Some(name) = self.environment_selected.clone().or_else(|| {
            self.environment_detail
                .as_ref()?
                .get("name")?
                .as_str()
                .map(str::to_owned)
        }) else {
            self.dialog_fail("请先选择一个环境。", cx);
            return false;
        };
        let timezone = Self::field_value(&self.fields.environment_timezone, cx);
        if timezone.is_empty() {
            self.dialog_fail("请选择时区。", cx);
            return false;
        }
        self.send(
            Kind::EnvironmentEdit,
            json!({
                "command":"environment_edit",
                "name":name,
                "install_zsh":false,
                "install_chrome":false,
                "install_chinese":false,
                "timezone":timezone
            }),
            cx,
        );
        true
    }

    pub(crate) fn environment_backup(
        &mut self,
        name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.management_locked() {
            return;
        }
        self.environment_backup_target = Some(name);
        self.fields.environment_backup.set_value("", window, cx);
        self.backup_dialog_open = true;
        self.open_backup_dialog(window, cx);
    }

    pub(crate) fn environment_fingerprint_reset(
        &mut self,
        name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.management_locked() || self.fingerprint_dialog_open {
            return;
        }
        self.fields.fingerprint_username.set_value("", window, cx);
        self.fields.fingerprint_hostname.set_value("", window, cx);
        self.dialog_error = None;
        self.fingerprint_dialog_open = true;
        self.open_fingerprint_dialog(name, window, cx);
    }

    pub(crate) fn environment_fingerprint_reset_submit(
        &mut self,
        name: &str,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.management_locked() {
            return false;
        }
        let username = Self::field_value(&self.fields.fingerprint_username, cx);
        if !valid_fingerprint_username(&username) {
            self.dialog_error = Some(
                "用户名只能使用小写字母、数字、下划线或短横线，且必须以小写字母或下划线开头，最长 32 个字符。"
                    .into(),
            );
            cx.notify();
            return false;
        }
        let hostname = Self::field_value(&self.fields.fingerprint_hostname, cx);
        if !valid_fingerprint_hostname(&hostname) {
            self.dialog_error = Some(
                "主机名只能使用字母、数字、点和短横线，每段以字母或数字开头结尾，最长 63 个字符。"
                    .into(),
            );
            cx.notify();
            return false;
        }
        self.dialog_error = None;
        self.send(
            Kind::EnvironmentFingerprintReset,
            json!({
                "command":"environment_fingerprint_reset",
                "name":name,
                "username":username,
                "hostname":hostname,
            }),
            cx,
        );
        true
    }

    pub(crate) fn environment_backup_submit(&mut self, cx: &mut Context<Self>) -> bool {
        if self.management_locked() {
            return false;
        }
        let Some(name) = self.environment_backup_target.clone() else {
            self.dialog_fail("请先选择一个环境。", cx);
            return false;
        };
        let path = Self::field_value(&self.fields.environment_backup, cx);
        if path.is_empty() {
            self.dialog_fail("请填写备份文件路径。", cx);
            return false;
        }
        self.send(
            Kind::EnvironmentBackup,
            json!({"command":"environment_backup","name":name,"backup_path":path}),
            cx,
        );
        true
    }

    pub(crate) fn environment_delete(
        &mut self,
        name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.management_locked() {
            return;
        }
        let ok_view = cx.entity().clone();
        let cancel_view = ok_view.clone();
        let confirm_name = name.clone();
        let spec = MessageDialog::confirm(
            "environment-delete",
            "删除环境",
            "删除",
            move |_, cx| {
                ok_view.update(cx, |this, cx| {
                    this.send(
                        Kind::EnvironmentDelete,
                        json!({
                            "command":"environment_delete",
                            "name":confirm_name.clone()
                        }),
                        cx,
                    );
                });
            },
        )
        // 注销发行版并删除其中全部文件，不可恢复：用危险样式。
        .danger()
        .on_cancel(move |_, cx| cancel_view.update(cx, |_this, cx| cx.notify()));
        let message = format!(
            "将注销 WSL 环境 {name}，环境内的文件和配置都会被删除，无法恢复；需要保留的话先备份。"
        );
        window.open_dialog(cx, move |dialog, _, cx| {
            spec.render(dialog, div().text_sm().child(message.clone()), cx)
        });
    }

    /// 取消编辑：住宅代理输入框还原成已保存的值，免得没保存的修改留着挡住启动（决策 47）。
    pub(crate) fn environment_cancel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.detail_requests.cancel();
        self.environment_editor = None;
        self.environment_edit_target = None;
        self.pending_edit = None;
        self.load_environment_fields(window, cx);
        self.unsaved = self.draft_unsaved(cx);
        self.error = false;
        self.notice = "已取消编辑。".into();
        cx.notify();
    }

    /// 编辑表单的「保存」：住宅代理和组件一起保存（决策 47）。只改了住宅代理时只存它，
    /// 不重装、不重启；要重装组件（会开启 systemd 并重启发行版）时先确认，确认后
    /// 先存住宅代理，存好再重装。
    fn submit_environment_edit(
        &mut self,
        target: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let residential_changed = self.unsaved.contains(SaveScope::Environment);
        let edit_request = json!({
            "command":"environment_edit",
            "name":target.clone(),
            "install_zsh":self.environment_zsh,
            "install_chrome":self.environment_chrome,
            "install_chinese":self.environment_chinese
        });
        if !self.edit_needs_reinstall() {
            if residential_changed {
                self.pending_edit = Some(None);
                self.save(SaveScope::Environment, cx);
            } else {
                self.environment_editor = None;
                self.environment_edit_target = None;
                self.error = false;
                self.notice = "没有需要保存的修改。".into();
                cx.notify();
            }
            return;
        }
        let name = self.environment_display_name(&target);
        let message = if residential_changed {
            format!(
                "将先保存住宅代理，再按当前版本重装勾选的组件、开启 systemd 并重启 {name}，它里面运行的程序都会退出。"
            )
        } else {
            format!(
                "将按当前版本重装勾选的组件、开启 systemd 并重启 {name}，它里面运行的程序都会退出。"
            )
        };
        let view = cx.entity().clone();
        let spec = MessageDialog::confirm(
            "environment-edit",
            format!("重装 {name} 的组件并重启？"),
            "重装并重启",
            move |_, cx| {
                let request = edit_request.clone();
                view.update(cx, |this, cx| {
                    if residential_changed {
                        this.pending_edit = Some(Some(request));
                        this.save(SaveScope::Environment, cx);
                    } else {
                        this.send(Kind::EnvironmentEdit, request, cx);
                    }
                });
            },
        );
        window.open_dialog(cx, move |dialog, _, cx| {
            spec.render(dialog, div().text_sm().child(message.clone()), cx)
        });
    }

    /// 保存编辑表单要不要重装组件：勾选的组件有没装好的，或者 systemd 没在运行。
    /// 没读到环境详情时按要重装算。
    pub(crate) fn edit_needs_reinstall(&self) -> bool {
        use super::environment_facts::{ComponentState, Systemd, chinese, chrome, systemd, zsh};
        let Some(features) = self
            .environment_detail
            .as_ref()
            .map(|detail| &detail["features"])
        else {
            return true;
        };
        [
            (self.environment_zsh, zsh(features)),
            (self.environment_chrome, chrome(features)),
            (self.environment_chinese, chinese(features)),
        ]
        .into_iter()
        .any(|(wanted, component)| wanted && component.state != ComponentState::Ready)
            || systemd(features) != Systemd::Running
    }

    pub(crate) fn environment_pick_install(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let picker = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("选择 WSL 安装目录".into()),
        });
        cx.spawn_in(window, async move |view, cx| match picker.await {
            Ok(Ok(Some(paths))) => {
                if let Some(path) = paths.first() {
                    let path = path.to_string_lossy().into_owned();
                    let _ = view.update_in(cx, |this, window, cx| {
                        this.fields.environment_install.set_value(path, window, cx);
                        cx.notify();
                    });
                }
            }
            Ok(Ok(None)) => {}
            _ => {
                let _ = view.update_in(cx, |this, _, cx| {
                    this.fail("无法打开文件夹选择器，请直接填写绝对路径。", cx)
                });
            }
        })
        .detach();
    }

    pub(crate) fn environment_pick_backup(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let picker = cx.prompt_for_new_path(Path::new("."), Some("wsl-environment.tar"));
        cx.spawn_in(window, async move |view, cx| match picker.await {
            Ok(Ok(Some(path))) => {
                let path = path.to_string_lossy().into_owned();
                let _ = view.update_in(cx, |this, window, cx| {
                    this.fields.environment_backup.set_value(path, window, cx);
                    cx.notify();
                });
            }
            Ok(Ok(None)) => {}
            _ => {
                let _ = view.update_in(cx, |this, _, cx| {
                    this.fail("无法打开保存位置选择器，请直接填写绝对路径。", cx)
                });
            }
        })
        .detach();
    }
}

/// The backend's record scope of a distribution: its registry GUID in lower
/// case without braces (`transition::scope` on the backend side).
pub(crate) fn record_scope(distro_id: &str) -> String {
    distro_id
        .trim()
        .trim_start_matches('{')
        .trim_end_matches('}')
        .to_ascii_lowercase()
}

/// 确认框的标题和确认按钮：标题写要做什么、对哪个环境，按钮写动作本身（决策 48）。
/// `more` 是「停止全部」时这一个之后还要停的环境数。
fn confirmation_wording(kind: Kind, name: Option<String>, more: usize) -> (String, &'static str) {
    let name = name.unwrap_or_else(|| "这个环境".to_owned());
    match kind {
        Kind::Start => (format!("启动 {name} 的接管？"), "启动接管"),
        Kind::Stop if more > 0 => (
            format!("停止全部 {} 个环境的接管并恢复直连？", more + 1),
            "全部停止并恢复直连",
        ),
        Kind::Stop => (format!("停止 {name} 的接管并恢复直连？"), "停止并恢复直连"),
        Kind::Abandon => (format!("放弃 {name} 的接管记录？"), "放弃记录"),
        Kind::ResetDnsAliases => ("重置 DNS 别名？".to_owned(), "重置"),
        _ => ("确认操作？".to_owned(), "确认"),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Kind, confirmation_wording, installed_components, traffic_hint, valid_fingerprint_hostname,
        valid_fingerprint_username,
    };
    use serde_json::json;

    #[test]
    fn only_a_confirmed_idle_environment_is_called_direct() {
        assert!(traffic_hint(Some("idle")).unwrap().contains("直连上网"));
        assert!(traffic_hint(Some("forwarding_managed")).is_none());
        for phase in [
            None,
            Some("unknown"),
            Some("forwarding_scoped"),
            Some("recovery_required"),
            Some("future_phase"),
        ] {
            let hint = traffic_hint(phase).unwrap();
            assert!(!hint.contains("直连上网"), "{phase:?}");
        }
    }

    #[test]
    fn editing_starts_from_installed_components_including_legacy_input_methods() {
        assert_eq!(
            installed_components(&json!({"zsh":true, "input_method":true})),
            [true, false, true]
        );
        assert_eq!(
            installed_components(&json!({"chrome":true, "chinese":true})),
            [false, true, true]
        );
        assert_eq!(installed_components(&json!({})), [false; 3]);
    }

    #[test]
    fn fingerprint_inputs_match_the_guest_validation_rules() {
        for username in ["guest", "_worker", "a-1"] {
            assert!(valid_fingerprint_username(username), "{username}");
        }
        for username in ["", "Guest", "1guest", "guest.name", "guest name"] {
            assert!(!valid_fingerprint_username(username), "{username}");
        }
        for hostname in ["guest-workstation", "Guest.Workstation", "a1"] {
            assert!(valid_fingerprint_hostname(hostname), "{hostname}");
        }
        for hostname in ["", "-guest", "guest-", "guest_name", "guest name"] {
            assert!(!valid_fingerprint_hostname(hostname), "{hostname}");
        }
    }

    #[test]
    fn confirmations_name_the_action_and_the_environment() {
        assert_eq!(
            confirmation_wording(Kind::Stop, Some("Test-Alpha".into()), 0),
            (
                "停止 Test-Alpha 的接管并恢复直连？".to_owned(),
                "停止并恢复直连"
            )
        );
        assert_eq!(
            confirmation_wording(Kind::Stop, Some("Test-Alpha".into()), 2),
            (
                "停止全部 3 个环境的接管并恢复直连？".to_owned(),
                "全部停止并恢复直连"
            )
        );
        assert_eq!(
            confirmation_wording(Kind::Start, Some("Test-Alpha".into()), 0).1,
            "启动接管"
        );
        assert_eq!(
            confirmation_wording(Kind::Abandon, None, 0).0,
            "放弃 这个环境 的接管记录？"
        );
    }
}
