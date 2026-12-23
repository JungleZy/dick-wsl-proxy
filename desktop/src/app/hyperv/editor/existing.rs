//! One editor with separate profile and hardware writes. A profile-only change
//! never starts the elevated hardware worker.
use super::{
    Desktop, Editor, Event, InputState, MUTED, MemoryFields, Phase, Target, explanation, field,
    management, rgb, write_settings,
};
use crate::app::views::MessageDialog;
use gpui_kit::component::WindowExt as _;
use gpui_kit::{prelude::*, *};
use serde_json::{Value, json};
use wsl_proxyctl::hyperv_desktop::{catalog::Spec, run_id};

const STALE: &str = "虚拟机或配置已变化，请取消后重新编辑。";

pub(super) struct Existing {
    target: Target,
    run: Option<String>,
    saved: Option<Value>,
    hardware: Option<Hardware>,
}

struct Hardware {
    before: Spec,
    cpus: Entity<InputState>,
    disk: Entity<InputState>,
    retry: bool,
}

#[derive(Clone, PartialEq)]
struct Changes {
    target: Target,
    run: Option<String>,
    account: Option<Value>,
    resize: Option<(Spec, Spec)>,
    gpu_p: Option<bool>,
}

impl Editor {
    pub(super) fn account_data(&self, cx: &App) -> Result<Value, &'static str> {
        let txt = |e: &Entity<InputState>| e.read(cx).value().to_string();
        let proxy = self.proxy.value(cx)?;
        Ok(
            json!({"revision": self.revision,"username": txt(&self.username).trim(),
            "password": txt(&self.password),"residential": proxy}),
        )
    }
}

impl Existing {
    pub(super) fn new(
        target: Target,
        run: Option<String>,
        spec: Option<Spec>,
        saved: Option<Value>,
        w: &mut Window,
        cx: &mut Context<Desktop>,
    ) -> Self {
        let mut number = |value: String| {
            cx.new(|cx| {
                let mut input = InputState::new(w, cx);
                input.set_value(value, w, cx);
                input
            })
        };
        let hardware = spec.map(|before| Hardware {
            cpus: number(before.cpus.to_string()),
            disk: number(before.disk_gb.to_string()),
            retry: [
                "grow.pending.json",
                "hardware.applied.json",
                "hardware.pending.json",
            ]
            .iter()
            .any(|name| target.root.join(name).is_file()),
            before,
        });
        Self {
            target,
            run,
            saved,
            hardware,
        }
    }

    pub(super) fn hardware_fields(
        &self,
        memory: &MemoryFields,
        disabled: bool,
        cx: &Context<Desktop>,
    ) -> Option<Div> {
        let h = self.hardware.as_ref()?;
        let ro = disabled || self.run.is_none();
        Some(
            div()
                .flex()
                .flex_col()
                .gap_1()
                .min_w_0()
                .child(
                    div()
                        .flex()
                        .gap_3()
                        .child(field("处理器（1–16 核）", &h.cpus, false, ro))
                        .child(field("启动内存（4–32 GiB）", &memory.startup, false, ro))
                        .child(field("磁盘上限（32–512 GB）", &h.disk, false, ro)),
                )
                .child(memory.controls(ro, cx))
                .child(memory.gpu_control(ro, cx))
                .when(!disabled, |panel| {
                    panel.child(div().text_sm().text_color(rgb(MUTED)).child(if h.retry {
                        "上次硬件操作未完成。核对原申请规格后保存可重试。"
                    } else if ro {
                        "暂时无法确认会话，硬件配置仅供查看。"
                    } else {
                        "磁盘只能扩大，扩容前请先备份。"
                    }))
                }),
        )
    }

    fn changes(
        &self,
        data: Value,
        memory: &MemoryFields,
        cx: &App,
    ) -> Result<Changes, &'static str> {
        let account = changed_account(self.saved.as_ref(), data);
        let gpu_p = (memory.gpu_p != memory.previous_gpu).then_some(memory.gpu_p);
        let resize = if let Some(h) = &self.hardware {
            let after = Spec {
                name: h.before.name.clone(),
                cpus: h.cpus.read(cx).value().trim().parse().unwrap_or(0),
                memory_gb: memory.startup_gb(cx),
                dynamic_memory: memory.limits(cx),
                disk_gb: h.disk.read(cx).value().trim().parse().unwrap_or(0),
            };
            resize_plan(
                &h.before,
                after,
                self.run.as_deref(),
                gpu_p.is_some() || (h.retry && account.is_none()),
            )?
        } else {
            None
        };
        Ok(Changes {
            target: self.target.clone(),
            run: self.run.clone(),
            account,
            gpu_p,
            resize,
        })
    }
}

fn changed_account(saved: Option<&Value>, data: Value) -> Option<Value> {
    (saved != Some(&data)).then_some(data)
}

fn resize_plan(
    before: &Spec,
    after: Spec,
    run: Option<&str>,
    retry: bool,
) -> Result<Option<(Spec, Spec)>, &'static str> {
    if after == *before && !retry {
        return Ok(None);
    }
    if !run.is_some_and(run_id) || before.name != after.name {
        return Err(STALE);
    }
    after.validate().map_err(|e| explanation(&e))?;
    if after.disk_gb < before.disk_gb {
        return Err(explanation("vm_disk_shrink"));
    }
    Ok(Some((before.clone(), after)))
}

impl Changes {
    fn confirmation(&self) -> Option<String> {
        let (before, after) = self.resize.as_ref()?;
        let mut text = Vec::new();
        if self.account.is_some() {
            text.push("先保存登录账号和住宅代理，再申请管理员权限修改硬件。即使取消授权，已保存的账号和代理也会保留。".to_owned());
        }
        if let Some(enabled) = self.gpu_p {
            text.push(if enabled {
                "下次启动将使用本机 WSL 内核和显卡驱动，首次准备期间网卡断开。原生内核保留，可在关机后取消勾选回退。"
            } else {
                "下次启动使用 Ubuntu 原生内核，不再分配 GPU。"
            }.into());
        }
        if after.disk_gb > before.disk_gb {
            text.push(format!("磁盘将从 {} GB 扩至 {} GB，无法缩小。请先备份。扩容时会断网启动客机，扩展根分区后自动关机。客机需支持 sudo、growpart 和 ext4。", before.disk_gb, after.disk_gb));
        } else if before == after && self.gpu_p.is_none() {
            text.push("将按当前规格继续上次未完成的硬件操作。若需扩展根分区，客机会断网启动，完成后自动关机。".into());
        }
        (!text.is_empty()).then(|| text.join("\n"))
    }

    fn execute(self, tx: &std::sync::mpsc::Sender<Event>) -> Event {
        let gpu_p = self.gpu_p;
        self.apply(write_settings, |target, run, before, after| {
            let _ = tx.send(Event::Progress("正在核对硬件配置，请留意管理员授权窗口…"));
            management::resize(target, run, before, after, gpu_p, tx)
        })
    }

    fn apply(
        self,
        configure: impl FnOnce(&Target, Option<&str>, &Value) -> Result<(), &'static str>,
        resize: impl FnOnce(Target, String, Spec, Spec) -> Result<Event, &'static str>,
    ) -> Event {
        if self.resize.is_some() && !self.run.as_deref().is_some_and(run_id) {
            return Event::Maintenance(Err(STALE));
        }
        if let Some(data) = &self.account
            && let Err(e) = configure(&self.target, self.run.as_deref(), data)
        {
            return Event::Saved(Err(e));
        }
        let Some((before, after)) = self.resize else {
            return Event::Saved(Ok(()));
        };
        match resize(self.target, self.run.unwrap_or_default(), before, after) {
            Ok(_) if self.account.is_some() => {
                Event::Maintenance(Ok("硬件配置已更新，账号与代理已保存。".into()))
            }
            Ok(event) => event,
            Err(error) if self.account.is_some() => Event::PartialEdit(error),
            Err(error) => Event::Maintenance(Err(error)),
        }
    }
}

impl Desktop {
    fn edit_changes(&self, data: Value, cx: &App) -> Result<Changes, &'static str> {
        let f = self.vm.editor.as_ref().ok_or(STALE)?;
        let edit = f.existing.as_ref().ok_or(STALE)?;
        if self.exiting
            || f.readonly
            || self.vm.saving
            || self.vm.pending.is_some()
            || self.vm.phase() != Some(Phase::Idle)
            || self.vm.target.as_ref() != Some(&edit.target)
            || self.vm.sample.as_ref().and_then(|s| s.run.as_ref()) != edit.run.as_ref()
            || self.vm.spec.as_ref() != edit.hardware.as_ref().map(|h| &h.before)
        {
            return Err(STALE);
        }
        edit.changes(data, &f.memory, cx)
    }

    pub(super) fn submit_existing(&mut self, data: Value, w: &mut Window, cx: &mut Context<Self>) {
        let changes = match self.edit_changes(data, cx) {
            Ok(changes) => changes,
            Err(e) => {
                self.vm_notice(e, true);
                cx.notify();
                return;
            }
        };
        if changes.account.is_none() && changes.resize.is_none() {
            self.vm.editor = None;
            self.vm.message = None;
            cx.notify();
            return;
        }
        if let Some(text) = changes.confirmation() {
            let view = cx.entity().clone();
            let dialog = MessageDialog::confirm(
                "vm-confirm-edit",
                format!("确认修改 {}", self.vm.name),
                "确认保存",
                move |_, cx| {
                    view.update(cx, |this, cx| {
                        let current = this
                            .vm
                            .editor
                            .as_ref()
                            .ok_or(STALE)
                            .and_then(|f| f.account_data(cx))
                            .and_then(|data| this.edit_changes(data, cx));
                        if current.as_ref() == Ok(&changes) {
                            this.apply_edit(changes.clone(), cx);
                        } else {
                            this.vm_notice(STALE, true);
                            cx.notify();
                        }
                    });
                },
            );
            w.open_dialog(cx, move |d, _, cx| {
                dialog.render(d, div().text_sm().child(text.clone()), cx)
            });
        } else {
            self.apply_edit(changes, cx);
        }
    }

    fn apply_edit(&mut self, changes: Changes, cx: &mut Context<Self>) {
        let tx = self.vm.tx.clone();
        if std::thread::Builder::new()
            .name("hyperv-edit".into())
            .spawn(move || {
                let _ = tx.send(changes.execute(&tx));
            })
            .is_err()
        {
            self.vm_notice("无法启动保存任务。", true);
        } else {
            self.vm.saving = true;
            self.vm.message = None;
        }
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::{Changes, Event, Spec, Target, changed_account, resize_plan};
    use serde_json::json;

    fn spec() -> Spec {
        Spec {
            name: "Test-Guest".into(),
            cpus: 2,
            memory_gb: 4,
            dynamic_memory: None,
            disk_gb: 48,
        }
    }

    fn edit() -> Changes {
        Changes {
            target: Target {
                vm_id: "test".into(),
                root: "test".into(),
            },
            run: Some("012345abcdef".into()),
            account: Some(json!({"revision":1})),
            gpu_p: None,
            resize: Some((spec(), Spec { cpus: 4, ..spec() })),
        }
    }

    #[test]
    fn unchanged_fields_skip_writes_but_initial_profile_and_grow_retry_are_available() {
        let old = json!({"revision":1, "residential":{"port":1080}});
        assert!(changed_account(Some(&old), old.clone()).is_none());
        assert!(changed_account(None, old.clone()).is_some());
        assert!(
            changed_account(
                Some(&old),
                json!({"revision":1, "residential":{"port":1081}})
            )
            .is_some()
        );
        assert_eq!(resize_plan(&spec(), spec(), None, false), Ok(None));
        assert!(
            resize_plan(&spec(), spec(), Some("012345abcdef"), true)
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn single_section_edits_call_only_the_relevant_controller_command() {
        let mut change = edit();
        change.resize = None;
        assert!(change.confirmation().is_none());
        let event = change.apply(
            |t, run, _| {
                assert_eq!(t.vm_id, "test");
                assert_eq!(run, Some("012345abcdef"));
                Ok(())
            },
            |_, _, _, _| panic!("profile edit requested hardware access"),
        );
        assert!(matches!(event, Event::Saved(Ok(()))));
        let mut change = edit();
        change.account = None;
        assert!(change.confirmation().is_none());
        let event = change.apply(
            |_, _, _| panic!("hardware edit rewrote credentials"),
            |t, run, before, after| {
                assert_eq!(t.vm_id, "test");
                assert_eq!(run, "012345abcdef");
                assert_eq!((before.cpus, after.cpus), (2, 4));
                Ok(Event::Maintenance(Ok("done".into())))
            },
        );
        assert!(matches!(event, Event::Maintenance(Ok(_))));
    }

    #[test]
    fn joint_edit_stops_on_profile_failure_and_reports_partial_hardware_failure() {
        assert!(edit().confirmation().is_some());
        let event = edit().apply(
            |_, _, _| Err("stale"),
            |_, _, _, _| panic!("profile was rejected"),
        );
        assert!(matches!(event, Event::Saved(Err("stale"))));
        let saved = std::cell::Cell::new(false);
        let event = edit().apply(
            |_, _, _| {
                saved.set(true);
                Ok(())
            },
            |_, _, _, _| {
                assert!(saved.get());
                Err("cancelled")
            },
        );
        assert!(matches!(event, Event::PartialEdit("cancelled")));
        let event = edit().apply(
            |_, _, _| Ok(()),
            |_, _, _, _| Ok(Event::Maintenance(Ok("done".into()))),
        );
        assert!(matches!(event, Event::Maintenance(Ok(_))));
    }

    #[test]
    fn gpu_only_edits_confirm_the_kernel_change_and_need_an_idle_run() {
        let mut change = edit();
        change.account = None;
        assert!(resize_plan(&spec(), spec(), None, true).is_err());
        change.resize = resize_plan(&spec(), spec(), change.run.as_deref(), true).unwrap();
        for (enabled, expected) in [(true, "WSL 内核"), (false, "Ubuntu 原生内核")] {
            change.gpu_p = Some(enabled);
            let message = change.confirmation().unwrap();
            assert!(message.contains(expected));
            assert!(!message.contains("上次未完成"));
        }
    }

    #[test]
    fn dynamic_memory_only_changes_are_hardware_edits() {
        use wsl_proxyctl::hyperv_desktop::catalog::DynamicMemory;
        let run = Some("012345abcdef");
        let mut dynamic = spec();
        dynamic.dynamic_memory = Some(DynamicMemory {
            min_gb: 2,
            max_gb: 8,
        });
        assert!(resize_plan(&spec(), dynamic.clone(), None, false).is_err());
        assert!(
            resize_plan(&spec(), dynamic.clone(), run, false)
                .unwrap()
                .is_some()
        );
        assert!(resize_plan(&dynamic, spec(), run, false).unwrap().is_some());
        assert!(
            resize_plan(&dynamic, dynamic.clone(), run, false)
                .unwrap()
                .is_none()
        );
        let mut changed = dynamic.clone();
        changed.dynamic_memory.as_mut().unwrap().max_gb = 12;
        assert!(
            resize_plan(&dynamic, changed.clone(), run, false)
                .unwrap()
                .is_some()
        );
        changed.dynamic_memory.as_mut().unwrap().min_gb = 5;
        assert_eq!(
            resize_plan(&dynamic, changed, run, false).unwrap_err(),
            super::explanation("vm_dynamic_memory_invalid")
        );
    }

    #[test]
    fn validate_resources_and_confirm_disk_expansion_before_any_write() {
        let run = Some("012345abcdef");
        for after in [
            Spec { cpus: 0, ..spec() },
            Spec {
                memory_gb: 33,
                ..spec()
            },
            Spec {
                disk_gb: 32,
                ..spec()
            },
            Spec {
                name: "Other".into(),
                ..spec()
            },
        ] {
            assert!(resize_plan(&spec(), after, run, false).is_err());
        }
        let larger = Spec {
            disk_gb: 64,
            ..spec()
        };
        assert!(resize_plan(&spec(), larger.clone(), None, false).is_err());
        let mut change = edit();
        change.account = None;
        change.resize = resize_plan(&spec(), larger, run, false).unwrap();
        let prompt = change.confirmation().unwrap();
        assert!(prompt.contains("48 GB") && prompt.contains("64 GB"));
    }
}
