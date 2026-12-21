//! Read-only sampling of the same authenticated owner records as the desktop.
//! Keep incident state across process handovers. No VM boot, guest command,
//! forwarding change or external probe is performed here.
use super::{Clock, Observation, Phase, Store, catalog, db};
use crate::hyperv_desktop::resources::{GIB, Host, volume};
use rusqlite::OptionalExtension;
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, thread, time::Duration};

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Snapshot {
    pub at: u64,
    pub time: String,
    pub total: usize,
    pub online: usize,
    pub issues: Vec<String>,
    pub last: String,
    pub delivery: String,
    previous: BTreeMap<String, Incident>,
    cursor: i64,
    started: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
struct Incident {
    vm: String,
    name: String,
    run: String,
    text: String,
    first: u64,
    sent: bool,
    #[serde(default)]
    clearing: Option<u64>,
}

#[derive(Default)]
struct Scan {
    total: usize,
    online: usize,
    incidents: BTreeMap<String, (Incident, u64)>,
    phases: BTreeMap<String, Phase>,
}
impl Scan {
    fn issue(
        &mut self,
        entry: Option<&catalog::Entry>,
        run: &str,
        code: &str,
        text: &str,
        delay: u64,
    ) {
        let (vm, name) = entry.map_or(("", "后台"), |e| {
            (e.target.vm_id.as_str(), e.spec.name.as_str())
        });
        self.incidents.insert(
            format!("{vm}/{code}"),
            (
                Incident {
                    vm: vm.into(),
                    name: name.into(),
                    run: run.into(),
                    text: text.into(),
                    ..Default::default()
                },
                delay,
            ),
        );
    }
    fn machine(&mut self, e: &catalog::Entry, o: &Observation) {
        self.phases.insert(e.target.vm_id.clone(), o.phase);
        let run = o.run.as_deref().unwrap_or_default();
        match o.phase {
            Phase::Idle => (),
            Phase::Recover => self.issue(
                Some(e),
                run,
                "owner",
                "会话进程已退出，请确认隔离或执行恢复",
                0,
            ),
            Phase::Unconfirmed => self.issue(Some(e), run, "pulse", "心跳或隔离状态未确认", 10),
            Phase::DeletePending => {
                self.issue(Some(e), run, "delete", "删除未完成，请检查待清理项", 60)
            }
            Phase::Starting | Phase::Stopping | Phase::Verifying => {
                self.issue(Some(e), run, "transition", "启动、停止或验证时间过长", 300)
            }
            Phase::Active | Phase::Local => {
                self.online += 1;
                let l = &o.live;
                if o.phase == Phase::Active {
                    let count = |k: &str| l["counters"][k].as_u64().unwrap_or(0);
                    let isolation = &l["isolation"];
                    // Legacy owners did not distinguish approved exceptions.
                    let unsafe_path = if isolation.is_null() {
                        count("direct_tcp") > 0
                    } else {
                        isolation["enforced"] != true
                            || isolation["dns"]["denied_direct"] != 0
                            || isolation["denied_direct"] != 0
                    };
                    if unsafe_path || count("direct_udp") > 0 {
                        self.issue(
                            Some(e),
                            run,
                            "guard",
                            "住宅代理隔离异常，请检查直连策略和断网保护",
                            0,
                        );
                    }
                    if l["exit_retry"] == true || l["exit_retry"].as_u64().is_some_and(|n| n > 0) {
                        self.issue(Some(e), run, "exit", "公网出口正在重新核验", 5);
                    }
                    if l["https"] != 200
                        || l["exit_ip"].as_str().is_none_or(str::is_empty)
                        || l["dns_ms"].as_u64().is_none()
                    {
                        self.issue(Some(e), run, "network", "出口、DNS 或 HTTPS 状态不完整", 15);
                    }
                }
                let r = &l["resources"];
                if r["cpu"].as_u64().is_some_and(|v| v >= 95) {
                    self.issue(Some(e), run, "cpu", "客机 CPU 使用率持续达到 95%", 60);
                }
                if r["disk_free"].as_u64().is_some_and(|free| free < GIB) {
                    self.issue(Some(e), run, "guest_disk", "根分区可用空间低于 1 GiB", 10);
                }
                if r["disk_total"].as_u64().is_none() {
                    self.issue(
                        Some(e),
                        run,
                        "sampling",
                        "客机资源采样中断，请检查终端连接",
                        60,
                    );
                }
                if let (Some(used), Some(total)) =
                    (r["memory_used"].as_u64(), r["memory_total"].as_u64())
                    && total > 0
                    && used > total - total / 20
                {
                    self.issue(Some(e), run, "memory", "客机内存使用率持续超过 95%", 60);
                }
            }
        }
    }

    fn read() -> Self {
        let mut s = Self::default();
        if Host::default()
            .sample()
            .memory
            .is_some_and(|m| m.0 < GIB / 2)
        {
            s.issue(None, "", "host", "宿主机可用内存低于 512 MiB", 30);
        }
        match catalog::catalog() {
            Err(_) => s.issue(None, "", "catalog", "无法核对虚拟机清单，请检查安装目录", 5),
            Ok(items) => {
                s.total = items.len();
                for e in items {
                    let t = &e.target;
                    if volume(&t.root).is_some_and(|v| v.0 < 2 * GIB) {
                        s.issue(Some(&e), "", "disk", "安装盘可用空间低于 2 GiB", 10);
                    }
                    match t.observe() {
                        Ok(o) => s.machine(&e, &o),
                        Err(_) => s.issue(Some(&e), "", "state", "虚拟机状态或身份无法核对", 5),
                    }
                }
            }
        }
        s
    }
}

impl Store {
    pub fn patrol(&self) -> Result<Snapshot, String> {
        let raw: Option<String> = db(self
            .0
            .query_row("SELECT snapshot FROM patrol WHERE singleton=1", [], |row| {
                row.get(0)
            })
            .optional())?;
        match raw {
            Some(s) => serde_json::from_str(&s).map_err(|_| super::DB.into()),
            None => Ok(Snapshot::default()),
        }
    }
    fn save_patrol(&self, s: &Snapshot) -> Result<(), String> {
        let text = serde_json::to_string(s).map_err(|_| super::DB)?;
        db(self.0.execute("INSERT INTO patrol(singleton,snapshot) VALUES(1,?1) ON CONFLICT(singleton) DO UPDATE SET snapshot=excluded.snapshot",[text]))?;
        Ok(())
    }
    fn scan(&self, scan: Scan, clock: Clock) -> Result<(Snapshot, Vec<String>), String> {
        let tx = db(self.0.unchecked_transaction())?;
        let mut s = self.patrol()?;
        let high: i64 = db(self
            .0
            .query_row("SELECT COALESCE(MAX(n),0) FROM events", [], |r| r.get(0)))?;
        let mut notes = vec![];
        if s.started && s.cursor < high {
            let mut q=db(self.0.prepare("SELECT name,category,level,message FROM events WHERE n>?1 AND n<=?2 AND (level='错误' OR category='升级') ORDER BY n DESC LIMIT 12"))?;
            let items = db(q.query_map((s.cursor, high), |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                ))
            }))?;
            for row in items {
                let (name, group, level, msg) = db(row)?;
                let text = if group == "升级" {
                    msg
                } else {
                    format!("{name} · {group}操作失败，请查看日志")
                };
                if level == "错误" && !notes.contains(&text) {
                    notes.push(text.clone())
                }
                if group == "升级" && s.cursor < high {
                    s.last = text;
                    s.cursor = high
                }
            }
        }
        s.started = true;
        s.at = clock.now;
        s.time = clock.label();
        s.total = scan.total;
        s.online = scan.online;
        s.issues.clear();
        let mut next = BTreeMap::new();
        let uncertain = scan.incidents.contains_key("/catalog");
        for (key, (mut item, delay)) in scan.incidents {
            if let Some(old) = s
                .previous
                .remove(&key)
                .filter(|i| i.run == item.run && i.text == item.text)
            {
                item.first = old.first.min(clock.now);
                item.sent = old.sent;
            } else {
                item.first = clock.now
            }
            if clock.now.saturating_sub(item.first) >= delay || item.sent {
                let title = format!("{} · {}", item.name, item.text);
                if !item.sent {
                    self.append(&item.vm, &item.name, &item.run, "巡检", "警告", &item.text)?;
                    notes.push(title.clone());
                    item.sent = true;
                }
                s.issues.push(title);
            }
            next.insert(key, item);
        }
        for (key, mut item) in std::mem::take(&mut s.previous) {
            if !item.sent {
                continue;
            }
            // A recovery worker takes the lock and briefly publishes idle
            // before booting. Do not announce recovery on that transition.
            let recovering = key.ends_with("/owner")
                && match scan.phases.get(&item.vm) {
                    Some(Phase::Local | Phase::Active) | None => false,
                    Some(Phase::Idle) => {
                        clock
                            .now
                            .saturating_sub(*item.clearing.get_or_insert(clock.now))
                            < 10
                    }
                    _ => {
                        item.clearing = None;
                        true
                    }
                };
            if !item.vm.is_empty()
                && (recovering || uncertain || next.contains_key(&format!("{}/state", item.vm)))
            {
                s.issues.push(format!("{} · {}", item.name, item.text));
                next.insert(key, item);
            } else {
                self.append(
                    &item.vm,
                    &item.name,
                    &item.run,
                    "巡检",
                    "信息",
                    &format!("已解除 · {}", item.text),
                )?;
            }
        }
        s.previous = next;
        s.cursor = db(self
            .0
            .query_row("SELECT COALESCE(MAX(n),0) FROM events", [], |r| r.get(0)))?;
        if !notes.is_empty() {
            s.delivery = "待提交".into()
        }
        self.save_patrol(&s)?;
        db(tx.commit())?;
        Ok((s, notes))
    }
}
pub(crate) fn upgrade(ok: bool, text: &str) {
    if let Ok(c) = Store::open() {
        let _ = c.append(
            "",
            "组件",
            "",
            "升级",
            if ok { "信息" } else { "错误" },
            text,
        );
    }
}

pub(crate) fn tick() -> Result<(), String> {
    let store = Store::open()?;
    let (mut s, notes) = store.scan(Scan::read(), Clock::read())?;
    if let Some(first) = notes.first() {
        let text = if notes.len() > 1 {
            format!("{first} 等 {} 项，请查看日志", notes.len())
        } else {
            first.clone()
        };
        s.delivery = notify(&text).into();
        store.save_patrol(&s)?;
    }
    Ok(())
}

// Post through a short-lived message-only window even when there is no GUI.
// Windows may silence the balloon. The journal remains authoritative.
pub(crate) fn notify(text: &str) -> &'static str {
    use winreg::{RegKey, enums::HKEY_CURRENT_USER};
    if RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey(r"Software\WSLProxyLab")
        .and_then(|k| k.get_value::<u32, _>("SystemNotifications"))
        .is_ok_and(|v| v == 0)
    {
        return "系统通知已关闭";
    }
    let (tx, rx) = std::sync::mpsc::channel();
    let text = text.to_owned();
    thread::spawn(move || {
        use windows_sys::Win32::UI::{Shell::*, WindowsAndMessaging::*};
        let class: Vec<_> = "STATIC\0".encode_utf16().collect();
        // SAFETY: the predefined STATIC class accepts a message-only parent.
        // This thread owns the HWND, runs its message loop, and destroys it.
        unsafe {
            let w = CreateWindowExW(
                0,
                class.as_ptr(),
                std::ptr::null(),
                0,
                0,
                0,
                0,
                0,
                HWND_MESSAGE,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null(),
            );
            if w.is_null() {
                return;
            }
            let mut data = NOTIFYICONDATAW {
                cbSize: size_of::<NOTIFYICONDATAW>() as u32,
                hWnd: w,
                uID: 1,
                uFlags: NIF_ICON | NIF_TIP,
                hIcon: LoadIconW(std::ptr::null_mut(), IDI_WARNING),
                ..Default::default()
            };
            fn fill(field: &mut [u16], text: &str) {
                let mut i = 0;
                for ch in text.chars() {
                    if i + ch.len_utf16() >= field.len() {
                        break;
                    }
                    i += ch.encode_utf16(&mut field[i..]).len();
                }
            }
            fill(&mut data.szTip, "WSL Proxy");
            if Shell_NotifyIconW(NIM_ADD, &data) != 0 {
                data.uFlags = NIF_INFO;
                data.dwInfoFlags = NIIF_WARNING;
                fill(&mut data.szInfoTitle, "WSL Proxy · 后台提醒");
                fill(&mut data.szInfo, &text);
                let _ = tx.send(Shell_NotifyIconW(NIM_MODIFY, &data) != 0);
                let end = std::time::Instant::now() + Duration::from_secs(12);
                let mut msg = MSG::default();
                while std::time::Instant::now() < end {
                    while PeekMessageW(&mut msg, w, 0, 0, PM_REMOVE) != 0 {
                        TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                    thread::sleep(Duration::from_millis(100));
                }
                Shell_NotifyIconW(NIM_DELETE, &data);
            }
            DestroyWindow(w);
        }
    });
    match rx.recv_timeout(Duration::from_secs(2)) {
        Ok(true) => "已提交给 Windows",
        _ => "系统通知未提交，请查看日志",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hyperv_desktop::Target;
    use serde_json::json;
    fn store() -> Store {
        Store::init(rusqlite::Connection::open_in_memory().unwrap()).unwrap()
    }
    fn machine(phase: Phase, live: serde_json::Value) -> Scan {
        let mut s = Scan::default();
        let e = catalog::Entry::legacy(Target {
            vm_id: "temporary".into(),
            root: "test".into(),
        });
        s.machine(
            &e,
            &Observation {
                phase,
                run: Some("123456789012".into()),
                live,
                offline_confirmed: false,
                proxy: String::new(),
                configured: true,
                proxy_ready: true,
            },
        );
        s
    }
    #[test]
    fn recovery_lock_and_intermediate_idle_are_not_readiness() {
        let db = store();
        let mut t = Clock::read();
        let mut poll = |phase| {
            t.now += 5;
            db.scan(machine(phase, json!({})), t)
                .unwrap()
                .0
                .issues
                .len()
        };
        for phase in [
            Phase::Recover,
            Phase::Idle,
            Phase::Starting,
            Phase::Verifying,
            Phase::Unconfirmed,
        ] {
            assert_eq!(poll(phase), 1)
        }
        assert_eq!(poll(Phase::Local), 0);
        assert_eq!(db.history().unwrap().len(), 2)
    }
    #[test]
    fn owner_loss_is_immediate_and_deduplicated_across_reads() {
        let db = store();
        let scan = || {
            db.scan(machine(Phase::Recover, json!({})), Clock::read())
                .unwrap()
        };
        assert_eq!(scan().1.len(), 1);
        assert!(scan().1.is_empty());
        assert_eq!(db.history().unwrap().len(), 1);
        db.scan(Scan::default(), Clock::read()).unwrap();
        assert_eq!(scan().1.len(), 1);
        assert_eq!(db.history().unwrap().len(), 3);
    }
    #[test]
    fn optional_udp_and_short_resource_gaps_are_not_incidents() {
        let db = store();
        let mut t = Clock::read();
        let live = json!({"udp":false,"dns_ms":5,"https":200,"exit_ip":"192.0.2.1","resources":{"disk_total":42}});
        assert!(machine(Phase::Active, live.clone()).incidents.is_empty());
        for n in 0..3 {
            let pulse = machine(Phase::Unconfirmed, live.clone());
            assert_eq!(db.scan(pulse, t).unwrap().1.len(), usize::from(n == 2));
            t.now += 5;
        }
        let mut normal = live.clone();
        normal["counters"] = json!({"direct_tcp":3,"direct_udp":0});
        normal["isolation"] = json!({"enforced":true,"denied_direct":0,"allowlist_tcp":3,
            "dns":{"denied_direct":0,"allowlist":2}});
        assert!(machine(Phase::Active, normal.clone()).incidents.is_empty());
        normal["isolation"]["dns"]["denied_direct"] = json!(1);
        assert!(!machine(Phase::Active, normal).incidents.is_empty());
        let mut direct = live;
        direct["counters"] = json!({"direct_udp":1});
        assert_eq!(
            db.scan(machine(Phase::Active, direct), t).unwrap().1.len(),
            1
        );
    }
    #[test]
    fn prior_errors_are_not_replayed_and_fresh_errors_never_include_private_details() {
        let db = store();
        let add = || {
            db.append("id", "VM", "", "备份", "错误", "private diagnostic")
                .unwrap()
        };
        add();
        let scan = || db.scan(Scan::default(), Clock::read()).unwrap();
        assert!(scan().1.is_empty());
        add();
        add();
        let msg = scan().1;
        assert_eq!(msg.len(), 1);
        assert!(!msg[0].contains("private"));
        assert!(scan().1.is_empty());
    }
}
