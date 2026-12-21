//! 连接页（连接记录、出口复核、诊断导出）和常驻底栏的现场观测（流量、DNS、转发线程）。
use std::collections::{BTreeSet, HashSet};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::rc::Rc;
use std::time::{SystemTime, UNIX_EPOCH};

use gpui_kit::base::Selectable as _;
use gpui_kit::component::{
    Disableable as _, Sizable as _,
    button::{Button, ButtonGroup},
    menu::{DropdownMenu as _, PopupMenuItem},
};
use gpui_kit::{prelude::*, *};
use serde_json::{Value, json};

use super::backend::{self, Kind};
use super::components::{
    AlertTone, StatusTone, Tip, alert, badge, bytes, design_icon, fact, rate, status_icon,
    truncated,
};
use super::model::{ConnectionFilter, ConnectionRow, UiAction};
use super::state::Desktop;
use super::theme::{
    ACCENT, AMBER, DANGER_BG, INK, MONO_FONT, MUTED, RADIUS_CARD, RADIUS_CONTROL, ROUTE_DIRECT,
    ROUTE_DIRECT_BG, RULE, RUST, SUCCESS_BG, SURFACE, SURFACE_SOFT, TEAL, WARNING_BG,
    app_rgb as rgb,
};

const ROW_HEIGHT: f32 = 48.;
const ENVIRONMENT_WIDTH: f32 = 112.;
const PROTOCOL_WIDTH: f32 = 36.;
const ROUTE_WIDTH: f32 = 72.;
const STATUS_WIDTH: f32 = 84.;
const BYTES_WIDTH: f32 = 96.;
const TIME_WIDTH: f32 = 112.;
fn route_label(route: Option<&str>) -> (&'static str, u32, u32) {
    match route {
        Some("direct") => ("直连", ROUTE_DIRECT, ROUTE_DIRECT_BG),
        Some("residential_direct") => ("住宅直连", TEAL, SUCCESS_BG),
        Some("chain") => ("代理转发", TEAL, SUCCESS_BG),
        Some("dns") => ("DNS", AMBER, WARNING_BG),
        Some("reject") => ("拒绝", RUST, DANGER_BG),
        _ => ("待判定", MUTED, SURFACE_SOFT),
    }
}

fn stage_label(stage: &str) -> &'static str {
    match stage {
        "metadata" => "获取原始目标",
        "policy" => "策略判定",
        "connect" => "建立连接",
        "dns" => "DNS 转发",
        "relay" => "传输",
        _ => "未知阶段",
    }
}

fn status_label(status: &str) -> (&'static str, u32) {
    match status {
        "active" => ("活动", ACCENT),
        "completed" => ("完成", INK),
        "failed" => ("失败", RUST),
        "stopped" => ("已停止", MUTED),
        _ => ("未知", MUTED),
    }
}

fn reason_label(reason: Option<&str>) -> &'static str {
    match reason {
        Some("enumerated_origin") => "诊断目标",
        Some("domain_alias") => "域名例外",
        Some("ip_or_cidr") => "IP / CIDR 例外",
        Some("allowlist_udp") => "例外的 UDP，走代理转发",
        Some("default_chain") => "默认代理转发",
        Some("fake_ip") => "代理转发，住宅解析域名",
        Some("system_dns") => "系统 DNS",
        Some("policy_reject") => "策略拒绝",
        Some("metadata_unavailable") => "目标未识别",
        Some("capacity_limit") => "并发已满",
        Some("peer_busy") => "源端口未释放",
        Some("resource_limit") => "系统资源不足",
        _ => "等待元数据",
    }
}

fn ago(seconds: u64) -> String {
    match seconds {
        0..60 => format!("{seconds} 秒前"),
        60..3600 => format!("{} 分钟前", seconds / 60),
        3600..86400 => format!("{} 小时前", seconds / 3600),
        _ => format!("{} 天前", seconds / 86400),
    }
}

fn duration(milliseconds: u64) -> String {
    let seconds = milliseconds / 1000;
    match seconds {
        0..10 => format!("{:.1} 秒", milliseconds as f64 / 1000.),
        10..60 => format!("{seconds} 秒"),
        60..3600 => format!("{} 分 {} 秒", seconds / 60, seconds % 60),
        _ => format!("{} 时 {} 分", seconds / 3600, seconds % 3600 / 60),
    }
}

fn cell(width: f32) -> Div {
    div().w(px(width)).flex_shrink_0()
}

fn table_header() -> Div {
    div()
        .flex()
        .w_full()
        .h(px(32.))
        .px_2()
        .items_center()
        .gap_3()
        .border_b_1()
        .border_color(rgb(RULE))
        .text_color(rgb(MUTED))
        .child(cell(ENVIRONMENT_WIDTH).child("环境"))
        .child(cell(PROTOCOL_WIDTH).child("协议"))
        .child(div().flex_1().min_w_0().child("目的端 · 判定原因"))
        .child(cell(ROUTE_WIDTH).child("路由"))
        .child(cell(STATUS_WIDTH).child("状态 · 阶段"))
        .child(cell(BYTES_WIDTH).flex().justify_end().child("上行 / 下行"))
        .child(
            cell(TIME_WIDTH)
                .flex()
                .justify_end()
                .child("结束时间 · 时长"),
        )
}

fn connection_row(row: &ConnectionRow) -> Stateful<Div> {
    let (route, route_color, route_background) = route_label(row.route.as_deref());
    let (status, status_color) = status_label(&row.status);
    // 已结束的连接只看结果；活动连接显示当前阶段，失败连接显示失败时所处的阶段。
    let stage = if row.failed() {
        stage_label(row.failure_stage.as_deref().unwrap_or(&row.stage))
    } else if row.active() {
        stage_label(&row.stage)
    } else {
        ""
    };
    let destination = match &row.destination {
        Some(destination) => truncated("destination", destination.clone()),
        None => div()
            .id("destination")
            .text_color(rgb(MUTED))
            .child("原始目标未识别"),
    };
    // 已落盘的记录显示结束时间；还在内存里的连接没有结束时间。
    let (when, when_color) = match &row.ended_at {
        Some(ended_at) => (ended_at.clone(), INK),
        None if row.active() => ("进行中".to_owned(), ACCENT),
        None => ("刚结束".to_owned(), MUTED),
    };
    let id = match row.record_id {
        Some(record_id) => ElementId::from(("connection-record", record_id as u64)),
        // 流 ID 每次启动入口都从 1 计，多个环境同时接管时只有和入口编号合起来才不重复。
        None => ElementId::from((
            ElementId::from(("connection-live", row.session)),
            row.flow_id.to_string(),
        )),
    };
    div()
        .id(id)
        .flex()
        .w_full()
        .min_w_0()
        .h(px(ROW_HEIGHT))
        .px_2()
        .items_center()
        .gap_3()
        .border_b_1()
        .border_color(rgb(RULE))
        .hover(|style| style.bg(rgb(SURFACE_SOFT)))
        .child(match &row.target {
            Some(target) => cell(ENVIRONMENT_WIDTH).child(truncated("target", target.clone())),
            None => cell(ENVIRONMENT_WIDTH).text_color(rgb(MUTED)).child("—"),
        })
        .child(
            cell(PROTOCOL_WIDTH)
                .font_family(MONO_FONT)
                .child(row.protocol.to_uppercase()),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .flex_1()
                .min_w_0()
                .child(destination.font_family(MONO_FONT).truncate())
                .child(
                    div()
                        .text_color(rgb(MUTED))
                        .truncate()
                        .child(reason_label(row.reason.as_deref())),
                ),
        )
        .child(cell(ROUTE_WIDTH).child(badge(route, route_color, route_background)))
        .child(
            cell(STATUS_WIDTH)
                .flex()
                .flex_col()
                .child(div().text_color(rgb(status_color)).child(status))
                .child(div().text_color(rgb(MUTED)).child(stage)),
        )
        .child(
            cell(BYTES_WIDTH)
                .flex()
                .flex_col()
                .items_end()
                .font_family(MONO_FONT)
                .child(format!("↑ {}", bytes(row.tx_bytes)))
                .child(format!("↓ {}", bytes(row.rx_bytes))),
        )
        .child(
            cell(TIME_WIDTH)
                .flex()
                .flex_col()
                .items_end()
                .child(
                    div()
                        .font_family(MONO_FONT)
                        .text_color(rgb(when_color))
                        .child(when),
                )
                .child(
                    div()
                        .text_color(rgb(MUTED))
                        .child(duration(row.duration_ms)),
                ),
        )
}

fn bar_separator() -> Div {
    div().w(px(1.)).h(px(14.)).flex_shrink_0().bg(rgb(RULE))
}

/// 底栏里的一项：内容尽量短，完整含义放在分行的悬停提示里。
fn bar_item(id: &'static str, tip: Tip, content: Div) -> Stateful<Div> {
    content
        .id(id)
        .flex_shrink_0()
        .tooltip(move |window, cx| tip.build(window, cx))
}

/// 箭头紧跟数值，按实际长度排。数值会自动换算成 KiB、MiB、GiB，最长也只有十来个字符，
/// 不预留固定宽度，免得短数值和前面的图标、箭头之间空出一大段。
fn arrow_value(arrow: &'static str, value: String) -> Div {
    div()
        .flex()
        .flex_shrink_0()
        .items_center()
        .gap_1()
        .child(div().text_color(rgb(MUTED)).child(arrow))
        .child(div().font_family(MONO_FONT).child(value))
}

/// 有转发观测的环境：带 `forwarding.traffic` 的会话。
fn forwarding_sessions(sessions: &[Value]) -> impl Iterator<Item = &Value> {
    sessions
        .iter()
        .filter(|session| session["forwarding"]["traffic"].is_object())
}

/// 全部有转发观测的环境的某一项流量之和；一个都没有时返回 `None`。
fn summed(sessions: &[Value], vm: Option<&Value>, key: &str) -> Option<f64> {
    forwarding_sessions(sessions)
        .map(|s| &s["forwarding"])
        .chain(vm)
        .map(|entry| entry["traffic"][key].as_f64().unwrap_or_default().max(0.))
        .reduce(|total, value| total + value)
}

/// 全部有转发观测的环境的上行、下行速率之和（字节每秒）；没有任何环境在转发时返回 `None`。
pub(crate) fn summed_rates(sessions: &[Value], vm: Option<&Value>) -> Option<(f64, f64)> {
    Some((
        summed(sessions, vm, "tx_bytes_per_sec")?,
        summed(sessions, vm, "rx_bytes_per_sec")?,
    ))
}

#[derive(Hash)]
struct ProbeTarget {
    scope: String,
    name: String,
    selected: bool,
    busy: bool,
}

/// 能检测公网出口的环境：完整接管（forwarding_managed）的会话。
fn probe_candidates(sessions: &[Value]) -> Vec<&Value> {
    sessions
        .iter()
        .filter(|session| session["phase"] == "forwarding_managed")
        .collect()
}

impl Desktop {
    /// 检测某一个接管中环境的公网出口，请求带它的 scope 和它自己的操作代数。
    pub(crate) fn probe_session(&mut self, scope: &str, cx: &mut Context<Self>) {
        if self.locked() || self.environment_task.is_some() || self.target_progress(scope).is_some()
        {
            self.fail(
                "当前有操作在进行或等待确认，完成或取消后再检测公网出口。",
                cx,
            );
            return;
        }
        if self.phase_for(scope) != "forwarding_managed" {
            self.fail("只有接管中的环境才能检测公网出口。", cx);
            return;
        }
        let Some(generation) = self.generation_for(scope) else {
            self.fail(
                "后台状态未确认，请先点底部状态栏最左边的后台图标重新连接。",
                cx,
            );
            return;
        };
        self.send(
            Kind::Probe,
            json!({"command":"probe_exit","expected_generation":generation,"target":scope}),
            cx,
        );
    }

    /// 状态栏左侧图标组的后两个：DNS 和转发线程，只有图标，含义放在悬停提示里。
    pub(crate) fn health_icons(&self) -> [Stateful<Div>; 2] {
        const SNAPSHOT: &str = "来自后台最近一次状态快照";
        // 只有需要恢复才用故障色；诊断转发等合法状态下 DNS 未接管用待处理色提示。
        // 多个环境时按最坏的一个显示，悬停逐个列出（决策 44）。
        let (dns_tone, dns_tip) = if !self.status_valid {
            (
                StatusTone::Warn,
                Tip::new("系统 DNS")
                    .row("状态", "未知")
                    .note("后台状态未确认，无法确认 DNS 保护"),
            )
        } else {
            let owned = self.owned_sessions();
            let each: Vec<(String, StatusTone, &str)> = owned
                .iter()
                .map(|session| {
                    let (tone, label) = dns_state(session);
                    (Self::session_name(session), tone, label)
                })
                .collect();
            let rank = |tone: StatusTone| match tone {
                StatusTone::Error => 3,
                StatusTone::Warn => 2,
                StatusTone::Ok => 1,
                StatusTone::Off => 0,
            };
            match each.iter().max_by_key(|(_, tone, _)| rank(*tone)) {
                None => (
                    StatusTone::Off,
                    Tip::new("系统 DNS").row("状态", "未接管").note(SNAPSHOT),
                ),
                Some((_, tone, label)) => {
                    let mut tip = Tip::new("系统 DNS").row("状态", *label);
                    if each.len() > 1 {
                        for (name, _, label) in &each {
                            tip = tip.row(name.clone(), *label);
                        }
                    }
                    let tip = tip
                        .note_if(*tone == StatusTone::Error, "请先停止接管并恢复直连")
                        .note(SNAPSHOT);
                    (*tone, tip)
                }
            }
        };
        // 多个环境同时接管时，任何一个故障就显示故障，并写出是哪几个环境。
        let observed: Vec<&Value> = if self.status_valid {
            forwarding_sessions(&self.sessions).collect()
        } else {
            Vec::new()
        };
        let failing = observed
            .iter()
            .filter(|session| session["forwarding"]["healthy"] == false)
            .map(|session| Self::session_name(session))
            .collect::<Vec<_>>();
        let all_healthy = !observed.is_empty()
            && observed
                .iter()
                .all(|session| session["forwarding"]["healthy"] == true);
        let (worker_tone, worker_tip) = match (failing.is_empty(), all_healthy) {
            (true, true) => (
                StatusTone::Ok,
                Tip::new("转发线程").row("状态", "运行中").note_if(
                    observed.len() > 1,
                    format!("{} 个环境都在转发", observed.len()),
                ),
            ),
            (false, _) => (
                StatusTone::Error,
                Tip::new("转发线程")
                    .row("状态", "故障")
                    .note_if(
                        observed.len() > 1,
                        format!("故障环境：{}", failing.join("、")),
                    )
                    .note("最后一次转发错误见连接页"),
            ),
            _ => (
                StatusTone::Off,
                Tip::new("转发线程")
                    .row("状态", "无观测")
                    .note("当前未接管或后台状态未确认"),
            ),
        };
        [
            status_icon("status-dns", "dns", dns_tip, dns_tone),
            status_icon("status-worker", "forward", worker_tip, worker_tone),
        ]
    }

    /// 状态栏的实时速率和累计流量。没有转发观测（未接管或状态未确认）时显示 0，
    /// 悬停提示说明原因；实时和累计用图标区分，不写文字。
    pub(crate) fn status_observations(&self) -> Div {
        const NO_DATA: &str = "没有环境在接管或后台状态未确认，显示 0";
        // 多个环境同时接管时显示全部环境之和，和流量曲线一致。
        let sessions: &[Value] = if self.status_valid {
            &self.sessions
        } else {
            &[]
        };
        let traffic = self.vm.traffic();
        let vm = traffic.as_ref();
        let observed =
            forwarding_sessions(sessions).count() + self.vm.rows().filter(|m| m.running()).count();
        let sum = |key: &str| json!(summed(sessions, vm, key).unwrap_or_default());
        let total = |key: &str| bytes(summed(sessions, vm, key).unwrap_or_default() as u64);
        let (tx_rate, rx_rate) = (
            rate(&sum("tx_bytes_per_sec")),
            rate(&sum("rx_bytes_per_sec")),
        );
        let (tx_total, rx_total) = (total("tx_bytes"), total("rx_bytes"));
        let several = format!("{observed} 个环境之和");
        let rate_tip = Tip::new("实时速率")
            .row("↑ 上行", tx_rate.clone())
            .row("↓ 下行", rx_rate.clone())
            .note("目标发行版经 Windows 入口收发的应用层数据")
            .note("按相邻两次状态快照计算")
            .note_if(observed > 1, several.clone())
            .note_if(observed == 0, NO_DATA);
        let total_tip = Tip::new("累计流量（本次接管以来）")
            .row("↑ 上行", tx_total.clone())
            .row("↓ 下行", rx_total.clone())
            .note("应用层字节，不含代理握手和 IP 包头")
            .note("重新启动接管后从零计")
            .note_if(observed > 1, several)
            .note_if(observed == 0, NO_DATA);
        div()
            .flex()
            .flex_shrink_0()
            .items_center()
            .gap_3()
            .ml_2()
            .text_sm()
            .child(bar_separator())
            .child(bar_item(
                "status-rates",
                rate_tip,
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(design_icon("realtime", 15., MUTED))
                    .child(arrow_value("↑", tx_rate))
                    .child(arrow_value("↓", rx_rate)),
            ))
            .child(bar_separator())
            .child(bar_item(
                "status-totals",
                total_tip,
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(design_icon("total", 15., MUTED))
                    .child(arrow_value("↑", tx_total))
                    .child(arrow_value("↓", rx_total)),
            ))
    }

    fn exit_fact(&self) -> Stateful<Div> {
        // 单环境只显示该环境的检测结果，未检测时不能借用别的环境的结果。
        let selected = self.connection_environment.as_deref();
        let exits = latest_exits(
            if self.status_valid {
                &self.sessions
            } else {
                &[]
            },
            selected,
        );
        let several = selected.is_some() || self.owned_sessions().len() > 1 || exits.len() > 1;
        let (label, value, color, tooltip): (String, String, u32, &'static str) =
            if let Some((name, exit)) = exits.first() {
                let now = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|elapsed| elapsed.as_secs())
                    .unwrap_or_default();
                let checked = exit["checked_unix_seconds"]
                    .as_u64()
                    .map(|checked| format!("{}检测", ago(now.saturating_sub(checked))))
                    .unwrap_or_else(|| "检测时间未知".into());
                let (_, color, tooltip) = exit_verdict(exit);
                let label = if several {
                    format!("公网出口 · {name} · {checked}")
                } else {
                    format!("公网出口 · {checked}")
                };
                (label, exit_summary(exit), color, tooltip)
            } else {
                (
                    selected.map_or_else(|| "公网出口".into(), |name| format!("公网出口 · {name}")),
                    if self.status_valid {
                        "未检测".into()
                    } else {
                        "状态未确认".into()
                    },
                    MUTED,
                    "在接管中的环境上点「检测公网出口」检测一次；结果只代表该次观测。",
                )
            };
        let tip = exits
            .iter()
            .fold(Tip::new(label.clone()), |tip, (name, exit)| {
                tip.row(name.clone(), exit_summary(exit))
            })
            .note(tooltip);
        div()
            .id("connection-exit")
            .flex()
            .flex_col()
            .gap_1()
            .flex_1()
            .flex_grow(2.)
            .min_w_0()
            .p_3()
            .bg(rgb(SURFACE_SOFT))
            .rounded(px(RADIUS_CONTROL))
            .child(div().text_color(rgb(MUTED)).truncate().child(label))
            .child(
                div()
                    .font_family(MONO_FONT)
                    .text_color(rgb(color))
                    .truncate()
                    .child(value),
            )
            .tooltip(move |window, cx| tip.build(window, cx))
    }

    /// 页面上显示的行：进行中的连接（状态有效时）在前，已落盘的记录在后。
    /// 同一条连接既在快照里又已落盘时，以落盘的最终状态为准。
    pub(crate) fn visible_connections(&self) -> Vec<&ConnectionRow> {
        let filter = self.connection_filter;
        let environment = self.connection_environment.as_deref();
        let matches = |row: &&ConnectionRow| {
            filter.matches(row)
                && environment.is_none_or(|environment| row.target.as_deref() == Some(environment))
        };
        let history: &[ConnectionRow] = if filter.history() {
            &self.connection_history.rows
        } else {
            &[]
        };
        let persisted = history
            .iter()
            .map(ConnectionRow::key)
            .collect::<HashSet<_>>();
        let live: &[ConnectionRow] = if self.status_valid {
            &self.live_connections
        } else {
            &[]
        };
        live.iter()
            .filter(|row| matches(row) && !persisted.contains(&row.key()))
            .chain(history.iter().filter(matches))
            .collect()
    }

    fn connection_environment_options(&self) -> Vec<String> {
        let mut names = BTreeSet::new();
        if let Some(environment) = &self.connection_environment {
            names.insert(environment.clone());
        }
        names.extend(
            self.distributions
                .iter()
                .filter_map(|distro| distro["name"].as_str().map(str::to_owned)),
        );
        names.extend(
            self.live_connections
                .iter()
                .filter_map(|row| row.target.clone()),
        );
        names.extend(
            self.connection_history
                .rows
                .iter()
                .filter_map(|row| row.target.clone()),
        );
        names.into_iter().collect()
    }

    fn probe_button(&self, cx: &Context<Self>) -> AnyElement {
        let sessions = if self.status_valid {
            self.sessions.as_slice()
        } else {
            &[]
        };
        let targets: Vec<_> = probe_candidates(sessions)
            .into_iter()
            .filter_map(|session| {
                let scope = session["scope"].as_str()?;
                let name = Self::session_name(session);
                let selected = self.connection_environment.as_ref() == Some(&name);
                Some(ProbeTarget {
                    scope: scope.to_owned(),
                    name,
                    selected,
                    busy: self.target_progress(scope).is_some(),
                })
            })
            .collect();
        let locked = self.locked() || self.environment_task.is_some();
        if targets.len() <= 1 {
            let mut button = Button::new("probe-exit").label("检测公网出口").small();
            if let Some(ProbeTarget {
                scope, name, busy, ..
            }) = targets.into_iter().next()
            {
                button = button
                    .disabled(locked || busy)
                    .tooltip(if locked || busy {
                        "请等待当前操作完成。".to_owned()
                    } else {
                        format!("检测 {name} 实际的公网出口，结果只代表该次观测。")
                    })
                    .on_click(cx.listener(move |this, _, _, cx| this.probe_session(&scope, cx)));
            } else {
                button = button
                    .disabled(true)
                    .tooltip("只有接管中的环境可以检测公网出口。");
            }
            return button.into_any_element();
        }
        // 菜单展开时会缓存内容，候选目标、筛选或忙碌状态变化时关掉旧菜单。
        let mut key = DefaultHasher::new();
        targets.hash(&mut key);
        let button = Button::new(("probe-exit", key.finish()))
            .label("检测出口")
            .dropdown_caret(true)
            .small();
        if locked {
            return button
                .disabled(true)
                .tooltip("请等待当前操作完成。")
                .into_any_element();
        }
        let desktop = cx.weak_entity();
        button
            .dropdown_menu_with_anchor(Anchor::TopLeft, move |menu, _, _| {
                let mut menu = menu
                    .accessibility_label("选择要检测公网出口的环境")
                    .max_w(px(600.))
                    .max_h(px(400.))
                    .scrollable(true);
                for target in &targets {
                    let desktop = desktop.clone();
                    let scope = target.scope.clone();
                    menu = menu.item(
                        PopupMenuItem::new(target.name.clone())
                            .checked(target.selected)
                            .disabled(target.busy)
                            .on_click(move |_, _, cx| {
                                let _ =
                                    desktop.update(cx, |this, cx| this.probe_session(&scope, cx));
                            }),
                    );
                }
                menu
            })
            .into_any_element()
    }

    pub(crate) fn connection_page(&self, _window: &Window, cx: &Context<Self>) -> Div {
        let locked = self.locked();
        let history = &self.connection_history;
        let filter = self.connection_filter;
        let environment = self.connection_environment.clone();
        let active = self.status_valid.then(|| {
            self.live_connections
                .iter()
                .filter(|row| {
                    row.active()
                        && environment
                            .as_deref()
                            .is_none_or(|environment| row.target.as_deref() == Some(environment))
                })
                .count() as u64
        });
        let shown = |value: Option<u64>| {
            value
                .map(|value| value.to_string())
                .unwrap_or_else(|| "—".into())
        };
        let (udp, source) = self.udp_summary();
        let udp_label = source.map_or_else(
            || "全局 UDP".to_owned(),
            |name| format!("全局 UDP · {name}"),
        );
        let udp_color = match udp {
            "经代理链" => TEAL,
            "未接管" => MUTED,
            _ => RUST,
        };

        let header = div()
            .flex()
            .items_center()
            .justify_end()
            .gap_3()
            .when(self.vm.visible(), |bar| {
                bar.child(
                    Button::new("connection-hyperv")
                        .small()
                        .outline()
                        .label(format!("Hyper-V · {}", self.vm.summary()))
                        .tooltip("查看虚拟机独立的出口和转发计数。下方连接记录来自 WSL。")
                        .on_click(cx.listener(|this, _, _, cx| this.open_vm(cx))),
                )
            })
            .child(self.probe_button(cx))
            .child(
                ButtonGroup::new("connection-actions")
                    .child(
                        self.button("export", "导出脱敏诊断", UiAction::Export, locked, cx)
                            .tooltip("导出 WSL 环境的脱敏诊断。")
                            .small(),
                    )
                    .child(
                        self.button(
                            "reset-dns-aliases",
                            "重置 DNS 别名",
                            UiAction::ResetDnsAliases,
                            // 别名记录是全部环境共用的：所有环境都空闲时才能重置。
                            locked
                                || !self.status_valid
                                || !self.owned_sessions().is_empty()
                                || self.vm.in_use(),
                            cx,
                        )
                        .tooltip("只在提示 DNS 别名号段已用完时使用；需要先停止全部环境的接管。")
                        .small(),
                    )
                    .child(
                        self.button(
                            "reveal",
                            "打开报告位置",
                            UiAction::Reveal,
                            self.export_path.is_none(),
                            cx,
                        )
                        .icon(design_icon("folder", 15., MUTED))
                        .small(),
                    ),
            );

        let failed_total = history.failed_total;
        let facts = div()
            .flex()
            .gap_3()
            .child(fact("进行中", shown(active), INK))
            .child(fact("已记录", shown(history.total), INK))
            .child(fact(
                "已记录失败",
                shown(failed_total),
                if failed_total.unwrap_or_default() > 0 {
                    RUST
                } else {
                    INK
                },
            ))
            .child(
                fact(udp_label.clone(), udp, udp_color)
                    .id("connection-udp")
                    .flex_grow(1.5)
                    .tooltip(move |window, cx| {
                        super::components::text_tip(udp_label.clone(), window, cx)
                    }),
            )
            .child(self.exit_fact());

        let mut banners = Vec::new();
        // 每个环境各有自己的转发，错误分别显示；多个环境同时接管时写明是哪个环境。
        let forwarding = if self.status_valid {
            forwarding_sessions(&self.sessions).collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        let summaries: Vec<_> = forwarding
            .iter()
            .filter(|session| {
                environment
                    .as_ref()
                    .is_none_or(|name| name == &Self::session_name(session))
            })
            .filter_map(|session| {
                performance_lines(session).map(|lines| {
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .py_1()
                        .child(
                            div()
                                .text_color(rgb(INK))
                                .child(Self::session_name(session)),
                        )
                        .children(lines.into_iter().map(|line| div().child(line)))
                })
            })
            .collect();
        let performance = self.show_performance.then(|| {
            div()
                .id("forwarding-performance")
                .overflow_y_scroll()
                .max_h(px(144.))
                .flex_shrink_0()
                .rounded(px(RADIUS_CONTROL))
                .bg(rgb(SURFACE_SOFT))
                .px_3()
                .text_xs()
                .text_color(rgb(MUTED))
                .when(summaries.is_empty(), |el| {
                    el.child(div().py_1().child("当前筛选下暂无转发性能数据。"))
                })
                .children(summaries)
        });
        let named = forwarding.len() > 1;
        for (index, session) in forwarding.iter().enumerate() {
            let Some(error) = session["forwarding"]["last_error"].as_str() else {
                continue;
            };
            let place = if named {
                format!("{} ", Self::session_name(session))
            } else {
                String::new()
            };
            banners.push(alert(
                ("connection-last-error", index),
                AlertTone::Error,
                format!(
                    "{place}最后一次转发错误（后台报告）：{}",
                    backend::humanize_error(error)
                ),
            ));
        }
        if history.lost > 0 {
            banners.push(alert(
                "connection-history-lost",
                AlertTone::Warning,
                format!(
                    "本次后台运行期间有 {} 条连接没能写入 SQLite（写入跟不上或写入失败），历史里不会有这些记录。",
                    history.lost
                ),
            ));
        }
        if let (Some(error), false) = (&history.error, history.rows.is_empty()) {
            banners.push(alert(
                "connection-history-error",
                AlertTone::Warning,
                format!("刷新连接记录失败，下面是上次读到的结果：{error}"),
            ));
        }

        let retention = history
            .retention
            .map(|rows| {
                format!(
                    "保留最新 {} 条；记录目的 IP 和端口，不含域名和内容。",
                    grouped(rows)
                )
            })
            .unwrap_or_default();
        let filter_button = |id: &'static str, label: &'static str, value: ConnectionFilter| {
            self.button(id, label, UiAction::ConnectionFilter(value), false, cx)
                .outline()
                .small()
                .selected(filter == value)
        };
        let environment_options = self.connection_environment_options();
        let environment_filter_buttons = environment_options
            .into_iter()
            .enumerate()
            .map(|(index, name)| {
                let selected = environment.as_deref() == Some(name.as_str());
                let value = Some(name.clone());
                Button::new(("connection-filter-environment", index))
                    .label(name)
                    .outline()
                    .small()
                    .selected(selected)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.set_connection_environment(value.clone(), cx);
                    }))
            })
            .collect::<Vec<_>>();
        let rows = self.visible_connections();
        let visible = rows.len();
        let load_more = filter.history() && history.has_more;
        let body = if visible == 0 {
            let empty: SharedString = if filter.history()
                && let Some(error) = &history.error
            {
                format!("读取连接记录失败：{error}").into()
            } else if filter.history() && !history.loaded {
                "正在读取连接记录…".into()
            } else {
                match filter {
                    ConnectionFilter::Active if !self.status_valid => {
                        "后台状态未确认，暂不显示进行中的连接。".into()
                    }
                    ConnectionFilter::Active if self.idle() => {
                        "当前没有环境在接管，没有进行中的连接。".into()
                    }
                    ConnectionFilter::Active => "当前没有进行中的连接。".into(),
                    ConnectionFilter::Failed => "没有失败的连接记录。".into(),
                    ConnectionFilter::All => "还没有连接记录。连接结束后会保存在这里。".into(),
                }
            };
            div()
                .w_full()
                .flex_1()
                .min_h(px(ROW_HEIGHT * 3.))
                .flex()
                .items_center()
                .justify_center()
                .text_color(rgb(MUTED))
                .child(empty)
                .into_any_element()
        } else {
            let item_sizes = Rc::new(vec![size(px(1.), px(ROW_HEIGHT)); visible]);
            let list = gpui_kit::base::v_virtual_list(
                cx.entity(),
                "connection-list",
                item_sizes,
                |this, range, _, _| {
                    this.visible_connections()
                        .into_iter()
                        .skip(range.start)
                        .take(range.len())
                        .map(connection_row)
                        .collect::<Vec<_>>()
                },
            );
            div()
                .id("connection-viewport")
                .w_full()
                .flex_1()
                .min_h_0()
                .overflow_x_hidden()
                .child(list.track_scroll(&self.connections_scroll).size_full())
                .into_any_element()
        };
        let mut records = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .p_3()
            .bg(rgb(SURFACE))
            .border_1()
            .border_color(rgb(RULE))
            .rounded(px(RADIUS_CARD))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .mb_2()
                    .child(div().flex_shrink_0().child("连接记录"))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_color(rgb(MUTED))
                            .truncate()
                            .child(retention),
                    )
                    .child(
                        Button::new("show-performance")
                            .label("转发性能")
                            .small()
                            .outline()
                            .selected(self.show_performance)
                            .tooltip("按环境查看本次接管的查址和建链耗时、排队情况与 DNS 统计")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.show_performance = !this.show_performance;
                                cx.notify();
                            })),
                    )
                    .child(filter_button(
                        "connection-filter-all",
                        "全部",
                        ConnectionFilter::All,
                    ))
                    .child(filter_button(
                        "connection-filter-active",
                        "进行中",
                        ConnectionFilter::Active,
                    ))
                    .child(filter_button(
                        "connection-filter-failed",
                        "失败",
                        ConnectionFilter::Failed,
                    )),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .mb_2()
                    .child(div().flex_shrink_0().text_color(rgb(MUTED)).child("环境"))
                    .child(
                        self.button(
                            "connection-filter-environment-all",
                            "全部环境",
                            UiAction::ConnectionEnvironment(None),
                            false,
                            cx,
                        )
                        .outline()
                        .small()
                        .selected(environment.is_none()),
                    )
                    .children(environment_filter_buttons),
            )
            .when_some(performance, |el, summary| el.child(summary))
            .child(table_header())
            .child(body);
        if load_more {
            records = records.child(
                div().flex().justify_center().pt_2().child(
                    self.button(
                        "connection-load-more",
                        "加载更早",
                        UiAction::ConnectionLoadMore,
                        history.requested.is_some(),
                        cx,
                    )
                    .outline()
                    .small(),
                ),
            );
        }

        div()
            .flex()
            .flex_col()
            .h_full()
            .min_h_0()
            .gap_3()
            .child(header)
            .child(facts)
            .children(banners)
            .child(records)
    }
}

/// Show bounded histogram percentiles as upper bounds, never as exact
/// samples. Older daemons may omit these fields.
fn performance_lines(session: &Value) -> Option<Vec<String>> {
    let f = &session["forwarding"];
    if !f["metadata_lanes"].is_object() {
        return None;
    }
    let number = |value: &Value| value.as_u64().map_or_else(|| "—".into(), |n| n.to_string());
    let percent = |value: &Value| {
        value
            .as_f64()
            .map_or_else(|| "—".into(), |n| format!("{:.1}%", n * 100.))
    };
    let p95 = |series: &Value| match series["p95_upper_us"].as_u64() {
        None => "—".into(),
        Some(us) if us < 1000 => format!("≤{us} μs"),
        Some(us) => format!("≤{} ms", us.div_ceil(1000)),
    };
    let mut lines = Vec::new();
    for (key, label) in [("tcp", "TCP"), ("udp", "UDP")] {
        let timing = &f["metadata_latency"][key];
        let lane = &f["metadata_lanes"][key];
        let setup = &f["chain_setup"][key];
        lines.push(format!(
            "{label}  查址 P95 {}   队列 {}   超时 {}   重启 {}   建链 P95 {}   失败 {} / {}（{}）",
            p95(&timing["total"]),
            number(&lane["queue_depth"]),
            number(&timing["timeouts"]),
            number(&lane["helper_restarts"]),
            p95(&setup["latency"]),
            number(&setup["failures"]),
            number(&setup["attempts"]),
            percent(&setup["failure_rate"])
        ));
    }
    let dns = &session["dns_stats"];
    if dns.is_object() {
        lines.push(format!(
            "DNS  缓存命中 {}   直连并发 {} / {}   代理并发 {} / {}   等待超时 {}",
            percent(&dns["cache_hit_rate"]),
            number(&dns["active_direct"]),
            number(&dns["limit_per_route"]),
            number(&dns["active_chain"]),
            number(&dns["limit_per_route"]),
            number(&dns["slot_timeouts"])
        ));
        if let (Some(used), Some(limit)) = (
            dns["cache_bytes"].as_u64(),
            dns["cache_limit_bytes"].as_u64(),
        ) {
            lines.push(format!(
                "DNS 缓存  {} / {}   条目 {} / {}   容量淘汰 {} 次",
                bytes(used),
                bytes(limit),
                number(&dns["cache_entries"]),
                number(&dns["cache_limit_entries"]),
                number(&dns["cache_evictions"]),
            ));
        }
        let circuit = &dns["direct_circuit"];
        if circuit.is_object() {
            let retry = circuit["retry_after_ms"].as_u64().unwrap_or_default();
            let state = if circuit["probing"] == true {
                "正在试探恢复".to_owned()
            } else if retry > 0 {
                format!("暂停直连，{} 秒后可重试", retry.div_ceil(1000))
            } else if circuit["open"] == true {
                "等待下一次查询试探恢复".to_owned()
            } else {
                "按白名单尝试".to_owned()
            };
            lines.push(format!(
                "直连 DoH  {state}   连续失败 {}   已跳过 {} 次",
                number(&circuit["consecutive_failures"]),
                number(&circuit["skipped"])
            ));
        }
    }
    Some(lines)
}

/// 各环境最近一次的出口检测结果，按检测时间从新到旧。
fn latest_exits<'a>(sessions: &'a [Value], selected: Option<&str>) -> Vec<(String, &'a Value)> {
    let mut exits = sessions
        .iter()
        .filter(|session| session["recent_exit"].is_object())
        .map(|session| (Desktop::session_name(session), &session["recent_exit"]))
        .filter(|(name, _)| selected.is_none_or(|selected| name == selected))
        .collect::<Vec<_>>();
    exits.sort_by_key(|(_, exit)| std::cmp::Reverse(exit["checked_unix_seconds"].as_u64()));
    exits
}

fn exit_verdict(exit: &Value) -> (&'static str, u32, &'static str) {
    match exit["matches_residential"].as_bool() {
        Some(true) => (
            "已匹配",
            TEAL,
            "出口 IP 与该环境的住宅代理服务器地址相同。结果只代表该次观测。",
        ),
        Some(false) => (
            "未匹配",
            AMBER,
            "出口 IP 与该环境的住宅代理服务器地址不同。结果只代表该次观测。",
        ),
        None => (
            "未比对",
            INK,
            "该环境的住宅代理服务器填的是域名，没有 IP 可以比对。结果只代表该次观测。",
        ),
    }
}

/// 一次出口检测的结果，例如 `203.0.113.7 · US · 已匹配`。
fn exit_summary(exit: &Value) -> String {
    format!(
        "{} · {} · {}",
        exit["ip"].as_str().unwrap_or("—"),
        exit["country"].as_str().unwrap_or("—"),
        exit_verdict(exit).0,
    )
}

fn grouped(value: u64) -> String {
    let digits = value.to_string();
    let mut grouped = String::new();
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            grouped.push(',');
        }
        grouped.push(digit);
    }
    grouped
}

/// 一个在接管或需要恢复的环境的系统 DNS：颜色档和说法。
fn dns_state(session: &Value) -> (StatusTone, &'static str) {
    match session["phase"].as_str() {
        Some("recovery_required") => (StatusTone::Error, "需要恢复"),
        _ if session["dns_managed"] == true => (StatusTone::Ok, "已接管"),
        Some("forwarding_scoped") => (StatusTone::Warn, "未接管（诊断转发）"),
        _ => (StatusTone::Warn, "未确认"),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{
        ago, duration, grouped, latest_exits, probe_candidates, route_label, stage_label,
        summed_rates,
    };
    use crate::app::components::{bytes, rate};
    use crate::app::model::{ConnectionFilter, ConnectionHistory, ConnectionRow};

    #[test]
    fn performance_shows_bounds_and_distinguishes_no_samples_from_zero() {
        assert!(super::performance_lines(&json!({})).is_none());
        let lines = super::performance_lines(&json!({
            "forwarding":{
                "metadata_lanes":{"tcp":{"queue_depth":3, "helper_restarts":0}},
                "metadata_latency":{"tcp":{"total":{"p95_upper_us":1024},"timeouts":2}},
                "chain_setup":{"tcp":{"latency":{"p95_upper_us":512},"failures":1,"attempts":4,"failure_rate":0.25}}
            },
            "dns_stats":{"cache_hit_rate":0.625,"limit_per_route":8,"active_direct":0,"active_chain":4,
                "direct_circuit":{"retry_after_ms":12_200,"consecutive_failures":2,"skipped":7}}
        })).unwrap();
        assert!(lines[0].contains("≤2 ms") && lines[0].contains("≤512 μs"));
        assert!(lines[0].contains("队列 3") && lines[0].contains("25.0%"));
        assert!(lines[1].contains("P95 —"));
        assert!(lines[2].contains("62.5%") && lines[2].contains("0 / 8"));
        assert!(lines[3].contains("13 秒后可重试") && lines[3].contains("已跳过 7 次"));
    }

    #[test]
    fn dns_cache_usage_shows_both_limits_and_pressure_evictions() {
        let lines = super::performance_lines(&json!({
            "forwarding":{"metadata_lanes":{}},
            "dns_stats":{"cache_bytes":32768, "cache_limit_bytes":8388608,
                "cache_entries":16, "cache_limit_entries":4096, "cache_evictions":3}
        }))
        .unwrap();
        assert!(lines[3].contains("32.0 KiB / 8.0 MiB"));
        assert!(lines[3].contains("16 / 4096") && lines[3].contains("淘汰 3 次"));
    }

    #[test]
    fn live_rows_show_active_newest_first_and_recent_only_without_persistence() {
        let mut connections = json!({
            "session": 7,
            "persisted": true,
            "active": [
                {"id": 1, "protocol": "tcp", "status": "active", "stage": "relay", "age_ms": 1200},
                {"id": 2, "protocol": "udp", "status": "active", "stage": "connect"},
            ],
            "recent": [
                {"id": 9, "protocol": "tcp", "status": "failed", "stage": "connect", "failure_stage": "connect"},
            ],
        });
        let rows = ConnectionRow::live_list(&connections, Some("Test-Target"));
        assert_eq!(
            rows.iter().map(|row| row.flow_id).collect::<Vec<_>>(),
            [2, 1]
        );
        assert!(
            rows.iter()
                .all(|row| row.target.as_deref() == Some("Test-Target"))
        );
        assert_eq!(rows[1].key(), (7, 1));
        assert_eq!(rows[1].duration_ms, 1200);
        assert!(rows.iter().all(|row| ConnectionFilter::Active.matches(row)));
        connections["persisted"] = json!(false);
        let rows = ConnectionRow::live_list(&connections, None);
        assert_eq!(
            rows.iter().map(|row| row.flow_id).collect::<Vec<_>>(),
            [2, 1, 9]
        );
        assert!(ConnectionFilter::Failed.matches(&rows[2]));
        assert!(ConnectionRow::live_list(&serde_json::Value::Null, None).is_empty());
    }

    /// 两个环境同时接管：流 ID 都从 1 计，入口编号不同。
    fn two_sessions() -> Vec<serde_json::Value> {
        vec![
            json!({
                "scope": "env-a", "phase": "forwarding_managed", "operation_generation": 3,
                "active_target": "Env-A",
                "forwarding": {
                    "traffic": {"tx_bytes_per_sec": 100.0, "rx_bytes_per_sec": 400.5},
                    "connections": {"session": 7, "persisted": true, "active": [
                        {"id": 1, "protocol": "tcp", "status": "active", "stage": "relay", "age_ms": 5000},
                    ]},
                },
                "recent_exit": {"ip": "203.0.113.7", "checked_unix_seconds": 100},
            }),
            json!({
                "scope": "env-b", "phase": "forwarding_scoped", "operation_generation": 1,
                "active_target": "Env-B",
                "forwarding": {
                    "traffic": {"tx_bytes_per_sec": 20.0, "rx_bytes_per_sec": -3.0},
                    "connections": {"session": 8, "persisted": false, "active": [
                        {"id": 1, "protocol": "udp", "status": "active", "stage": "relay", "age_ms": 200},
                    ], "recent": [
                        {"id": 2, "protocol": "tcp", "status": "failed", "stage": "connect"},
                    ]},
                },
                "recent_exit": {"ip": "198.51.100.9", "checked_unix_seconds": 200},
            }),
            json!({"scope": "env-c", "phase": "idle", "operation_generation": 2, "active_target": null}),
        ]
    }

    #[test]
    fn live_rows_merge_every_environment_with_its_own_name() {
        let rows = ConnectionRow::live_sessions(&two_sessions());
        assert_eq!(
            rows.iter()
                .map(|row| (row.target.as_deref(), row.key()))
                .collect::<Vec<_>>(),
            [
                (Some("Env-B"), (8, 1)),
                (Some("Env-A"), (7, 1)),
                (Some("Env-B"), (8, 2)),
            ],
            "active rows first, newest first across environments; same flow ids stay distinct"
        );
        assert!(ConnectionRow::live_sessions(&[]).is_empty());
    }

    #[test]
    fn traffic_sums_every_forwarding_environment_and_is_none_without_any() {
        let sessions = two_sessions();
        assert_eq!(summed_rates(&sessions, None), Some((120.0, 400.5)));
        assert_eq!(summed_rates(&sessions[2..], None), None);
        assert_eq!(summed_rates(&[], None), None);
        let vm = json!({"traffic":{"tx_bytes_per_sec":4,"rx_bytes_per_sec":7}});
        assert_eq!(summed_rates(&sessions, Some(&vm)), Some((124.0, 407.5)));
        assert_eq!(summed_rates(&[], Some(&vm)), Some((4.0, 7.0)));
    }

    #[test]
    fn only_managed_environments_can_probe_and_exits_list_newest_first() {
        let sessions = two_sessions();
        assert_eq!(
            probe_candidates(&sessions)
                .iter()
                .map(|session| session["scope"].as_str())
                .collect::<Vec<_>>(),
            [Some("env-a")]
        );
        assert_eq!(
            latest_exits(&sessions, None)
                .iter()
                .map(|(name, _)| name.as_str())
                .collect::<Vec<_>>(),
            ["Env-B", "Env-A"]
        );
    }

    #[test]
    fn a_filtered_exit_never_borrows_another_environments_newer_result() {
        let sessions = two_sessions();
        let exits = latest_exits(&sessions, Some("Env-A"));
        assert_eq!(exits.len(), 1);
        assert_eq!(exits[0].1["ip"], "203.0.113.7");
        assert!(latest_exits(&sessions, Some("Env-C")).is_empty());
    }

    fn page(ids: std::ops::RangeInclusive<i64>, has_more: bool) -> serde_json::Value {
        let records = ids
            .rev()
            .map(|id| {
                json!({
                    "id": id, "session": 5, "flow_id": id as u64, "protocol": "tcp",
                    "status": "completed", "stage": "relay", "duration_ms": 1500,
                    "ended_at": "11-22 14:02:31", "target": "Test-Target",
                })
            })
            .collect::<Vec<_>>();
        let oldest = records.last().and_then(|row| row["id"].as_i64());
        json!({
            "records": records, "total": 99, "failed_total": 3, "has_more": has_more,
            "next_before_id": if has_more { oldest } else { None }, "retention_rows": 50000,
            "queue_dropped": 1, "write_failures": 2,
        })
    }

    fn ids(history: &ConnectionHistory) -> Vec<i64> {
        history
            .rows
            .iter()
            .filter_map(|row| row.record_id)
            .collect()
    }

    #[test]
    fn history_pages_append_and_refreshes_keep_older_rows_only_when_contiguous() {
        let mut history = ConnectionHistory::default();
        history.accept(&page(8..=10, true), false);
        assert_eq!(ids(&history), [10, 9, 8]);
        assert_eq!(
            (history.total, history.failed_total, history.lost),
            (Some(99), Some(3), 3)
        );
        assert_eq!(history.rows[0].ended_at.as_deref(), Some("11-22 14:02:31"));
        assert_eq!(history.before_id, Some(8));
        history.accept(&page(5..=7, true), true);
        assert_eq!(ids(&history), [10, 9, 8, 7, 6, 5]);
        assert_eq!(history.before_id, Some(5));
        // 两次刷新之间新增 2 条：第一页仍含此前最新的 10，已加载的更早记录保留。
        history.accept(&page(10..=12, true), false);
        assert_eq!(ids(&history), [12, 11, 10, 9, 8, 7, 6, 5]);
        assert_eq!(history.before_id, Some(5));
        // 新增太多、第一页与已加载的记录接不上：只留第一页并重置分页。
        history.accept(&page(20..=22, true), false);
        assert_eq!(ids(&history), [22, 21, 20]);
        assert_eq!(history.before_id, Some(20));
        assert!(!history.extended);
        history.requested = Some((ConnectionFilter::All, None, true));
        history.reset();
        assert!(history.rows.is_empty() && !history.loaded);
        assert_eq!(history.total, Some(99));
        assert!(
            history.requested == Some((ConnectionFilter::All, None, true)),
            "an in-flight request stays marked so its reply is discarded"
        );
    }

    #[test]
    fn formats_labels_and_quantities_for_the_page() {
        assert_eq!(route_label(Some("chain")).0, "代理转发");
        assert_eq!(route_label(Some("residential_direct")).0, "住宅直连");
        assert_eq!(route_label(None).0, "待判定");
        assert_eq!(stage_label("metadata"), "获取原始目标");
        assert_eq!(ago(59), "59 秒前");
        assert_eq!(ago(60), "1 分钟前");
        assert_eq!(ago(7200), "2 小时前");
        assert_eq!(duration(1500), "1.5 秒");
        assert_eq!(duration(65_000), "1 分 5 秒");
        assert_eq!(duration(7_380_000), "2 时 3 分");
        assert_eq!(grouped(50_000), "50,000");
        assert_eq!(grouped(999), "999");
        assert_eq!(bytes(3 * 1024 * 1024 * 1024), "3.0 GiB");
        assert_eq!(rate(&json!(2048.0)), "2.0 KiB/s");
        assert_eq!(rate(&serde_json::Value::Null), "0 B/s");
        assert_eq!(rate(&json!(-5.0)), "0 B/s");
    }
}
