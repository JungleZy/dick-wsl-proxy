//! Keep console access next to the power action on every Hyper-V surface.
use super::super::{Action, Desktop, Machine, Phase, editor::Operation, utilities::Task};
use gpui_kit::component::{
    Disableable as _, Sizable as _,
    button::{Button, ButtonVariants as _},
    menu::{DropdownMenu as _, PopupMenuItem},
};
use gpui_kit::{prelude::*, *};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Item {
    Prompt(Action),
    Edit,
    Console,
    Tool(Task),
    Plan,
    Logs,
    Manage(Operation),
}

impl Item {
    fn label(self) -> &'static str {
        match self {
            Self::Prompt(action) => action.title(),
            Self::Edit => "编辑",
            Self::Console => "打开控制台",
            Self::Tool(Task::Upload | Task::Download) => "文件传输",
            Self::Tool(Task::Diagnose) => "网络诊断",
            Self::Tool(Task::Repair) => "一键修复",
            Self::Tool(Task::Ubuntu) => "优化 Ubuntu",
            Self::Plan => "自动任务与定时备份",
            Self::Logs => "运行日志",
            Self::Manage(operation) => operation.title(),
        }
    }
}

impl Machine {
    fn can_open_console(&self) -> bool {
        (self.running() || self.local())
            && self.target.is_some()
            && self.sample.as_ref().is_some_and(|s| s.run.is_some())
            && self.pending.is_none()
            && !self.saving
            && !self.opening_console
    }

    fn more_groups(&self) -> &'static [&'static [Item]] {
        use Item::*;
        const PLANS: &[Item] = &[Plan, Logs];
        const RESTORE: &[Item] = &[Manage(Operation::Restore)];
        const IDLE: &[&[Item]] = &[
            &[Prompt(Action::Local)],
            &[Edit],
            &[Prompt(Action::Preflight), Tool(Task::Diagnose)],
            PLANS,
            &[
                Manage(Operation::Clone),
                Manage(Operation::Backup),
                Manage(Operation::Restore),
            ],
            &[Prompt(Action::Delete)],
        ];
        if self.deleting() {
            return &[&[Logs]];
        }
        match self.phase() {
            Some(Phase::Idle)
                if self
                    .sample
                    .as_ref()
                    .is_some_and(|s| s.configured && s.proxy_ready) =>
            {
                IDLE
            }
            // Without a proxy the main button already starts the VM locally.
            Some(Phase::Idle) => &IDLE[1..],
            // Restoring a backup always creates a separate VM.
            Some(Phase::Active) => &[
                &[Tool(Task::Upload), Edit],
                &[Tool(Task::Ubuntu)],
                &[
                    Prompt(Action::Probe),
                    Tool(Task::Diagnose),
                    Tool(Task::Repair),
                ],
                PLANS,
                RESTORE,
            ],
            Some(Phase::Local) => &[
                &[Tool(Task::Upload), Console, Edit],
                &[Tool(Task::Diagnose)],
                PLANS,
                RESTORE,
            ],
            Some(Phase::Recover | Phase::Unconfirmed) => &[&[Tool(Task::Diagnose)], &[Logs]],
            _ => &[&[Logs]],
        }
    }
}

#[derive(Clone, PartialEq)]
struct ActionTarget {
    target: Option<super::super::Target>,
    run: Option<String>,
    phase: Option<Phase>,
}

impl ActionTarget {
    fn capture(vm: &Machine) -> Self {
        Self {
            target: vm.target.clone(),
            run: vm.sample.as_ref().and_then(|s| s.run.clone()),
            phase: vm.phase(),
        }
    }

    fn matches(&self, vm: &Machine) -> bool {
        self.target == vm.target
            && self.phase == vm.phase()
            && self.run.as_ref() == vm.sample.as_ref().and_then(|s| s.run.as_ref())
    }

    fn accepts(&self, vm: &Machine, item: Item) -> bool {
        self.matches(vm) && vm.more_groups().iter().any(|group| group.contains(&item))
    }

    fn can_enter(&self, vm: &Machine) -> bool {
        self.matches(vm) && vm.running() && vm.can_open_console()
    }
}

impl Desktop {
    fn vm_item_enabled(&self, item: Item) -> bool {
        let vm = &self.vm;
        if self.exiting || self.confirmation.is_some() || vm.target.is_none() {
            return false;
        }
        if item == Item::Logs {
            return true;
        }
        if vm.editing() || vm.pending.is_some() || vm.unavailable {
            return false;
        }
        match item {
            Item::Prompt(Action::Delete) => vm.can_delete(),
            Item::Prompt(action) => {
                vm.phase().is_some_and(|p| action.allowed(p))
                    && (!matches!(action, Action::Probe | Action::Preflight)
                        || vm.probe_count.is_none())
            }
            Item::Console => vm.can_open_console(),
            Item::Tool(task) => self.can_use_tool(task),
            Item::Manage(action) => action == Operation::Restore || vm.spec.is_some(),
            Item::Plan | Item::Edit | Item::Logs => true,
        }
    }

    fn run_vm_item(&mut self, item: Item, w: &mut Window, cx: &mut Context<Self>) {
        match item {
            Item::Prompt(action) => self.vm_prompt(action, None, w, cx),
            Item::Edit => self.edit_vm(w, cx),
            Item::Console => {
                if let Err(message) = self.vm.launch_console() {
                    self.vm_notice(message, true);
                }
                cx.notify();
            }
            Item::Tool(task) => self.open_vm_tool(task, w, cx),
            Item::Plan => self.edit_plan(w, cx),
            Item::Logs => self.show_hyperv_logs(true, w, cx),
            Item::Manage(operation) => self.manage_vm(operation, w, cx),
        }
    }

    fn vm_more_button(&self, cx: &Context<Self>) -> AnyElement {
        let vm = &self.vm;
        let scope = ActionTarget::capture(vm);
        let groups = vm.more_groups();
        let enabled: Vec<_> = groups
            .iter()
            .flat_map(|group| group.iter().copied())
            .filter(|&item| self.vm_item_enabled(item))
            .collect();
        // GPUI caches an open menu. A new session or changed permissions must
        // invalidate both its presentation and any queued click on a prior row.
        let id = SharedString::from(format!(
            "vm-more:{}:{:?}:{:?}:{enabled:?}",
            scope.target.as_ref().map_or("", |t| t.vm_id.as_str()),
            scope.run,
            scope.phase
        ));
        let button = Button::new(id)
            .small()
            .outline()
            .label("更多")
            .dropdown_caret(true)
            .accessibility_label("更多 Hyper-V 操作");
        if enabled.is_empty() {
            return button.disabled(true).into_any_element();
        }
        let desktop = cx.weak_entity();
        button
            .dropdown_menu_with_anchor(Anchor::TopRight, move |menu, _, _| {
                let mut menu = menu
                    .accessibility_label("更多 Hyper-V 操作")
                    .min_w(px(176.))
                    .max_h(px(420.))
                    .scrollable(true);
                for (i, group) in groups.iter().enumerate() {
                    if i > 0 {
                        menu = menu.separator();
                    }
                    for &item in *group {
                        let desktop = desktop.clone();
                        let scope = scope.clone();
                        let choice = PopupMenuItem::new(item.label())
                            .disabled(!enabled.contains(&item))
                            .when(item == Item::Prompt(Action::Delete), |row| row.danger())
                            .on_click(move |_, w, cx| {
                                let _ = desktop.update(cx, |this, cx| {
                                    if this.page == super::super::Page::Environment
                                        && this.vm.selected
                                        && scope.accepts(&this.vm, item)
                                        && this.vm_item_enabled(item)
                                    {
                                        this.run_vm_item(item, w, cx);
                                    }
                                });
                            });
                        menu = menu.item(choice);
                    }
                }
                menu
            })
            .into_any_element()
    }

    pub(super) fn vm_power_actions(
        &self,
        index: usize,
        id: &'static str,
        full: bool,
        cx: &Context<Self>,
    ) -> Div {
        let vm = &self.vm.items[index];
        div()
            .flex()
            .flex_shrink_0()
            .items_center()
            .gap_1()
            .when(vm.running(), |row| {
                let scope = ActionTarget::capture(vm);
                row.child(
                    Button::new(SharedString::from(format!("{id}-enter-{index}")))
                        .small()
                        .primary()
                        .label("进入")
                        .tooltip("打开控制台")
                        .accessibility_label(format!("进入 Hyper-V {}，打开控制台", vm.name))
                        .disabled(
                            !vm.can_open_console()
                                || self.vm.editing()
                                || self.environment_editor.is_some()
                                || self.exiting
                                || self.confirmation.is_some(),
                        )
                        .on_click(cx.listener(move |this, _, w, cx| {
                            cx.stop_propagation();
                            // A refresh may have replaced this row or started a new session.
                            if !this.exiting
                                && this
                                    .vm
                                    .items
                                    .get(index)
                                    .is_some_and(|vm| scope.can_enter(vm))
                                && this.focus_vm(index, cx)
                            {
                                this.run_vm_item(Item::Console, w, cx);
                            }
                        })),
                )
            })
            .child(self.vm_action(index, id, full, cx))
    }

    pub(super) fn vm_detail_actions(&self, cx: &Context<Self>) -> Div {
        let vm = &self.vm;
        let mut row = div().flex().flex_shrink_0().items_center().gap_2();
        if vm.phase() == Some(Phase::DeletePending) && !vm.deleting() {
            return row
                .child(
                    Button::new("hyperv-continue-delete")
                        .small()
                        .danger()
                        .label("继续删除")
                        .disabled(!self.vm_item_enabled(Item::Prompt(Action::Delete)))
                        .on_click(cx.listener(|this, _, w, cx| {
                            this.vm_prompt(Action::Delete, None, w, cx)
                        })),
                )
                .child(self.vm_more_button(cx));
        }
        if vm.running() || vm.local() {
            let terminal = Button::new("hyperv-terminal")
                .small()
                .label("打开终端")
                .disabled(!vm.local() && !vm.live().is_some_and(|v| v["login"] == true))
                .tooltip("使用 Windows OpenSSH 和这台虚拟机的专用密钥登录。")
                .on_click(cx.listener(|this, _, _, cx| this.vm_terminal(cx)));
            row = row.child(if vm.running() {
                terminal.outline()
            } else {
                terminal.primary()
            });
        }
        row.child(self.vm_power_actions(vm.index, "hyperv-main", true, cx))
            .child(self.vm_more_button(cx))
    }
}

#[cfg(test)]
mod tests {
    use super::{Action, ActionTarget, Item, Machine, Operation, Phase, Task};
    use wsl_proxyctl::hyperv_desktop::{Observation, Target};

    fn machine(phase: Phase) -> Machine {
        let mut vm = Machine::new(None, false);
        vm.target = Some(Target {
            root: "test".into(),
            vm_id: "test".into(),
        });
        vm.sample = Some(Observation {
            phase,
            run: Some("aaaaaaaaaaaa".into()),
            offline_confirmed: phase == Phase::Idle,
            configured: true,
            proxy_ready: true,
            proxy: String::new(),
            live: serde_json::Value::Null,
        });
        vm
    }

    fn contains(vm: &Machine, item: Item) -> bool {
        vm.more_groups().iter().any(|g| g.contains(&item))
    }

    #[test]
    fn idle_edit_is_in_more_with_or_without_proxy_and_login() {
        let mut vm = machine(Phase::Idle);
        assert!(contains(&vm, Item::Prompt(Action::Local)));
        assert!(contains(&vm, Item::Edit));
        assert!(!contains(&vm, Item::Console));
        assert!(contains(&vm, Item::Manage(Operation::Backup)));
        assert_eq!(Item::Edit.label(), "编辑");
        assert!(
            !vm.more_groups()
                .iter()
                .flat_map(|g| g.iter())
                .any(|v| v.label() == "调整配置")
        );
        assert_eq!(
            vm.more_groups().last().unwrap(),
            &&[Item::Prompt(Action::Delete)][..]
        );
        vm.sample.as_mut().unwrap().proxy_ready = false;
        assert!(contains(&vm, Item::Edit));
        assert!(!contains(&vm, Item::Prompt(Action::Local)));
        assert!(vm.local_start());
        vm.sample.as_mut().unwrap().configured = false;
        assert!(contains(&vm, Item::Edit));
        assert!(!vm.can_open_console());
        assert_eq!(vm.main_action(), Some(Action::Start));
    }

    #[test]
    fn active_has_direct_console_access_and_local_keeps_it_in_more() {
        for phase in [Phase::Active, Phase::Local] {
            let vm = machine(phase);
            assert!(vm.can_open_console());
            assert_eq!(
                ActionTarget::capture(&vm).can_enter(&vm),
                phase == Phase::Active
            );
            assert_eq!(contains(&vm, Item::Console), phase == Phase::Local);
            assert_eq!(vm.main_action(), Some(Action::Stop));
            for item in [
                Item::Tool(Task::Upload),
                Item::Edit,
                Item::Plan,
                Item::Logs,
                Item::Tool(Task::Diagnose),
                Item::Manage(Operation::Restore),
            ] {
                assert!(contains(&vm, item));
            }
            assert_eq!(
                contains(&vm, Item::Tool(Task::Ubuntu)),
                phase == Phase::Active
            );
            assert_eq!(
                contains(&vm, Item::Tool(Task::Repair)),
                phase == Phase::Active
            );
            assert_eq!(
                contains(&vm, Item::Prompt(Action::Probe)),
                phase == Phase::Active
            );
            assert!(!contains(&vm, Item::Manage(Operation::Backup)));
            assert!(!contains(&vm, Item::Prompt(Action::Delete)));
        }
    }

    #[test]
    fn recovery_and_pending_cleanup_have_no_competing_start_or_delete_menu() {
        for phase in [
            Phase::Recover,
            Phase::Unconfirmed,
            Phase::DeletePending,
            Phase::Starting,
            Phase::Stopping,
            Phase::Verifying,
        ] {
            let vm = machine(phase);
            assert!(!vm.can_open_console());
            assert!(!contains(&vm, Item::Console));
            assert!(contains(&vm, Item::Logs));
            assert!(!contains(&vm, Item::Prompt(Action::Delete)));
            assert!(!contains(&vm, Item::Prompt(Action::Local)));
            assert!(!contains(&vm, Item::Manage(Operation::Clone)));
        }
        assert_eq!(machine(Phase::Recover).main_action(), Some(Action::Recover));
        assert!(machine(Phase::DeletePending).can_delete());
    }

    #[test]
    fn enter_rejects_stale_rows_busy_machines_and_repeated_clicks() {
        let mut vm = machine(Phase::Active);
        let button = ActionTarget::capture(&vm);
        assert!(button.can_enter(&vm));
        vm.opening_console = true;
        assert!(!button.can_enter(&vm));
        vm.opening_console = false;
        vm.pending = Some(Action::Probe);
        assert!(!button.can_enter(&vm));
        vm.pending = None;
        vm.target.as_mut().unwrap().vm_id = "other".into();
        assert!(!button.can_enter(&vm));
        let mut vm = machine(Phase::Active);
        vm.sample.as_mut().unwrap().run = Some("bbbbbbbbbbbb".into());
        assert!(!button.can_enter(&vm));
        vm.sample.as_mut().unwrap().run = None;
        assert!(!ActionTarget::capture(&vm).can_enter(&vm));
        assert!(!button.can_enter(&machine(Phase::Stopping)));
    }

    #[test]
    fn menu_click_cannot_follow_a_new_machine_session_or_phase() {
        let mut vm = machine(Phase::Idle);
        let menu = ActionTarget::capture(&vm);
        let delete = Item::Prompt(Action::Delete);
        assert!(menu.accepts(&vm, delete));
        vm.target.as_mut().unwrap().vm_id = "other".into();
        assert!(!menu.accepts(&vm, delete));
        let mut vm = machine(Phase::Idle);
        vm.sample.as_mut().unwrap().run = Some("bbbbbbbbbbbb".into());
        assert!(!menu.accepts(&vm, delete));
        assert!(!menu.accepts(&machine(Phase::Active), Item::Logs));
        assert!(!menu.accepts(&vm, Item::Tool(Task::Repair)));
    }
}
