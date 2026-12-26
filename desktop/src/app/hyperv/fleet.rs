//! Stable row identities: polling, commands, notices and drafts belong to a
//! particular VM. Changing the selected row never retargets an in-flight action.
use super::{Desktop, Event, Machine, Page, Phase};
use gpui_kit::{Context, Window};
use std::ops::{Deref, DerefMut};
use std::time::{Duration, Instant};
use std::{os::windows::ffi::OsStrExt, path::Path};
use windows_sys::Win32::{
    Foundation::{INVALID_HANDLE_VALUE, WAIT_TIMEOUT},
    Storage::FileSystem::{
        FILE_NOTIFY_CHANGE_FILE_NAME, FindCloseChangeNotification, FindFirstChangeNotificationW,
    },
    System::Threading::WaitForSingleObject,
};
use wsl_proxyctl::hyperv_desktop::{catalog, resources};

pub(super) type Creation = Result<(Option<catalog::Entry>, bool), &'static str>;

// Session and profile updates use atomic renames. Watching names in just this
// directory ignores writes to the VHDX and activity under the VM's subfolders.
pub(super) struct DirectoryWatch(isize);

impl DirectoryWatch {
    fn open(root: &Path) -> Option<Self> {
        let path: Vec<_> = root.as_os_str().encode_wide().chain([0]).collect();
        // SAFETY: path is terminated and remains alive until the call returns.
        let raw =
            unsafe { FindFirstChangeNotificationW(path.as_ptr(), 0, FILE_NOTIFY_CHANGE_FILE_NAME) };
        (raw != INVALID_HANDLE_VALUE).then(|| Self(raw as isize))
    }

    fn changed(&self) -> bool {
        // SAFETY: the watch owns the handle and never waits on the UI thread.
        unsafe { WaitForSingleObject(self.0 as _, 0) != WAIT_TIMEOUT }
    }
}

impl Drop for DirectoryWatch {
    fn drop(&mut self) {
        // SAFETY: this is the sole owner of a FindFirstChangeNotification handle.
        unsafe {
            FindCloseChangeNotification(self.0 as _);
        }
    }
}

#[derive(Default)]
struct Monitor {
    host: resources::Host,
    host_at: Option<Instant>,
    sampling: bool,
    volume: Option<(String, (u64, u64))>,
    last_scan: Option<Instant>,
    scanning: bool,
    page: Option<Page>,
    generation: u64,
}

impl Monitor {
    fn scan_due(&mut self, page: Option<Page>, now: Instant) -> bool {
        let entered = page.is_some() && self.page != page;
        self.page = page;
        let interval = if entered {
            2
        } else if page.is_some() {
            8
        } else {
            30
        };
        !self.scanning
            && self
                .last_scan
                .is_none_or(|at| now.duration_since(at) >= Duration::from_secs(interval))
    }
}

impl Machine {
    fn sample_due(&self, now: Instant, visible: bool, focused: bool) -> bool {
        if self.target.is_none() || self.reading || self.deleting() {
            return false;
        }
        let interval = if self.pending.is_some()
            || self.after.is_some()
            || matches!(self.phase(), Some(Phase::Starting | Phase::Stopping))
        {
            Duration::from_millis(600)
        } else if self.in_use() {
            // Keep live traffic, owner loss and recovery visible even in the tray.
            Duration::from_secs(2)
        } else if let (Some(watch), Some(last)) = (&self.watch, self.last) {
            let age = now.duration_since(last);
            return age >= Duration::from_secs(60)
                || (age >= Duration::from_secs(1) && watch.changed());
        } else if focused {
            Duration::from_secs(4)
        } else if visible {
            Duration::from_secs(8)
        } else {
            Duration::from_secs(12)
        };
        self.last
            .is_none_or(|at| now.duration_since(at) >= interval)
    }
}

pub(crate) struct Fleet {
    pub(super) lines: super::residences::Panel,
    pub(super) ops: super::operations::Operations,
    pub(super) batch: Option<super::batch::Panel>,
    pub(super) items: Vec<Machine>,
    pub(super) index: usize,
    pub(crate) selected: bool,
    monitor: Monitor,
}
impl Deref for Fleet {
    type Target = Machine;
    fn deref(&self) -> &Machine {
        &self.items[self.index]
    }
}
impl DerefMut for Fleet {
    fn deref_mut(&mut self) -> &mut Machine {
        &mut self.items[self.index]
    }
}

impl Fleet {
    pub(super) fn rescan(&mut self) {
        self.monitor.generation += 1;
        self.monitor.last_scan = None;
    }
    pub(crate) fn load() -> Self {
        Self {
            lines: Default::default(),
            ops: Default::default(),
            batch: None,
            items: vec![Machine::new(None, false)],
            index: 0,
            selected: false,
            monitor: Monitor::default(),
        }
    }
    fn insert(&mut self, entry: catalog::Entry) -> usize {
        if let Some(i) = self
            .items
            .iter()
            .position(|m| m.target.as_ref() == Some(&entry.target))
        {
            return i;
        }
        if self.items[0].target.is_none() {
            self.items[0] = Machine::new(Some(entry), false);
            return 0;
        }
        self.items.push(Machine::new(Some(entry), false));
        self.items.len() - 1
    }

    // Only a complete catalog can retire idle rows. Keep controllers, drafts
    // and recovery records attached to the original target and channel.
    fn reconcile(&mut self, result: Result<Vec<catalog::Entry>, String>) -> bool {
        let Ok(entries) = result else {
            if self.target.is_none() && !self.unavailable {
                self.unavailable = true;
                return true;
            }
            return false;
        };
        let mut changed = false;
        for i in (0..self.items.len()).rev() {
            let m = &self.items[i];
            if let Some(target) = &m.target
                && !entries.iter().any(|entry| &entry.target == target)
                && !m.in_use()
                && m.editor.is_none()
                && m.after.is_none()
            {
                self.remove(i);
                changed = true;
            }
        }
        if self.target.is_none() && self.unavailable {
            self.unavailable = false;
            self.selected = false;
            changed = true;
        }
        for entry in entries {
            if let Some(m) = self
                .items
                .iter_mut()
                .find(|m| m.target.as_ref() == Some(&entry.target))
            {
                if m.spec.as_ref() != Some(&entry.spec) {
                    m.name = entry.spec.name.clone();
                    m.spec = Some(entry.spec);
                    m.last = None;
                    changed = true;
                }
            } else {
                self.insert(entry);
                changed = true;
            }
        }
        changed
    }
    pub(crate) fn rows(&self) -> impl Iterator<Item = &Machine> {
        self.items.iter().filter(|m| m.visible())
    }
    fn remove(&mut self, index: usize) {
        self.items.remove(index);
        if self.items.is_empty() {
            // The first new-machine form still needs a channel and a draft owner.
            self.items.push(Machine::new(None, false));
            self.selected = false;
        }
        if self.index > index {
            self.index -= 1;
        } else if self.index == index {
            self.index = index.min(self.items.len() - 1);
        }
    }
    pub(crate) fn count(&self) -> usize {
        self.rows().count()
    }
    pub(crate) fn in_use(&self) -> bool {
        self.monitor.last_scan.is_none()
            || self.ops.working()
            || self.items.iter().any(Machine::in_use)
            || self.batch.as_ref().is_some_and(|b| b.busy())
    }
    pub(super) fn host(&self) -> (resources::Host, Option<(u64, u64)>) {
        let disk = self
            .target
            .as_ref()
            .and_then(|t| {
                self.monitor
                    .volume
                    .as_ref()
                    .filter(|(id, _)| id == &t.vm_id)
            })
            .map(|(_, disk)| *disk);
        (self.monitor.host, disk)
    }
    pub(crate) fn any_running(&self) -> bool {
        self.rows().any(Machine::running)
    }
    pub(crate) fn recovering(&self) -> bool {
        self.rows().any(|v| v.phase() == Some(Phase::Recover))
    }
    pub(crate) fn editing(&self) -> bool {
        self.editor.is_some()
            || self.saving
            || self.batch.is_some()
            || self.ops.editing()
            || self.lines.editing()
    }
    fn catalog_locked(&self) -> bool {
        self.editor.is_some()
            || self.saving
            || self.ops.editing()
            || self.batch.as_ref().is_some_and(|p| p.locked())
    }
    pub(crate) fn upgrade_ready(&self) -> bool {
        !self.in_use()
            && !self.lines.busy()
            && !self.ops.editing()
            && self.batch.is_none()
            && self.items.iter().all(|m| {
                !m.unavailable
                    && m.pending.is_none()
                    && m.after.is_none()
                    && !m.saving
                    && m.editor.is_none()
                    && (m.target.is_none() || m.phase() == Some(Phase::Idle))
            })
    }
    // Global indicators must never depend on the row selected for editing.
    pub(crate) fn headline(&self) -> (Option<Phase>, String) {
        let Some(first) = self.rows().max_by_key(|m| match m.phase() {
            Some(Phase::Recover) => 6,
            Some(Phase::Unconfirmed | Phase::DeletePending) => 5,
            None => 4,
            Some(Phase::Starting | Phase::Stopping | Phase::Verifying) => 3,
            Some(Phase::Active) if m.rechecking() => 3,
            Some(Phase::Active) => 2,
            Some(Phase::Local) => 1,
            Some(Phase::Idle) => 0,
        }) else {
            return (Some(Phase::Idle), "暂无虚拟机".to_owned());
        };
        let phase = first.phase();
        let label = if self.count() > 1 && phase != Some(Phase::Idle) {
            let count = self
                .rows()
                .filter(|m| m.phase() == phase && m.rechecking() == first.rechecking())
                .count();
            format!("{count} 台{}", first.label())
        } else {
            first.label().to_owned()
        };
        (phase, label)
    }
    pub(crate) fn summary(&self) -> String {
        let (phase, label) = self.headline();
        if self.count() <= 1 {
            return label;
        }
        let active = self
            .rows()
            .filter(|v| v.running() && !v.rechecking())
            .count();
        let waiting = self.rows().filter(|v| v.rechecking()).count();
        let local = self.rows().filter(|v| v.local()).count();
        let mut summary = format!("{} 台 · {active} 台接管 · {local} 台本地", self.count());
        if waiting != 0 {
            summary.push_str(&format!(" · {waiting} 台断网重试中"));
        }
        if !matches!(phase, Some(Phase::Active | Phase::Idle | Phase::Local)) {
            summary.push_str(" · ");
            summary.push_str(&label);
        }
        summary
    }
    pub(crate) fn traffic(&self) -> Option<serde_json::Value> {
        let mut count = 0;
        let mut sum = [0.0; 4];
        let fields = [
            "tx_bytes",
            "rx_bytes",
            "tx_bytes_per_sec",
            "rx_bytes_per_sec",
        ];
        for s in self.rows().filter_map(Machine::live) {
            count += 1;
            for (i, k) in fields.iter().enumerate() {
                sum[i] += s["traffic"][*k].as_f64().unwrap_or_default()
            }
        }
        if count == 0 {
            return None;
        }
        Some(
            serde_json::json!({"traffic":{"tx_bytes":sum[0] as u64,"rx_bytes":sum[1] as u64,
            "tx_bytes_per_sec":sum[2],"rx_bytes_per_sec":sum[3]}}),
        )
    }
}

impl Desktop {
    fn monitor_vms(&mut self, window: &Window, cx: &mut Context<Self>) {
        let now = Instant::now();
        let page = (window.is_visible()
            && window.is_window_active()
            && matches!(self.page, Page::Overview | Page::Environment))
        .then_some(self.page);
        if page == Some(Page::Environment)
            && self.vm.selected
            && !self.vm.monitor.sampling
            && self
                .vm
                .monitor
                .host_at
                .is_none_or(|at| now.duration_since(at) >= Duration::from_secs(2))
        {
            self.vm.monitor.sampling = true;
            let host = self.vm.monitor.host;
            let target = self.vm.target.clone();
            cx.spawn(async move |view, cx| {
                let (sample, disk) = cx
                    .background_executor()
                    .spawn(async move {
                        (
                            host.sample(),
                            target.and_then(|t| resources::volume(&t.root).map(|v| (t.vm_id, v))),
                        )
                    })
                    .await;
                let _ = view.update(cx, |this, cx| {
                    let m = &mut this.vm.monitor;
                    m.sampling = false;
                    m.host_at = Some(Instant::now());
                    m.host = sample;
                    m.volume = disk;
                    cx.notify();
                });
            })
            .detach();
        }
        if !self.vm.catalog_locked() && self.vm.monitor.scan_due(page, now) {
            self.vm.monitor.scanning = true;
            let generation = self.vm.monitor.generation;
            cx.spawn(async move |view, cx| {
                let result = cx
                    .background_executor()
                    .spawn(async { catalog::catalog() })
                    .await;
                let _ = view.update(cx, |this, cx| {
                    this.vm.monitor.scanning = false;
                    if this.vm.monitor.generation != generation || this.vm.catalog_locked() {
                        return;
                    }
                    this.vm.monitor.last_scan = Some(Instant::now());
                    if this.vm.reconcile(result) {
                        if let Some(mut p) = this.vm.batch.take() {
                            p.selected.retain(|id| {
                                this.vm
                                    .items
                                    .iter()
                                    .any(|m| m.target.as_ref().is_some_and(|t| t.vm_id == *id))
                            });
                            if this.vm.count() > 0 {
                                this.vm.batch = Some(p);
                            }
                        }
                        cx.notify();
                    }
                });
            })
            .detach();
        }
        let focus = (self.vm.selected && page == Some(Page::Environment)).then_some(self.vm.index);
        // An unavailable idle disk must not hold up running owners. Each row
        // has at most one outstanding read, even if subsequent ticks are due.
        let mut batches = [Vec::new(), Vec::new()];
        for (i, machine) in self.vm.items.iter_mut().enumerate() {
            let first_detail = focus == Some(i)
                && machine.details.is_none()
                && !machine.reading
                && !machine.unavailable
                && !machine.deleting();
            if (first_detail || machine.sample_due(now, page.is_some(), focus == Some(i)))
                && let Some(target) = machine.target.clone()
            {
                machine.reading = true;
                machine.last = Some(now);
                let live = machine.pending.is_some()
                    || machine
                        .sample
                        .as_ref()
                        .is_some_and(|s| !matches!(s.phase, Phase::Idle | Phase::DeletePending));
                machine.watch = None;
                let details = machine.details.as_ref().map(|d| (d.phase, d.sampled));
                batches[usize::from(live)].push((
                    target,
                    machine.tx.clone(),
                    focus == Some(i),
                    details,
                ));
            }
        }
        for (lane, batch) in batches
            .into_iter()
            .enumerate()
            .filter(|(_, batch)| !batch.is_empty())
        {
            cx.background_executor()
                .spawn(async move {
                    for (target, tx, selected, previous) in batch {
                        // Arm before reading to catch a rename racing the snapshot.
                        let watch = if lane == 0 {
                            DirectoryWatch::open(&target.root)
                        } else {
                            None
                        };
                        let sample = target.observe();
                        let watch =
                            watch.filter(|_| sample.as_ref().is_ok_and(|s| s.phase == Phase::Idle));
                        let details = sample
                            .as_ref()
                            .ok()
                            .filter(|obs| {
                                selected
                                    && previous.is_none_or(|(phase, when)| {
                                        obs.phase == Phase::Idle
                                            || phase != obs.phase
                                            || when.elapsed() >= Duration::from_secs(30)
                                    })
                            })
                            .map(|obs| Box::new(super::Details::read(&target, obs)));
                        let _ = tx.send(Event::Sample(sample, watch, details));
                    }
                })
                .detach();
        }
    }

    pub(super) fn focus_vm(&mut self, index: usize, cx: &mut Context<Self>) -> bool {
        if self.environment_editor.is_some()
            || self.vm.editing()
            || self.confirmation.is_some()
            || self.vm.items.iter().any(|m| m.after.is_some())
            || index >= self.vm.items.len()
        {
            self.fail("请先保存或取消当前编辑，再切换虚拟机。", cx);
            return false;
        }
        self.vm.index = index;
        self.vm.selected = true;
        self.vm.refresh_on_focus();
        true
    }
    pub(super) fn select_vm(&mut self, index: usize, cx: &mut Context<Self>) {
        if self.focus_vm(index, cx) {
            self.open_page(Page::Environment, cx)
        }
    }
    pub(crate) fn vm_tick(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // A delete may finish after the user has selected a different machine.
        // Walk backwards so removing a row never skips another row's events.
        let mut traffic_changed = false;
        for index in (0..self.vm.items.len()).rev() {
            let focused = self.vm.index;
            self.vm.index = index;
            let deleted = self.vm_poll_one(&mut traffic_changed, cx);
            self.vm.index = focused;
            if deleted {
                self.vm.monitor.generation += 1;
                self.vm.remove(index);
            }
        }
        // Without a WSL heartbeat take one aggregate sample, even when many
        // owners reported in this tick.
        if !self.status_valid && traffic_changed {
            self.sample_traffic();
            cx.notify();
        }
        if let Some(index) = self.vm.items.iter().position(|m| m.after.is_some()) {
            self.vm.index = index;
        }
        self.complete_vm_create(cx);
        self.poll_batch(cx);
        if self.vm.lines.poll() {
            cx.notify();
        }
        self.tick_operations(cx);
        if !self.exiting {
            self.monitor_vms(window, cx);
        }
        self.vm_follow(window, cx);
    }
}

fn create(data: serde_json::Value, tx: &std::sync::mpsc::Sender<super::Event>) -> Creation {
    use std::{
        io::{BufRead, BufReader},
        os::windows::process::CommandExt,
        process::{Command, Stdio},
    };
    let root = catalog::pool().map_err(|_| "无法定位 Hyper-V 存储目录。")?;
    let exe = super::super::backend::hyperv_controller()?;
    let mut child = Command::new(exe)
        .arg("hyperv")
        .arg("--root")
        .arg(root)
        .arg("create")
        .creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| "无法启动建机进程。")?;
    if let Some(stdin) = child.stdin.take() {
        let _ = serde_json::to_writer(stdin, &data);
    }
    let mut result = Err("未收到建机结果，请查看安装日志。");
    if let Some(output) = child.stdout.take() {
        for line in BufReader::new(output).lines().map_while(Result::ok) {
            let Ok(v) = serde_json::from_str::<serde_json::Value>(&line) else {
                continue;
            };
            match v["step"].as_str() {
                Some("preparing_media") => {
                    let _ = tx.send(super::Event::Progress("正在核对 ISO 校验值并准备安装介质…"));
                }
                Some("installing") => {
                    let _ = tx.send(super::Event::Progress(
                        "请确认管理员授权。正在离线安装 Ubuntu，完成前请勿关闭程序。",
                    ));
                }
                Some("created") => {
                    if let Some(id) = v["result"]["vm_id"].as_str() {
                        result = Ok((id.to_owned(), v["result"]["configured"] == true))
                    }
                }
                _ if v["code"] == "hyperv" && result.is_err() => {
                    result = Err(super::explanation(
                        v["message"].as_str().unwrap_or_default(),
                    ))
                }
                _ => {}
            }
        }
    }
    child.wait().map_err(|_| "未确认安装结果。")?;
    let (id, configured) = result?;
    let entry = catalog::catalog()
        .ok()
        .and_then(|entries| entries.into_iter().find(|e| e.target.vm_id == id));
    Ok((entry, configured))
}

impl Desktop {
    pub(super) fn create_vm(&mut self, data: serde_json::Value, cx: &mut Context<Self>) {
        let tx = self.vm.tx.clone();
        if std::thread::Builder::new()
            .name("hyperv-provision".into())
            .spawn(move || {
                let result = create(data, &tx);
                let _ = tx.send(super::Event::Created(result));
            })
            .is_err()
        {
            self.vm_notice("无法启动建机任务。", true)
        } else {
            self.vm.saving = true;
            self.vm.message = Some((false, "正在准备虚拟机…".into()));
        }
        cx.notify()
    }
    pub(super) fn complete_vm_create(&mut self, cx: &mut Context<Self>) {
        let Some(result) = self.vm.created.take() else {
            return;
        };
        self.vm.saving = false;
        match result {
            Err(error) => self.vm_notice(error, true),
            Ok((None, _)) => {
                self.vm.editor = None;
                self.vm.monitor.generation += 1;
                self.vm.monitor.last_scan = None;
                self.vm_notice("虚拟机已创建，列表暂时无法读取，将自动重试。", true);
            }
            Ok((Some(entry), configured)) => {
                let copied = self.vm.editor.as_ref().is_some_and(|e| e.copying());
                self.vm.editor = None;
                self.vm.monitor.generation += 1;
                self.vm.index = self.vm.insert(entry);
                self.vm.selected = true;
                if copied {
                    self.vm_notice(
                        "新机已关机。系统、文件和账号已复制，使用独立磁盘、终端密钥和网络。",
                        false,
                    );
                } else if configured {
                    self.vm_notice("安装完成，虚拟机已关机。首次启动时将应用登录账号。", false);
                } else {
                    self.vm_notice(
                        "虚拟机已创建。请通过“更多 → 编辑”重新保存账号和代理。",
                        true,
                    )
                }
            }
        }
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wsl_proxyctl::hyperv_desktop::{Observation, Target};

    fn row(name: &str, phase: Phase, bytes: u64) -> Machine {
        let mut m = Machine::new(None, false);
        m.name = name.into();
        m.target = Some(Target {
            root: name.into(),
            vm_id: name.into(),
        });
        m.sample = Some(Observation {
            phase,
            run: None,
            offline_confirmed: phase == Phase::Idle,
            proxy: String::new(),
            configured: true,
            proxy_ready: phase == Phase::Active,
            live: serde_json::json!({"traffic":{"tx_bytes":bytes,"rx_bytes_per_sec":1.25}}),
        });
        m
    }

    #[test]
    fn only_the_current_verified_session_can_display_the_proxy_timezone() {
        let mut m = row("Ubuntu-Example", Phase::Active, 0);
        m.details = Some(super::super::Details {
            sampled: Instant::now(),
            phase: Phase::Idle,
            username: None,
            proxy: None,
            disk_bytes: None,
            last_zone: Some("America/Chicago".into()),
            ubuntu_setup: None,
        });
        assert_eq!(m.zone().1, "本次未上报");
        m.sample.as_mut().unwrap().live["timezone"] = serde_json::json!("Asia/Tokyo");
        assert_eq!(m.zone().1, "Asia/Tokyo");
        m.sample.as_mut().unwrap().phase = Phase::Idle;
        assert_eq!(m.zone(), ("上次同步时区", "America/Chicago".into()));
        m.sample.as_mut().unwrap().phase = Phase::Local;
        m.sample.as_mut().unwrap().live["system"] = serde_json::json!({"local_zone":"Etc/UTC"});
        assert_eq!(m.zone(), ("时区 · 本地启动", "Etc/UTC".into()));
    }

    #[test]
    fn same_count_replacements_preserve_selection_and_never_drop_a_live_owner() {
        let entry = |name: &str, slot| catalog::Entry {
            spec: catalog::Spec {
                name: name.to_owned(),
                cpus: 2,
                memory_gb: 4,
                dynamic_memory: None,
                disk_gb: 32,
            },
            target: Target {
                root: format!("vm-{slot}").into(),
                vm_id: name.to_owned(),
            },
            slot,
        };
        let mut fleet = Fleet::load();
        let first = entry("first", 1);
        let live = entry("live", 2);
        assert!(fleet.reconcile(Ok(vec![first.clone(), live.clone()])));
        fleet.items[0].sample = row("first", Phase::Idle, 0).sample;
        fleet.items[1].sample = row("live", Phase::Active, 0).sample;
        fleet.selected = true;
        fleet.index = 1;
        let tx = fleet.tx.clone();
        assert!(!fleet.reconcile(Ok(vec![first, live.clone()])));
        assert!(!fleet.reconcile(Err("temporarily unavailable".into())));
        assert_eq!(fleet.count(), 2);
        assert!(fleet.reconcile(Ok(vec![entry("replacement", 1), live])));
        assert_eq!(fleet.count(), 2);
        assert_eq!(fleet.name, "live");
        assert!(fleet.running());
        tx.send(Event::Progress("still attached")).unwrap();
        assert!(fleet.rx.try_recv().is_ok());
        assert!(!fleet.reconcile(Ok(vec![])));
        assert_eq!(fleet.name, "live");
    }

    #[test]
    fn catalog_and_sample_reads_are_bounded_and_live_owners_stay_fresh_in_tray() {
        let start = Instant::now();
        let mut monitor = Monitor {
            last_scan: Some(start),
            ..Default::default()
        };
        assert!(!monitor.scan_due(None, start + Duration::from_secs(10)));
        assert!(monitor.scan_due(Some(Page::Environment), start + Duration::from_secs(10)));
        monitor.scanning = true;
        assert!(!monitor.scan_due(None, start + Duration::from_secs(120)));
        let mut vm = row("vm", Phase::Idle, 0);
        vm.last = Some(start);
        let later = start + Duration::from_secs(2);
        assert!(!vm.sample_due(later, true, true));
        assert!(!vm.sample_due(later, false, false));
        vm.sample.as_mut().unwrap().phase = Phase::Active;
        assert!(vm.sample_due(later, false, false));
        vm.reading = true;
        assert!(!vm.sample_due(start + Duration::from_secs(120), true, true));
    }

    #[test]
    fn sixty_four_quiet_vms_schedule_only_one_audit_each_per_minute() {
        let root = std::env::temp_dir().join(format!("vm-quiet-{}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        let start = Instant::now();
        let mut vms: Vec<_> = (0..=catalog::MAX_SLOT)
            .map(|slot| {
                let dir = root.join(catalog::folder(slot));
                std::fs::create_dir(&dir).unwrap();
                let mut vm = row("idle", Phase::Idle, 0);
                vm.watch = Some(DirectoryWatch::open(&dir).unwrap());
                vm.last = Some(start);
                vm
            })
            .collect();
        let mut scheduled = 0;
        for tick in 1..=300 {
            let now = start + Duration::from_millis(200 * tick);
            for (index, vm) in vms.iter_mut().enumerate() {
                if vm.sample_due(now, true, index == 0) {
                    scheduled += 1;
                    vm.last = Some(now);
                }
            }
        }
        assert_eq!(scheduled, 64);
        drop(vms);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn idle_watch_ignores_disk_writes_and_detects_atomic_session_replacement() {
        use std::fs;
        let root = std::env::temp_dir().join(format!("vm-refresh-watch-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let disk = root.join("data.bin");
        let session = root.join("session.json");
        let temp = root.join("session.tmp");
        fs::write(&disk, "data").unwrap();
        fs::write(&session, "old").unwrap();
        fs::write(&temp, "new").unwrap();
        let mut vm = row("vm", Phase::Idle, 0);
        vm.watch = Some(DirectoryWatch::open(&root).unwrap());
        let start = Instant::now();
        vm.last = Some(start);
        fs::write(&disk, "different data").unwrap();
        assert!(!vm.sample_due(start + Duration::from_secs(55), true, true));
        assert!(vm.sample_due(start + Duration::from_secs(60), false, false));
        fs::rename(&temp, &session).unwrap();
        for _ in 0..100 {
            if vm.sample_due(start + Duration::from_secs(2), false, false) {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(vm.sample_due(start + Duration::from_secs(2), false, false));
        drop(vm);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn deletion_requires_an_idle_or_partially_deleted_machine() {
        use super::super::Action;
        for phase in [
            Phase::Starting,
            Phase::Stopping,
            Phase::Active,
            Phase::Local,
            Phase::Verifying,
            Phase::Unconfirmed,
            Phase::Recover,
        ] {
            assert!(!row("test", phase, 0).can_delete());
        }
        let mut machine = row("test", Phase::Idle, 0);
        assert!(machine.can_delete());
        machine.unavailable = true;
        assert!(!machine.can_delete());
        machine.unavailable = false;
        machine.saving = true;
        assert!(!machine.can_delete());
        machine.saving = false;
        machine.pending = Some(Action::Delete);
        assert!(!machine.can_delete());
        assert!(machine.in_use());
        assert!(machine.main_action().is_none());
        machine.pending = None;
        machine.sample.as_mut().unwrap().phase = Phase::DeletePending;
        assert!(machine.can_delete());
        assert!(!machine.in_use());
        assert!(machine.main_action().is_none());
        assert!(!Action::Start.allowed(Phase::DeletePending));
        assert!(!Machine::new(None, false).can_delete());
    }

    #[test]
    fn removing_a_row_preserves_other_channels_and_leaves_an_empty_fleet_usable() {
        let mut fleet = Fleet {
            lines: Default::default(),
            ops: Default::default(),
            batch: None,
            items: vec![
                row("first", Phase::Idle, 0),
                row("selected", Phase::Active, 15),
                row("last", Phase::Idle, 0),
            ],
            index: 1,
            selected: true,
            monitor: Monitor {
                last_scan: Some(Instant::now()),
                ..Default::default()
            },
        };
        let tx = fleet.tx.clone();
        fleet.remove(0);
        assert_eq!(fleet.index, 0);
        assert_eq!(fleet.name, "selected");
        assert_eq!(fleet.traffic().unwrap()["traffic"]["tx_bytes"], 15);
        tx.send(super::super::Event::Progress("ready")).unwrap();
        assert!(fleet.rx.try_recv().is_ok());
        fleet.index = 1;
        fleet.remove(1);
        assert_eq!(fleet.name, "selected");
        fleet.sample.as_mut().unwrap().phase = Phase::Idle;
        fleet.remove(0);
        assert_eq!(fleet.count(), 0);
        assert!(!fleet.selected);
        assert!(!fleet.visible());
        assert!(!fleet.in_use());
        assert!(fleet.target.is_none());
        assert!(tx.send(super::super::Event::Progress("late")).is_err());
    }

    #[test]
    fn window_status_reports_all_vms_even_with_an_idle_row_selected() {
        let mut fleet = Fleet {
            lines: Default::default(),
            ops: Default::default(),
            batch: None,
            items: vec![
                row("a", Phase::Idle, 0),
                row("b", Phase::Active, 2),
                row("c", Phase::Idle, 0),
            ],
            index: 0,
            selected: false,
            monitor: Monitor {
                last_scan: Some(Instant::now()),
                ..Default::default()
            },
        };
        for index in 0..3 {
            fleet.index = index;
            assert_eq!(fleet.headline(), (Some(Phase::Active), "1 台接管中".into()));
        }
        fleet.items[0] = row("online", Phase::Active, 0);
        fleet.items[1].sample.as_mut().unwrap().live["exit_retry"] = serde_json::json!(17);
        assert!(fleet.items[1].running());
        assert_eq!(
            fleet.items[1].main_action(),
            Some(super::super::Action::Stop)
        );
        assert_eq!(
            fleet.headline(),
            (Some(Phase::Active), "1 台断网重试中".into())
        );
        assert_eq!(
            fleet.summary(),
            "3 台 · 1 台接管 · 0 台本地 · 1 台断网重试中"
        );
        fleet.items[1].sample.as_mut().unwrap().live["exit_retry"] = serde_json::json!(0);
        assert_eq!(fleet.headline(), (Some(Phase::Active), "2 台接管中".into()));
        fleet.items[0].sample.as_mut().unwrap().phase = Phase::Recover;
        assert_eq!(
            fleet.headline(),
            (Some(Phase::Recover), "1 台需要恢复".into())
        );
        assert!(fleet.summary().contains("1 台需要恢复"));
        assert_eq!(fleet.label(), "未接管");
    }

    #[test]
    fn selection_preserves_per_machine_events_and_counts_only_active_traffic() {
        let mut fleet = Fleet {
            lines: Default::default(),
            ops: Default::default(),
            batch: None,
            items: vec![
                row("a", Phase::Active, 20),
                row("b", Phase::Local, 500),
                row("c", Phase::Active, 10),
            ],
            index: 0,
            selected: true,
            monitor: Monitor {
                last_scan: Some(Instant::now()),
                ..Default::default()
            },
        };
        let original = fleet.tx.clone();
        fleet.index = 1;
        assert!(fleet.local_start());
        assert_eq!(fleet.summary(), "3 台 · 2 台接管 · 1 台本地");
        let traffic = fleet.traffic().unwrap();
        assert_eq!(traffic["traffic"]["tx_bytes"], 30);
        assert_eq!(traffic["traffic"]["rx_bytes_per_sec"], 2.5);
        original
            .send(super::super::Event::Progress("ready"))
            .unwrap();
        assert!(fleet.rx.try_recv().is_err());
        fleet.index = 0;
        assert!(fleet.rx.try_recv().is_ok());
        for m in &mut fleet.items {
            m.sample.as_mut().unwrap().phase = Phase::Idle;
        }
        assert!(!fleet.in_use());
        assert!(fleet.traffic().is_none());
        fleet.items[2].saving = true;
        assert!(fleet.in_use());
        assert!(!fleet.saving);
    }
}
