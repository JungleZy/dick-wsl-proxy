//! 托盘显示什么、菜单有哪些项。界面线程按后台状态算出 [`Snapshot`]，托盘线程只照着画；
//! 这里只有数据和规则，不碰 Win32。

/// 托盘图标的样子，对应首页保护状态的几种情况。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Look {
    /// 后台没连上，或者状态没确认。接管可能仍在生效，所以不能画成「未接管」。
    #[default]
    Unknown,
    Idle,
    Managed,
    Scoped,
    Recovery,
}

impl Look {
    pub(crate) const ALL: [Self; 5] = [
        Self::Unknown,
        Self::Idle,
        Self::Managed,
        Self::Scoped,
        Self::Recovery,
    ];

    /// `phase` 是后台状态里的阶段；状态无效时一律算未确认，和首页一致。
    pub(crate) fn from_status(status_valid: bool, phase: &str) -> Self {
        if !status_valid {
            return Self::Unknown;
        }
        match phase {
            "idle" => Self::Idle,
            "forwarding_managed" => Self::Managed,
            "forwarding_scoped" => Self::Scoped,
            "recovery_required" => Self::Recovery,
            _ => Self::Unknown,
        }
    }

    /// 状态后面跟着的目标：和状态说的是同一批环境。需要恢复时只数需要恢复的，其余只数
    /// 在转发的；一个就写名字，多个写「N 个环境」。`owned` 是接管中或需要恢复的会话的
    /// （阶段，名字）；空闲和状态未确认时没有目标。
    pub(crate) fn target_label(self, owned: &[(&str, String)]) -> Option<String> {
        let counts = |phase: &str| match self {
            Self::Recovery => phase == "recovery_required",
            Self::Managed | Self::Scoped => phase.starts_with("forwarding"),
            Self::Unknown | Self::Idle => false,
        };
        let mut names = owned
            .iter()
            .filter(|(phase, _)| counts(phase))
            .map(|(_, name)| name);
        let first = names.next()?;
        match names.count() {
            0 => Some(first.clone()),
            more => Some(format!("{} 个环境", more + 1)),
        }
    }

    /// 只有接管中才动：动效只表达「正在接管」这一件事。
    pub(crate) fn animated(self) -> bool {
        self == Self::Managed
    }

    /// 和主窗口状态栏、首页保护状态的用词一致。
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Unknown => "后台状态未确认",
            Self::Idle => "未接管",
            Self::Managed => "接管中",
            Self::Scoped => "诊断转发中",
            Self::Recovery => "需要恢复",
        }
    }
}

/// 菜单里的主操作。启动接管在各环境的页面上（决策 40），托盘只负责停止全部接管和
/// 带用户去对应的页面；有环境需要恢复时先带用户去恢复（决策 44）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Primary {
    #[default]
    Reconnect,
    /// 空闲：去环境页选一个环境启动接管。
    Environments,
    /// 需要恢复：去那个环境的页面恢复或放弃。
    Recover,
    Stop,
    /// 需要恢复、但那个发行版已经不在 WSL 里：没有页面可去，直接放弃记录。
    Abandon,
}

impl Primary {
    pub(crate) fn command(self) -> Command {
        match self {
            Self::Reconnect => Command::Reconnect,
            Self::Environments => Command::Environments,
            Self::Recover => Command::Recover,
            Self::Stop => Command::Stop,
            Self::Abandon => Command::Abandon,
        }
    }

    /// 只是带用户去某一页，不发请求，界面忙的时候也能点。
    pub(crate) fn navigates(self) -> bool {
        matches!(self, Self::Environments | Self::Recover)
    }
}

/// 界面线程交给托盘线程的全部信息。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Snapshot {
    /// Separate command IDs keep VM requests outside name-based WSL lookups.
    pub(crate) vm: Option<(String, Option<Command>)>,
    pub(crate) look: Look,
    /// 正在接管或需要恢复的发行版，多个时是「N 个环境」；空闲和状态未确认时为空。
    pub(crate) target: Option<String>,
    pub(crate) primary: Primary,
    /// 界面有操作在进行或在等确认时的说明，例如「正在启动接管…」。
    /// 这时会发请求的菜单项置灰：点了界面也会拒绝。
    pub(crate) busy: Option<String>,
    pub(crate) autostart: bool,
    /// 屏幕顶部状态岛是否打开。
    pub(crate) island: bool,
    /// 在接管或需要恢复的环境有几个（决策 40）；主操作「停止」多于一个时是停止全部。
    pub(crate) owned: usize,
    /// 需要恢复、页面还能打开的环境名（决策 44）。多于一个时托盘的「去恢复接管」是
    /// 二级菜单，每个环境一项。
    pub(crate) recovering: Vec<String>,
    /// 需要恢复的原因，每个环境「名字：结论」，多个用「；」连起来；没有时为空。
    pub(crate) reason: Option<String>,
    /// 完整接管中、能检测公网出口的环境有几个。有一个就能检测（不管别的环境是不是
    /// 需要恢复）；多于一个时去连接页按环境选（审查第 8 条）。
    pub(crate) probe_targets: usize,
    /// 可以接管的每个环境（WSL 2）和它现在能做的事，给「启动或停止接管」二级菜单
    /// （决策 51）。
    pub(crate) environments: Vec<TrayEnvironment>,
}

/// 二级菜单里的一个环境。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TrayEnvironment {
    pub(crate) name: String,
    pub(crate) action: EnvironmentAction,
}

/// 一个环境在托盘里能做的事，跟着它的阶段走。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EnvironmentAction {
    /// 空闲：启动接管。要在主窗口里预检、确认，所以会叫出主窗口。
    Start,
    /// 接管中：停止接管并恢复直连，在托盘里原地确认。
    Stop,
    /// 需要恢复：恢复直连（也是停止），同样原地确认。
    Recover,
    /// 后台状态未确认：什么都不能做。
    Unknown,
}

impl EnvironmentAction {
    pub(crate) fn of_phase(phase: &str) -> Self {
        match phase {
            "idle" => Self::Start,
            "recovery_required" => Self::Recover,
            phase if phase.starts_with("forwarding") => Self::Stop,
            _ => Self::Unknown,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Start => "启动接管",
            Self::Stop => "停止接管",
            Self::Recover => "恢复直连",
            Self::Unknown => "状态未确认",
        }
    }
}

impl Snapshot {
    /// 界面还没发布过状态时的样子。
    pub(crate) const INITIAL: Self = Self {
        vm: None,
        look: Look::Unknown,
        target: None,
        primary: Primary::Reconnect,
        busy: None,
        autostart: false,
        island: true,
        owned: 0,
        recovering: Vec::new(),
        reason: None,
        probe_targets: 0,
        environments: Vec::new(),
    };

    /// 一行状态，例如「接管中 · Ubuntu-24.04」。
    pub(crate) fn status_line(&self) -> String {
        match &self.target {
            Some(target) => format!("{} · {target}", self.look.label()),
            None => self.look.label().to_owned(),
        }
    }

    /// 悬停提示：第一行是程序名，下面是状态、需要恢复的原因和正在进行的操作。
    /// Windows 只显示前 127 个字符，原因放在操作前面也只会截掉末尾。
    pub(crate) fn tooltip(&self) -> String {
        let title = if super::super::backend::attached() {
            "WSL Proxy · Hyper-V"
        } else {
            "WSL Proxy"
        };
        let mut tip = format!("{title}\n{}", self.status_line());
        if let Some((vm, _)) = &self.vm {
            tip.push('\n');
            tip.push_str(vm);
        }
        if let Some(reason) = self.reason.as_ref().filter(|_| self.look == Look::Recovery) {
            tip.push('\n');
            tip.push_str(reason);
        }
        if let Some(busy) = &self.busy {
            tip.push('\n');
            tip.push_str(busy);
        }
        tip
    }
}

/// 菜单命令。编号从 1 开始，`TrackPopupMenu` 用 0 表示没有选任何一项。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Command {
    Hyperv,
    VmStart,
    VmStop,
    VmRecover,
    /// 「去恢复接管」二级菜单里的一项：[`Snapshot::recovering`] 里第几个环境。
    RecoverOne(usize),
    /// 「启动或停止接管」二级菜单里的一项：[`Snapshot::environments`] 里第几个环境。
    /// 启动叫出主窗口去预检、确认；停止（和恢复直连）在托盘里原地确认过才发出。
    StartOne(usize),
    StopOne(usize),
    Open,
    Reconnect,
    Environments,
    Recover,
    Stop,
    /// 托盘或状态岛上已经原地确认过的「停止全部接管」：界面直接执行，不再弹确认框，
    /// 也不叫出主窗口（决策 48）。不出现在菜单里。
    StopNow,
    Abandon,
    Probe,
    Connections,
    Logs,
    Autostart,
    Island,
    Detach,
    Exit,
}

impl Command {
    const ALL: [Self; 18] = [
        Self::Open,
        Self::Reconnect,
        Self::Environments,
        Self::Recover,
        Self::Stop,
        Self::StopNow,
        Self::Abandon,
        Self::Probe,
        Self::Connections,
        Self::Logs,
        Self::Autostart,
        Self::Island,
        Self::Exit,
        Self::Hyperv,
        Self::VmStart,
        Self::VmStop,
        Self::VmRecover,
        Self::Detach,
    ];

    pub(crate) fn id(self) -> usize {
        match self {
            Self::RecoverOne(index) => return RECOVER_ONE_BASE + index,
            Self::StartOne(index) => return START_ONE_BASE + index,
            Self::StopOne(index) => return STOP_ONE_BASE + index,
            _ => {}
        }
        Self::ALL
            .iter()
            .position(|command| *command == self)
            .map_or(0, |index| index + 1)
    }

    pub(crate) fn from_id(id: usize) -> Option<Self> {
        if let Some(index) = id.checked_sub(STOP_ONE_BASE) {
            return Some(Self::StopOne(index));
        }
        if let Some(index) = id.checked_sub(START_ONE_BASE) {
            return Some(Self::StartOne(index));
        }
        if let Some(index) = id.checked_sub(RECOVER_ONE_BASE) {
            return Some(Self::RecoverOne(index));
        }
        id.checked_sub(1)
            .and_then(|index| Self::ALL.get(index))
            .copied()
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Hyperv => "查看虚拟机",
            Self::VmStart => "启动虚拟机",
            Self::VmStop => "停止并关机",
            Self::VmRecover => "恢复隔离",
            Self::Open => "打开 WSL Proxy",
            Self::Reconnect => "重新连接后台",
            Self::Environments => "打开环境页",
            Self::Recover | Self::RecoverOne(_) => "去恢复接管",
            Self::StartOne(_) => "启动接管",
            Self::StopOne(_) => "停止接管",
            Self::Stop | Self::StopNow => "停止全部接管",
            Self::Abandon => "放弃记录",
            Self::Probe => "检测公网出口",
            Self::Connections => "查看连接记录",
            Self::Logs => "查看运行日志",
            Self::Autostart => "开机自动启动",
            Self::Island => "显示顶部状态岛",
            Self::Detach => "退出桌面，保留后台",
            Self::Exit => "停止并退出",
        }
    }
}

/// 二级菜单里各环境那几项的编号从这里开始，和固定命令的编号分开；每段留 100 个。
const RECOVER_ONE_BASE: usize = 100;
const START_ONE_BASE: usize = 200;
const STOP_ONE_BASE: usize = 300;
/// 「启动或停止接管」二级菜单最多列几个环境，编号不越段。
const ENVIRONMENT_ITEMS: usize = 99;

/// 菜单的一行。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Entry {
    /// 二级菜单：标题和里面的各项（命令，文字，能不能点）。
    Submenu {
        label: String,
        items: Vec<(Command, String, bool)>,
    },
    /// 只显示、不能点的说明文字。
    Text(String),
    Separator,
    Item {
        command: Command,
        label: &'static str,
        enabled: bool,
        checked: bool,
        /// 加粗显示，等同于单击、双击图标。
        default: bool,
    },
}

fn item(command: Command, enabled: bool) -> Entry {
    Entry::Item {
        command,
        label: command.label(),
        enabled,
        checked: false,
        default: false,
    }
}

/// 右键菜单。各项位置固定，只换主操作的文字和置灰状态，免得用户每次都要重新找。
pub(crate) fn menu(snapshot: &Snapshot) -> Vec<Entry> {
    let idle_ui = snapshot.busy.is_none();
    let mut entries = vec![Entry::Text(snapshot.status_line())];
    entries.extend(snapshot.busy.clone().map(Entry::Text));
    entries.extend([
        Entry::Separator,
        Entry::Item {
            command: Command::Open,
            label: Command::Open.label(),
            enabled: true,
            checked: false,
            default: true,
        },
        Entry::Separator,
    ]);
    // 多个环境需要恢复时，「去恢复接管」展开成每个环境一项（决策 44）。去恢复只是
    // 打开页面，界面忙时也能点。
    if snapshot.primary == Primary::Recover && snapshot.recovering.len() > 1 {
        entries.push(Entry::Submenu {
            label: format!("去恢复接管（{} 个）", snapshot.recovering.len()),
            items: snapshot
                .recovering
                .iter()
                .enumerate()
                .map(|(index, name)| (Command::RecoverOne(index), name.clone(), true))
                .collect(),
        });
    } else {
        entries.push(item(
            snapshot.primary.command(),
            idle_ui || snapshot.primary.navigates(),
        ));
    }
    // 去恢复或放弃排在前面时，还有别的环境在接管：「停止全部接管」降为下一项。
    if matches!(snapshot.primary, Primary::Recover | Primary::Abandon) && snapshot.owned > 1 {
        entries.push(item(Command::Stop, idle_ui));
    }
    if let Some((label, action)) = &snapshot.vm {
        let mut items = vec![(Command::Hyperv, Command::Hyperv.label().to_owned(), true)];
        if let Some(command) = action {
            items.push((*command, command.label().to_owned(), idle_ui));
        }
        entries.push(Entry::Submenu {
            label: label.clone(),
            items,
        });
    }
    // 按环境启动或停止接管（决策 51）：每个环境一项，写它现在能做的事。
    // 界面忙时都置灰：启动和停止都会发请求。
    if !snapshot.environments.is_empty() {
        entries.push(Entry::Submenu {
            label: if snapshot.vm.is_some() {
                "WSL · 启动或停止接管"
            } else {
                "启动或停止接管"
            }
            .to_owned(),
            items: snapshot
                .environments
                .iter()
                .take(ENVIRONMENT_ITEMS)
                .enumerate()
                .map(|(index, environment)| {
                    let command = match environment.action {
                        EnvironmentAction::Start => Command::StartOne(index),
                        _ => Command::StopOne(index),
                    };
                    let enabled = idle_ui && environment.action != EnvironmentAction::Unknown;
                    let label = format!("{}：{}", environment.name, environment.action.label());
                    (command, label, enabled)
                })
                .collect(),
        });
    }
    entries.extend([
        Entry::Item {
            command: Command::Probe,
            label: if snapshot.probe_targets > 1 {
                "检测公网出口（去连接页选环境）"
            } else {
                Command::Probe.label()
            },
            enabled: idle_ui && snapshot.probe_targets > 0,
            checked: false,
            default: false,
        },
        Entry::Separator,
        item(Command::Connections, true),
        item(Command::Logs, true),
        Entry::Separator,
        Entry::Item {
            command: Command::Autostart,
            label: Command::Autostart.label(),
            enabled: true,
            checked: snapshot.autostart,
            default: false,
        },
        Entry::Item {
            command: Command::Island,
            label: Command::Island.label(),
            enabled: true,
            checked: snapshot.island,
            default: false,
        },
        Entry::Separator,
        // 忙的时候也能点：界面会说明为什么现在不能退出，比置灰更清楚。
        item(Command::Detach, true),
        item(Command::Exit, true),
    ]);
    entries
}

/// 按 UTF-16 写进 `buffer`，放不下就截断，最后一格一定是 NUL。
pub(crate) fn fill_wide(buffer: &mut [u16], text: &str) {
    let Some(last) = buffer.len().checked_sub(1) else {
        return;
    };
    let mut length = 0;
    for unit in text.encode_utf16().take(last) {
        buffer[length] = unit;
        length += 1;
    }
    // 不把代理对劈成两半：截断落在高位代理上就把它也去掉。
    if length == last && length > 0 && (0xD800..0xDC00).contains(&buffer[length - 1]) {
        length -= 1;
    }
    buffer[length..].fill(0);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot(look: Look, primary: Primary) -> Snapshot {
        Snapshot {
            look,
            primary,
            ..Snapshot::INITIAL
        }
    }

    fn enabled(entries: &[Entry], wanted: Command) -> Option<bool> {
        entries.iter().find_map(|entry| match entry {
            Entry::Item {
                command, enabled, ..
            } if *command == wanted => Some(*enabled),
            _ => None,
        })
    }

    #[test]
    fn only_a_managed_takeover_animates() {
        for look in Look::ALL {
            assert_eq!(look.animated(), look == Look::Managed, "{look:?}");
        }
    }

    #[test]
    fn an_unconfirmed_status_never_looks_idle() {
        assert_eq!(Look::from_status(false, "idle"), Look::Unknown);
        assert_eq!(
            Look::from_status(false, "forwarding_managed"),
            Look::Unknown
        );
        assert_eq!(Look::from_status(true, "something_new"), Look::Unknown);
        assert_eq!(Look::from_status(true, "idle"), Look::Idle);
        assert_eq!(Look::from_status(true, "forwarding_managed"), Look::Managed);
        assert_eq!(Look::from_status(true, "forwarding_scoped"), Look::Scoped);
        assert_eq!(Look::from_status(true, "recovery_required"), Look::Recovery);
    }

    #[test]
    fn a_same_named_wsl_environment_and_vm_use_separate_menu_commands() {
        let entries = menu(&Snapshot {
            vm: Some(("Sample".to_owned(), Some(Command::VmStop))),
            environments: vec![TrayEnvironment {
                name: "Sample".into(),
                action: EnvironmentAction::Start,
            }],
            ..Snapshot::INITIAL
        });
        let commands: Vec<_> = entries
            .iter()
            .filter_map(|e| match e {
                Entry::Submenu { items, .. } => Some(items.iter().map(|t| t.0).collect::<Vec<_>>()),
                _ => None,
            })
            .collect();
        assert_eq!(
            commands,
            vec![
                vec![Command::Hyperv, Command::VmStop],
                vec![Command::StartOne(0)]
            ]
        );
        for cmd in [
            Command::Hyperv,
            Command::VmStart,
            Command::VmStop,
            Command::VmRecover,
        ] {
            assert_eq!(Command::from_id(cmd.id()), Some(cmd));
            assert!(cmd.id() < RECOVER_ONE_BASE);
        }
    }
    #[test]
    fn command_ids_round_trip_and_zero_is_no_choice() {
        assert_eq!(Command::from_id(0), None);
        for command in Command::ALL {
            assert_ne!(command.id(), 0);
            assert_eq!(Command::from_id(command.id()), Some(command));
        }
        assert_eq!(Command::from_id(Command::ALL.len() + 1), None);
    }

    #[test]
    fn the_menu_offers_exactly_one_primary_action() {
        let primaries = [
            Command::Reconnect,
            Command::Environments,
            Command::Recover,
            Command::Stop,
            Command::Abandon,
        ];
        for (primary, expected) in [
            (Primary::Reconnect, Command::Reconnect),
            (Primary::Environments, Command::Environments),
            (Primary::Recover, Command::Recover),
            (Primary::Stop, Command::Stop),
            (Primary::Abandon, Command::Abandon),
        ] {
            let entries = menu(&snapshot(Look::Idle, primary));
            let offered: Vec<_> = primaries
                .iter()
                .filter(|command| enabled(&entries, **command).is_some())
                .collect();
            assert_eq!(offered, [&expected]);
        }
    }

    #[test]
    fn the_exit_probe_is_offered_while_any_environment_is_fully_taken_over() {
        for targets in [0, 1, 2] {
            let entries = menu(&Snapshot {
                probe_targets: targets,
                ..snapshot(Look::Recovery, Primary::Stop)
            });
            assert_eq!(enabled(&entries, Command::Probe), Some(targets > 0));
        }
        let several = menu(&Snapshot {
            probe_targets: 2,
            ..snapshot(Look::Managed, Primary::Stop)
        });
        assert!(several.iter().any(|entry| matches!(
            entry,
            Entry::Item { command: Command::Probe, label, .. } if label.contains("选环境")
        )));
    }

    #[test]
    fn a_busy_interface_greys_out_requests_but_not_navigation_or_exit() {
        let busy = |primary| Snapshot {
            busy: Some("正在启动接管…".into()),
            ..snapshot(Look::Managed, primary)
        };
        let entries = menu(&busy(Primary::Stop));
        assert_eq!(enabled(&entries, Command::Stop), Some(false));
        assert_eq!(enabled(&entries, Command::Probe), Some(false));
        assert_eq!(enabled(&entries, Command::Open), Some(true));
        assert_eq!(enabled(&entries, Command::Logs), Some(true));
        assert_eq!(enabled(&entries, Command::Exit), Some(true));
        assert_eq!(entries[1], Entry::Text("正在启动接管…".into()));
        for primary in [Primary::Environments, Primary::Recover] {
            let entries = menu(&busy(primary));
            assert_eq!(enabled(&entries, primary.command()), Some(true));
        }
    }

    #[test]
    fn the_autostart_and_island_items_show_the_current_settings() {
        let checked = |snapshot: Snapshot, wanted: Command| {
            menu(&snapshot).into_iter().find_map(|entry| match entry {
                Entry::Item {
                    command, checked, ..
                } if command == wanted => Some(checked),
                _ => None,
            })
        };
        for on in [true, false] {
            let autostart = Snapshot {
                autostart: on,
                ..Snapshot::INITIAL
            };
            assert_eq!(checked(autostart, Command::Autostart), Some(on));
            let island = Snapshot {
                island: on,
                ..Snapshot::INITIAL
            };
            assert_eq!(checked(island, Command::Island), Some(on));
        }
    }

    #[test]
    fn the_tooltip_names_the_state_target_and_running_operation() {
        let mut snapshot = Snapshot {
            target: Some("Test-Target".into()),
            ..snapshot(Look::Managed, Primary::Stop)
        };
        assert_eq!(snapshot.tooltip(), "WSL Proxy\n接管中 · Test-Target");
        snapshot.busy = Some("正在检测出口…".into());
        assert_eq!(
            snapshot.tooltip(),
            "WSL Proxy\n接管中 · Test-Target\n正在检测出口…"
        );
        assert_eq!(Snapshot::INITIAL.tooltip(), "WSL Proxy\n后台状态未确认");
    }

    #[test]
    fn several_environments_to_recover_get_a_submenu_and_stop_all_comes_next() {
        let several = Snapshot {
            recovering: vec!["Test-Alpha".into(), "Test-Beta".into()],
            owned: 3,
            ..snapshot(Look::Recovery, Primary::Recover)
        };
        let entries = menu(&several);
        let submenu = entries.iter().find_map(|entry| match entry {
            Entry::Submenu { label, items } => Some((label.clone(), items.clone())),
            _ => None,
        });
        assert_eq!(
            submenu,
            Some((
                "去恢复接管（2 个）".to_owned(),
                vec![
                    (Command::RecoverOne(0), "Test-Alpha".to_owned(), true),
                    (Command::RecoverOne(1), "Test-Beta".to_owned(), true),
                ]
            ))
        );
        assert_eq!(enabled(&entries, Command::Recover), None);
        assert_eq!(enabled(&entries, Command::Stop), Some(true));

        let one = Snapshot {
            recovering: vec!["Test-Alpha".into()],
            owned: 2,
            ..snapshot(Look::Recovery, Primary::Recover)
        };
        let entries = menu(&one);
        assert_eq!(enabled(&entries, Command::Recover), Some(true));
        assert_eq!(enabled(&entries, Command::Stop), Some(true));
        let alone = Snapshot { owned: 1, ..one };
        assert_eq!(enabled(&menu(&alone), Command::Stop), None);
    }

    #[test]
    fn per_environment_ids_stay_apart_from_each_other_and_the_fixed_commands() {
        for index in [0, 1, 7, 98] {
            for command in [
                Command::RecoverOne(index),
                Command::StartOne(index),
                Command::StopOne(index),
            ] {
                assert!(command.id() > Command::ALL.len());
                assert_eq!(Command::from_id(command.id()), Some(command));
            }
        }
    }

    #[test]
    fn each_environment_can_be_started_or_stopped_from_the_tray() {
        let environment = |name: &str, phase: &str| TrayEnvironment {
            name: name.into(),
            action: EnvironmentAction::of_phase(phase),
        };
        let snapshot = Snapshot {
            environments: vec![
                environment("Test-Alpha", "idle"),
                environment("Test-Beta", "forwarding_managed"),
                environment("Test-Gamma", "recovery_required"),
                environment("Test-Delta", "unknown"),
            ],
            ..snapshot(Look::Managed, Primary::Stop)
        };
        let items = |snapshot: &Snapshot| {
            menu(snapshot).into_iter().find_map(|entry| match entry {
                Entry::Submenu { label, items } if label == "启动或停止接管" => Some(items),
                _ => None,
            })
        };
        assert_eq!(
            items(&snapshot),
            Some(vec![
                (
                    Command::StartOne(0),
                    "Test-Alpha：启动接管".to_owned(),
                    true
                ),
                (Command::StopOne(1), "Test-Beta：停止接管".to_owned(), true),
                (Command::StopOne(2), "Test-Gamma：恢复直连".to_owned(), true),
                (
                    Command::StopOne(3),
                    "Test-Delta：状态未确认".to_owned(),
                    false
                ),
            ])
        );
        // 界面忙时都置灰。
        let busy = Snapshot {
            busy: Some("正在启动接管…".into()),
            ..snapshot.clone()
        };
        assert!(items(&busy).unwrap().iter().all(|(_, _, enabled)| !enabled));
        // 没有环境时不出现这个二级菜单。
        assert_eq!(items(&Snapshot::INITIAL), None);
    }

    #[test]
    fn the_tooltip_says_why_recovery_is_needed() {
        let snapshot = Snapshot {
            target: Some("Test-Alpha".into()),
            reason: Some("Test-Alpha：断网失败，可能直连".into()),
            ..snapshot(Look::Recovery, Primary::Recover)
        };
        assert_eq!(
            snapshot.tooltip(),
            "WSL Proxy\n需要恢复 · Test-Alpha\nTest-Alpha：断网失败，可能直连"
        );
    }

    #[test]
    fn the_target_counts_the_environments_the_state_is_about() {
        let session = |phase, name: &str| (phase, name.to_owned());
        let managed = session("forwarding_managed", "Test-Alpha");
        let scoped = session("forwarding_scoped", "Test-Beta");
        let stuck = session("recovery_required", "Test-Gamma");
        assert_eq!(Look::Managed.target_label(&[]), None);
        assert_eq!(
            Look::Managed
                .target_label(std::slice::from_ref(&managed))
                .as_deref(),
            Some("Test-Alpha")
        );
        assert_eq!(
            Look::Managed
                .target_label(&[managed.clone(), scoped.clone()])
                .as_deref(),
            Some("2 个环境")
        );
        // 一个在转发、一个要恢复：状态是需要恢复，目标就是要恢复的那一个。
        assert_eq!(
            Look::Recovery
                .target_label(&[managed.clone(), stuck.clone()])
                .as_deref(),
            Some("Test-Gamma")
        );
        assert_eq!(
            Look::Recovery
                .target_label(&[
                    managed.clone(),
                    stuck.clone(),
                    session("recovery_required", "Test-Delta")
                ])
                .as_deref(),
            Some("2 个环境")
        );
        assert_eq!(
            Look::Idle.target_label(std::slice::from_ref(&managed)),
            None
        );
        assert_eq!(Look::Unknown.target_label(&[managed]), None);

        let snapshot = Snapshot {
            target: Some("2 个环境".into()),
            ..snapshot(Look::Managed, Primary::Stop)
        };
        assert_eq!(snapshot.status_line(), "接管中 · 2 个环境");
        assert_eq!(snapshot.tooltip(), "WSL Proxy\n接管中 · 2 个环境");
    }

    #[test]
    fn wide_text_is_cut_to_fit_and_always_ends_with_nul() {
        let mut buffer = [0xFFFF_u16; 6];
        fill_wide(&mut buffer, "WSL");
        assert_eq!(buffer, [87, 83, 76, 0, 0, 0]);
        fill_wide(&mut buffer, "WSL Proxy");
        assert_eq!(buffer, [87, 83, 76, 32, 80, 0]);
        // 「😀」是一对代理；第二半放不下时整个字符都不写。
        fill_wide(&mut buffer, "WSL 😀");
        assert_eq!(buffer, [87, 83, 76, 32, 0, 0]);
        fill_wide(&mut [], "WSL");
    }
}
