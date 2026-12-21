//! 首页：环境卡片横向排列（固定宽高，超出时横向滚动），下面左侧是流量和路由判定，
//! 右侧是后台运行日志里的最新事件。后台连接、DNS、转发线程的常驻状态在底部状态栏。

use gpui_kit::component::chart::AreaChart;
use gpui_kit::{prelude::*, *};
use serde_json::Value;

use super::components::{AlertTone, Tip, alert, bytes, status_dot, truncated};
use super::model::TrafficSample;
use super::state::Desktop;
use super::theme::{
    AMBER, CHART_UP, INK, MONO_FONT, MUTED, RADIUS_CONTROL, ROUTE_DIRECT, RULE, RUST, SURFACE_SOFT,
    TEAL, app_rgb as rgb,
};
use super::views::chart_card;

impl Desktop {
    pub(crate) fn overview(&self, cx: &Context<Self>) -> Div {
        div()
            .flex()
            .flex_col()
            .gap_3()
            .h_full()
            .min_h_0()
            .child(self.home_environment_cards(cx))
            .child(
                div()
                    .flex()
                    .gap_3()
                    .flex_1()
                    .min_h_0()
                    .child(self.traffic_card().flex_1().min_w_0().h_full())
                    .child(
                        self.timeline_card()
                            .w(px(240.))
                            .flex_shrink_0()
                            .min_w_0()
                            .h_full(),
                    ),
            )
    }

    /// 标题栏应用名后面的一句汇总：各状态的环境个数（决策 49）。需要恢复的部分用红色。
    /// 放在标题栏，每一页都看得到。
    pub(crate) fn takeover_summary(&self) -> Div {
        let row = div()
            .flex()
            .items_center()
            .gap_1()
            .flex_shrink_0()
            .text_sm();
        if self.vm.visible() {
            let wsl = if !self.status_valid {
                "WSL 待连接".to_owned()
            } else {
                let count = self
                    .owned_sessions()
                    .iter()
                    .filter(|s| {
                        s["phase"]
                            .as_str()
                            .is_some_and(|p| p.starts_with("forwarding"))
                    })
                    .count();
                if self.overall_phase() == "recovery_required" {
                    format!("WSL {count} 个接管中 · 需要恢复")
                } else if self.overall_phase() == "unknown"
                    || self
                        .sessions
                        .iter()
                        .any(|session| session["operation_in_progress"] == true)
                {
                    "WSL 处理中 · 状态待确认".to_owned()
                } else if count == 0 {
                    "WSL 未接管".to_owned()
                } else {
                    format!("WSL {count} 个接管中")
                }
            };
            return row
                .child(
                    div()
                        .text_color(rgb(if self.overall_phase() == "recovery_required" {
                            RUST
                        } else {
                            MUTED
                        }))
                        .child(wsl),
                )
                .child(div().pl_2().text_color(rgb(MUTED)).child("Hyper-V"))
                .child(self.vm.fleet_badge());
        }
        if !self.status_valid {
            return row.text_color(rgb(AMBER)).child("后台状态未确认");
        }
        let owned = self.owned_sessions();
        let count = |wanted: &dyn Fn(&str) -> bool| {
            owned
                .iter()
                .filter(|session| wanted(session["phase"].as_str().unwrap_or("")))
                .count()
        };
        let forwarding = count(&|phase| phase.starts_with("forwarding"));
        let recovering = count(&|phase| phase == "recovery_required");
        if forwarding == 0 && recovering == 0 {
            return row.text_color(rgb(MUTED)).child("没有环境在接管");
        }
        let mut row = row.text_color(rgb(INK));
        if forwarding > 0 {
            row = row.child(format!("{forwarding} 个环境在接管"));
        }
        if recovering > 0 {
            if forwarding > 0 {
                row = row.child("，");
            }
            row = row.child(
                div()
                    .text_color(rgb(RUST))
                    .child(format!("{recovering} 个需要恢复")),
            );
        }
        row
    }

    /// An environment that needs recovery and is no longer registered:
    /// nothing is left to stop, only its record to abandon.
    pub(crate) fn gone_scope(&self) -> Option<String> {
        self.owned_sessions()
            .into_iter()
            .find(|session| {
                session["phase"] == "recovery_required" && session["target_registered"] == false
            })
            .and_then(|session| session["scope"].as_str().map(str::to_owned))
    }

    /// 托盘要显示的状态和菜单里的主操作。状态取全部环境里最坏的一个（决策 44）。
    pub(crate) fn tray_snapshot(&self) -> super::tray::Snapshot {
        use super::tray::{Look, Primary, Snapshot};
        let sessions = self.owned_sessions();
        let mut owned: Vec<(&str, String)> = sessions
            .iter()
            .map(|session| {
                (
                    session["phase"].as_str().unwrap_or(""),
                    Self::session_name(session),
                )
            })
            .collect();
        let mut look = Look::from_status(self.status_valid, self.overall_phase());
        let recovering_vm = self.vm.recovering();
        for m in self.vm.rows() {
            let recovery = m.phase() == Some(wsl_proxyctl::hyperv_desktop::Phase::Recover);
            if m.running() || recovery {
                owned.push((
                    if recovery {
                        "recovery_required"
                    } else {
                        "forwarding_managed"
                    },
                    format!("Hyper-V · {}", m.name),
                ));
                if recovery {
                    look = Look::Recovery;
                } else if look == Look::Idle {
                    look = Look::Managed;
                }
            } else if m.in_use() && !m.local() && look == Look::Idle {
                look = Look::Unknown;
            }
        }
        // 有环境需要恢复时先带用户去恢复；只剩已注销的要恢复时放弃它的记录。
        // 其余情况在接管的就「停止全部接管」（决策 44）。
        let recovering: Vec<String> = self
            .recovering_sessions()
            .into_iter()
            .map(Self::session_name)
            .collect();
        let primary = if !self.status_valid {
            Primary::Reconnect
        } else if sessions.is_empty() && !self.vm.any_running() && !recovering_vm {
            Primary::Environments
        } else if !recovering.is_empty() {
            Primary::Recover
        } else if self.gone_scope().is_some() {
            Primary::Abandon
        } else {
            Primary::Stop
        };
        let reason = super::recovery::summary(&sessions, Self::session_name);
        // 只在后台确认有接管记录时写目标名（状态没确认时会话列表为空）；
        // 和状态说的是同一批环境，多个时写「N 个环境」。
        let target = look.target_label(&owned);
        let running = self.busy.or(self.reading_kind.filter(|_| self.reading));
        let busy = match running {
            Some(kind) if self.busy.is_some() => {
                Some(format!("{}正在{}…", self.target_prefix(), kind.label()))
            }
            Some(kind) => Some(format!("正在{}…", kind.label())),
            None if self.confirmation.is_some() => Some("等待在主窗口确认".to_owned()),
            None => None,
        };
        Snapshot {
            vm: self.vm.visible().then(|| {
                use super::{hyperv::Action, tray::Command};
                if self.vm.count() > 1 {
                    return (format!("Hyper-V · {}", self.vm.summary()), None);
                }
                (
                    format!("Hyper-V · {} · {}", self.vm.name, self.vm.label()),
                    self.vm.main_action().and_then(|a| match a {
                        Action::Start => Some(Command::VmStart),
                        Action::Stop => Some(Command::VmStop),
                        Action::Recover => Some(Command::VmRecover),
                        _ => None,
                    }),
                )
            }),
            look,
            target,
            primary,
            busy,
            autostart: self.autostart_enabled,
            island: self.island_enabled,
            owned: owned.len(),
            recovering,
            reason,
            probe_targets: sessions
                .iter()
                .filter(|session| session["phase"] == "forwarding_managed")
                .count(),
            // 托盘「启动或停止接管」二级菜单：每个 WSL 2 环境一项（决策 51）。
            environments: self
                .distributions
                .iter()
                .filter(|distro| distro["version"].as_u64() == Some(2))
                .filter_map(|distro| {
                    let id = distro["id"].as_str()?;
                    Some(super::tray::TrayEnvironment {
                        name: distro["name"].as_str().unwrap_or(id).to_owned(),
                        action: super::tray::EnvironmentAction::of_phase(self.phase_for(id)),
                    })
                })
                .collect(),
        }
    }

    /// 接管中交给状态岛的环境信息：公网出口、DNS、UDP、连接数，说法和首页一致，
    /// 再加上被接管环境里的图形应用。只在后台确认正在接管时给；其余情况岛不显示这些。
    /// 多个环境在接管或需要恢复时改成每个环境一行（出口和速率），不列应用：应用列表
    /// 只跟着一个接管目标，和一列环境放在一起分不清应用会在哪个环境里启动。
    pub(crate) fn island_details(&self) -> Option<super::island::Details> {
        let text = |value: &Value| value.as_str().map(str::to_owned);
        let owned = self.owned_sessions();
        let vm_recovery = self.vm.recovering();
        if owned.len() > 1 || self.vm.any_running() || vm_recovery {
            let mut environments: Vec<_> = owned
                .into_iter()
                .map(|session| {
                    let exit = &session["recent_exit"];
                    let traffic = &session["forwarding"]["traffic"];
                    let rate = |key: &str| traffic[key].as_f64().unwrap_or_default().max(0.) as f32;
                    let recovering = session["phase"] == "recovery_required";
                    super::island::Environment {
                        name: Self::session_name(session),
                        exit_ip: text(&exit["ip"]),
                        exit_country: text(&exit["country"]),
                        exit_matches: exit["matches_residential"].as_bool(),
                        recovering,
                        rates: (!recovering && traffic.is_object()).then(|| super::island::Rates {
                            up: rate("tx_bytes_per_sec"),
                            down: rate("rx_bytes_per_sec"),
                        }),
                    }
                })
                .collect();
            for machine in self.vm.rows() {
                if machine.phase() == Some(wsl_proxyctl::hyperv_desktop::Phase::Recover) {
                    environments.push(super::island::Environment {
                        name: format!("Hyper-V · {}", machine.name),
                        exit_ip: None,
                        exit_country: None,
                        exit_matches: None,
                        recovering: true,
                        rates: None,
                    });
                } else if let Some(live) = machine.live() {
                    environments.push(super::island::Environment {
                        name: format!("Hyper-V · {}", machine.name),
                        exit_ip: None,
                        exit_country: None,
                        exit_matches: Some(true),
                        recovering: false,
                        rates: Some(super::island::Rates {
                            up: live["traffic"]["tx_bytes_per_sec"]
                                .as_f64()
                                .unwrap_or_default() as f32,
                            down: live["traffic"]["rx_bytes_per_sec"]
                                .as_f64()
                                .unwrap_or_default() as f32,
                        }),
                    });
                }
            }
            return Some(super::island::Details {
                apps: super::island::Apps::Listed(Default::default()),
                environments,
                ..Default::default()
            });
        }
        self.island_target()?;
        let status = self.status();
        let exit = &status["recent_exit"];
        Some(super::island::Details {
            exit_ip: text(&exit["ip"]),
            exit_country: text(&exit["country"]),
            exit_matches: exit["matches_residential"].as_bool(),
            dns_managed: status["dns_managed"] == true,
            dns_latency_ms: status["startup_verified"]["dns_latency_ms"].as_f64(),
            udp: self.udp_summary().0,
            active_tcp: status["forwarding"]["active_tcp"].as_u64(),
            apps: self.island_apps_state(),
            launching: self.island_launching.clone(),
            environments: Vec::new(),
        })
    }

    /// 流量卡：速率曲线和本次接管的路由判定占比。没接管时也画一条 0 基线，
    /// 不是只显示一句空态。
    fn traffic_card(&self) -> Div {
        const TITLE: &str = "流量";
        const CAPTION: &str = "上行 / 下行速率，约 2 秒采样一次";
        if !self.status_valid && !self.vm.any_running() {
            return chart_card(
                TITLE,
                CAPTION,
                div()
                    .flex()
                    .flex_1()
                    .items_center()
                    .justify_center()
                    .child(empty_note("后台状态未确认，暂停采样。")),
            );
        }
        let routes = route_counts(self.forwarding_data());
        let idle = routes.is_none();
        let active = self
            .live_connections
            .iter()
            .filter(|row| row.active())
            .count()
            + self
                .vm
                .rows()
                .filter_map(|m| m.live())
                .filter_map(|v| v["active_tcp"].as_u64())
                .sum::<u64>() as usize;
        let per_second = |value: f64| format!("{}/s", bytes(value.max(0.) as u64));
        let summary = if idle {
            "未接管 · 启动接管后开始采样".to_owned()
        } else {
            match self.traffic_history.first() {
                Some(first) => {
                    let span = first.at.elapsed().as_secs();
                    let span = if span < 60 {
                        format!("{span} 秒")
                    } else {
                        format!("{} 分 {} 秒", span / 60, span % 60)
                    };
                    let peak = |pick: fn(&TrafficSample) -> f32| {
                        self.traffic_history.iter().map(pick).fold(0., f32::max) as f64
                    };
                    format!(
                        "活动连接 {active} · 最近 {span}峰值 ↑ {} ↓ {}",
                        per_second(peak(|sample| sample.tx)),
                        per_second(peak(|sample| sample.rx)),
                    )
                }
                None => format!("活动连接 {active} · 等待第一个采样"),
            }
        };
        // 横轴按样本顺序等距排列，刻度写的是该样本距现在多久。
        let mut data = self
            .traffic_history
            .iter()
            .map(|sample| {
                let age = sample.at.elapsed().as_secs();
                let label = if age == 0 {
                    "刚刚".to_owned()
                } else {
                    format!("{age} 秒前")
                };
                (label, *sample)
            })
            .collect::<Vec<_>>();
        // 还没有样本时补一条 0 速率的基线：未接管和刚接管的头两秒也能看到图表。
        let placeholder = data.is_empty();
        if placeholder {
            let now = std::time::Instant::now();
            data = ["2 分钟前", "90 秒前", "60 秒前", "30 秒前", "现在"]
                .into_iter()
                .map(|label| {
                    (
                        label.to_owned(),
                        TrafficSample {
                            at: now,
                            tx: 0.,
                            rx: 0.,
                        },
                    )
                })
                .collect();
        }
        let mut chart = AreaChart::new(data)
            .id("traffic-trend")
            .x(|point| point.0.clone())
            .y(|point| point.1.tx)
            .stroke(rgb(CHART_UP))
            .fill(rgb(CHART_UP).opacity(0.14))
            .name("上行")
            .y(|point| point.1.rx)
            .stroke(rgb(INK))
            .fill(rgb(INK).opacity(0.12))
            .name("下行")
            .x_tick_count(5)
            .tooltip_value(move |_, _, value| per_second(value).into());
        if placeholder {
            // 全是 0 时曲线没有纵向范围，钉一个固定范围并留出底部空隙，让 0 基线画出来。
            chart = chart.y_domain(0f32, 1024f32).y_padding(10., 12.);
        }
        chart_card(
            TITLE,
            CAPTION,
            div()
                .id("overview-traffic-body")
                .flex()
                .flex_col()
                .gap_2()
                .flex_1()
                .min_h_0()
                .child(truncated("overview-traffic-summary", summary).font_family(MONO_FONT))
                .child(div().flex_1().min_h(px(96.)).child(chart))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .text_color(rgb(MUTED))
                        .child(status_dot(CHART_UP))
                        .child("上行")
                        .child(status_dot(INK))
                        .child("下行"),
                )
                .children(routes.map(route_section)),
        )
    }

    /// 后台运行日志里最新的几条，时间和内容都来自 SQLite，不受日志页筛选影响。
    fn timeline_card(&self) -> Div {
        const TITLE: &str = "事件时间线";
        const CAPTION: &str = "后台运行日志里最新的事件";
        if self.events.is_empty() {
            let (message, color) = match &self.events_error {
                Some(error) => (format!("读取运行事件失败：{error}"), RUST),
                None if !self.events_loaded => ("正在读取运行事件…".to_owned(), MUTED),
                None => ("暂无运行事件。".to_owned(), MUTED),
            };
            return chart_card(TITLE, CAPTION, empty_note(message).text_color(rgb(color)));
        }
        let mut list = div()
            .id("overview-timeline-list")
            .flex()
            .flex_col()
            .gap_2()
            .flex_1()
            .min_h_0()
            .overflow_y_scroll();
        if let Some(error) = &self.events_error {
            list = list.child(alert(
                "overview-events-error",
                AlertTone::Error,
                format!("刷新失败，下面是上次读到的事件：{error}"),
            ));
        }
        for event in &self.events {
            let color = match event.level.as_str() {
                "error" => RUST,
                "warning" => AMBER,
                _ => TEAL,
            };
            let time = event_time(&event.occurred_at);
            let context = event.context();
            let detail = if context.is_empty() {
                time.to_owned()
            } else {
                format!("{time} · {context}")
            };
            list = list.child(
                div()
                    .flex()
                    .items_start()
                    .gap_2()
                    .child(div().pt(px(7.)).flex_shrink_0().child(status_dot(color)))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w_0()
                            .child(
                                truncated(
                                    ("timeline-message", event.id as u64),
                                    event.message.clone(),
                                )
                                .text_sm(),
                            )
                            .child(
                                truncated(("timeline-detail", event.id as u64), detail)
                                    .text_sm()
                                    .text_color(rgb(MUTED)),
                            ),
                    ),
            );
        }
        chart_card(TITLE, CAPTION, list)
    }

    /// 全局 UDP 始终显示最差状态，发生异常时同时标明来源。
    pub(crate) fn udp_summary(&self) -> (&'static str, Option<String>) {
        if !self.status_valid {
            return ("未知", None);
        }
        worst_udp(&self.sessions)
    }
}

fn worst_udp(sessions: &[Value]) -> (&'static str, Option<String>) {
    let rank = |label: &str| match label {
        "需要恢复" => 4,
        "已阻断" => 3,
        "未确认" => 2,
        "经代理链" => 1,
        _ => 0,
    };
    sessions
        .iter()
        .filter(|session| session["phase"] != "idle")
        .map(|session| (udp_state(session), session))
        .max_by_key(|(label, _)| rank(label))
        .map(|(label, session)| {
            (
                label,
                (rank(label) > 1).then(|| Desktop::session_name(session)),
            )
        })
        .unwrap_or(("未接管", None))
}

/// 一个在接管或需要恢复的环境的应用 UDP 走向。
fn udp_state(session: &Value) -> &'static str {
    match session["phase"].as_str() {
        Some("recovery_required") => "需要恢复",
        Some("forwarding_managed") => {
            match session["startup_verified"]["udp_supported"].as_bool() {
                Some(true) => "经代理链",
                Some(false) => "已阻断",
                None => "未确认",
            }
        }
        _ => "未确认",
    }
}

/// 先合并所有转发环境的计数再计算占比。没有转发与刚开始转发、计数为零分开显示。
fn route_counts<'a>(sessions: impl IntoIterator<Item = &'a Value>) -> Option<[u128; 4]> {
    sessions
        .into_iter()
        .filter(|s| s["forwarding"].is_object() || s["counters"].is_object())
        .map(|s| {
            let counters = if s["forwarding"].is_object() {
                &s["forwarding"]["counters"]
            } else {
                &s["counters"]
            };
            let count = |key: &str| u128::from(counters[key].as_u64().unwrap_or_default());
            [
                count("direct_tcp") + count("direct_udp"),
                count("chain_tcp") + count("chain_udp"),
                count("dns_tcp") + count("dns_udp"),
                count("rejected_tcp") + count("rejected_udp"),
            ]
        })
        .reduce(|a, b| std::array::from_fn(|i| a[i] + b[i]))
}

fn route_section([direct, chain, dns, rejected]: [u128; 4]) -> Stateful<Div> {
    let counts = [
        ("直连", direct, ROUTE_DIRECT),
        ("代理转发", chain, TEAL),
        ("DNS", dns, AMBER),
        ("拒绝", rejected, RUST),
    ];
    let total = direct + chain + dns + rejected;
    let share = |count: u128| {
        if total == 0 {
            0.
        } else {
            count as f32 / total as f32
        }
    };
    let tip = counts
        .iter()
        .fold(
            Tip::new("路由判定（各环境本次接管以来的合计）"),
            |tip, (label, count, _)| tip.row(*label, format!("{count} 次")),
        )
        .note("TCP 每条连接计一次，UDP 每个数据报计一次")
        .note("所以这不是流量占比，也不是连接数占比");
    let header = div()
        .flex()
        .items_center()
        .justify_between()
        .child(div().text_color(rgb(MUTED)).child("路由判定"))
        .child(
            div()
                .font_family(MONO_FONT)
                .text_color(rgb(MUTED))
                .child(format!("共 {total} 次")),
        );
    let body = if total == 0 {
        div()
            .text_color(rgb(MUTED))
            .child("暂无路由样本，产生连接后显示占比。")
    } else {
        div()
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .flex()
                    .h(px(8.))
                    .w_full()
                    .rounded_full()
                    .overflow_hidden()
                    .bg(rgb(SURFACE_SOFT))
                    .children(counts.iter().filter(|(_, count, _)| *count > 0).map(
                        |(_, count, color)| {
                            div().h_full().w(relative(share(*count))).bg(rgb(*color))
                        },
                    )),
            )
            .child(div().flex().flex_wrap().gap_3().children(counts.iter().map(
                |(label, count, color)| {
                    div()
                        .flex()
                        .items_center()
                        .gap_1()
                        .child(status_dot(*color))
                        .child(format!("{label} {:.0}%", share(*count) * 100.))
                },
            )))
    };
    div()
        .id("route-section")
        .flex()
        .flex_col()
        .gap_1()
        .pt_2()
        .border_t_1()
        .border_color(rgb(RULE))
        .child(header)
        .child(body)
        .tooltip(move |window, cx| tip.build(window, cx))
}

/// 图表卡片里的空态说明。
fn empty_note(message: impl Into<SharedString>) -> Div {
    div()
        .p_4()
        .bg(rgb(SURFACE_SOFT))
        .rounded(px(RADIUS_CONTROL))
        .text_sm()
        .text_color(rgb(MUTED))
        .child(message.into())
}

/// 运行日志时间「2026-11-23 21:16:13」去掉年份；格式不符时原样返回。
fn event_time(occurred_at: &str) -> &str {
    occurred_at
        .get(5..)
        .filter(|_| occurred_at.len() == 19)
        .unwrap_or(occurred_at)
}

#[cfg(test)]
mod tests {
    use super::{route_counts, worst_udp};
    use serde_json::json;

    #[test]
    fn route_counts_combine_tcp_and_udp_from_all_environments() {
        let sessions = [
            json!({"forwarding":{"counters":{"direct_tcp":32,"chain_tcp":392}}}),
            json!({"forwarding":{"counters":{"direct_udp":1,"chain_udp":3,"dns_tcp":2,"rejected_udp":4}}}),
            json!({"phase":"idle"}),
        ];
        assert_eq!(route_counts(&sessions), Some([33, 395, 2, 4]));
        assert_eq!(route_counts(&sessions[2..]), None);
        assert_eq!(route_counts(&[json!({"forwarding":{}})]), Some([0; 4]));
    }

    #[test]
    fn udp_warning_names_the_environment_responsible_for_it() {
        let sessions = [
            json!({"phase":"forwarding_managed","active_target":"Env-A","startup_verified":{"udp_supported":true}}),
            json!({"phase":"forwarding_managed","active_target":"Env-B","startup_verified":{"udp_supported":false}}),
            json!({"phase":"recovery_required","recorded_target":"Env-C"}),
        ];
        assert_eq!(worst_udp(&sessions), ("需要恢复", Some("Env-C".into())));
        assert_eq!(worst_udp(&sessions[..2]), ("已阻断", Some("Env-B".into())));
        assert_eq!(worst_udp(&sessions[..1]), ("经代理链", None));
        assert_eq!(worst_udp(&[]), ("未接管", None));
    }
}
