//! Windows 系统通知（决策 45）：主窗口藏在托盘、状态岛被关掉或有全屏程序时，
//! 只有它能让用户注意到出事了。只发三类：某个环境进入需要恢复、后台失联超过 30 秒、
//! 升级失败。同一原因只发一次，恢复后再出现才再发；设置页里有开关，默认开。
//!
//! 这里只有规则和偏好，通知本身由托盘图标弹出（[`super::tray::notify_system`]）。

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use serde_json::Value;
use winreg::RegKey;
use winreg::enums::HKEY_CURRENT_USER;

use super::theme::PREFERENCES_KEY;

/// 后台连不上多久才通知：刷新偶尔失败一两次不打扰用户。
pub(crate) const UNREACHABLE_AFTER: Duration = Duration::from_secs(30);

const ENABLED_VALUE: &str = "SystemNotifications";

/// 要弹的一条系统通知。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Alert {
    pub(crate) title: String,
    pub(crate) text: String,
}

/// 已经通知过什么，免得同一原因反复弹。
#[derive(Default)]
pub(crate) struct Alerts {
    /// 已经为它通知过需要恢复的环境（scope）和当时的结论；环境恢复后删掉，
    /// 再进入需要恢复或原因变了就再通知。
    recovering: BTreeMap<String, String>,
    /// 后台状态确认过至少一次：刚启动、后台还没起来时不算失联。
    seen_valid: bool,
    /// 从什么时候起连不上后台。
    unreachable_since: Option<Instant>,
    unreachable_sent: bool,
}

impl Alerts {
    /// 每次界面刷新时看一眼后台状态，返回这一刻该弹的通知。`name` 给出会话的环境名。
    pub(crate) fn observe(
        &mut self,
        status_valid: bool,
        sessions: &[Value],
        name: impl Fn(&Value) -> String,
        now: Instant,
    ) -> Vec<Alert> {
        let mut alerts = Vec::new();
        if !status_valid {
            // 连不上时会话列表已经过时：不动需要恢复的记录，等连上再比。
            if self.seen_valid {
                let since = *self.unreachable_since.get_or_insert(now);
                if !self.unreachable_sent && now.duration_since(since) >= UNREACHABLE_AFTER {
                    self.unreachable_sent = true;
                    alerts.push(Alert {
                        title: "WSL Proxy 后台失联".to_owned(),
                        text: "后台超过 30 秒没有回应，接管可能仍在生效，也可能已经失效。打开 WSL Proxy 查看。"
                            .to_owned(),
                    });
                }
            }
            return alerts;
        }
        self.seen_valid = true;
        self.unreachable_since = None;
        self.unreachable_sent = false;
        let mut still = BTreeMap::new();
        for session in sessions {
            let Some(reason) = super::recovery::reason(session) else {
                continue;
            };
            let scope = session["scope"]
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| name(session));
            if self.recovering.get(&scope) != Some(&reason.short) {
                alerts.push(Alert {
                    title: format!("{} 需要恢复", name(session)),
                    text: reason.full.clone(),
                });
            }
            still.insert(scope, reason.short);
        }
        self.recovering = still;
        alerts
    }
}

/// 升级失败的通知。
pub(crate) fn upgrade_failed(reason: &str) -> Alert {
    Alert {
        title: "WSL Proxy 升级失败".to_owned(),
        text: reason.to_owned(),
    }
}

/// 偏好里是否发系统通知；没设置过时默认发。
pub(crate) fn enabled_preference() -> bool {
    RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey(PREFERENCES_KEY)
        .and_then(|key| key.get_value::<u32, _>(ENABLED_VALUE))
        .map_or(true, |value| value != 0)
}

pub(crate) fn persist_enabled(enabled: bool) -> Result<(), String> {
    let (key, _) = RegKey::predef(HKEY_CURRENT_USER)
        .create_subkey(PREFERENCES_KEY)
        .map_err(|error| format!("notification_preference_open_failed:{error}"))?;
    key.set_value(ENABLED_VALUE, &u32::from(enabled))
        .map_err(|error| format!("notification_preference_write_failed:{error}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn name(session: &Value) -> String {
        session["name"].as_str().unwrap_or("?").to_owned()
    }

    fn recovering(scope: &str, block: &str) -> Value {
        json!({
            "scope": scope,
            "name": scope,
            "phase": "recovery_required",
            "issue": "protection_lost: restarted: x",
            "protection_check": {"fallback_block": {"state": block}},
        })
    }

    #[test]
    fn each_environment_entering_recovery_is_announced_once() {
        let mut alerts = Alerts::default();
        let now = Instant::now();
        let a = recovering("Test-Alpha", "failed");
        let ok = json!({"scope": "Test-Beta", "name": "Test-Beta", "phase": "forwarding_managed"});
        let first = alerts.observe(true, &[a.clone(), ok.clone()], name, now);
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].title, "Test-Alpha 需要恢复");
        assert!(first[0].text.starts_with("断网失败，可能直连"));
        assert!(
            alerts
                .observe(true, &[a.clone(), ok.clone()], name, now)
                .is_empty()
        );
        // 第二个环境也出事：照样通知，即使总状态本来就是需要恢复。
        let b = recovering("Test-Beta", "installed");
        let second = alerts.observe(true, &[a.clone(), b], name, now);
        assert_eq!(second.len(), 1);
        assert_eq!(second[0].title, "Test-Beta 需要恢复");
        // 原因变了再通知一次。
        let changed = recovering("Test-Alpha", "target_stopped");
        assert_eq!(alerts.observe(true, &[changed], name, now).len(), 1);
        // 恢复之后再出事，再通知。
        assert!(alerts.observe(true, &[], name, now).is_empty());
        assert_eq!(alerts.observe(true, &[a], name, now).len(), 1);
    }

    #[test]
    fn a_lost_backend_is_announced_after_thirty_seconds_once() {
        let mut alerts = Alerts::default();
        let now = Instant::now();
        // 还没连上过：刚启动，不算失联。
        assert!(alerts.observe(false, &[], name, now).is_empty());
        assert!(
            alerts
                .observe(false, &[], name, now + UNREACHABLE_AFTER * 2)
                .is_empty()
        );
        alerts.observe(true, &[], name, now);
        assert!(alerts.observe(false, &[], name, now).is_empty());
        let later = now + UNREACHABLE_AFTER;
        assert_eq!(alerts.observe(false, &[], name, later).len(), 1);
        assert!(
            alerts
                .observe(false, &[], name, later + UNREACHABLE_AFTER)
                .is_empty()
        );
        // 连上之后再失联，再通知。
        alerts.observe(true, &[], name, later);
        alerts.observe(false, &[], name, later);
        assert_eq!(
            alerts
                .observe(false, &[], name, later + UNREACHABLE_AFTER)
                .len(),
            1
        );
    }

    #[test]
    fn recovery_records_survive_a_lost_backend() {
        let mut alerts = Alerts::default();
        let now = Instant::now();
        let a = recovering("Test-Alpha", "failed");
        assert_eq!(
            alerts
                .observe(true, std::slice::from_ref(&a), name, now)
                .len(),
            1
        );
        alerts.observe(false, &[], name, now);
        // 连回来时还是同一个原因：不再通知。
        assert!(alerts.observe(true, &[a], name, now).is_empty());
    }
}
