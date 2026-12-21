//! Registry changes are hints. The existing controller still supplies the
//! authoritative WSL list, and only an already selected distro gets inspected.
use super::{
    backend::{Job, Kind, Reply},
    model::Page,
    state::Desktop,
};
use gpui_kit::{Context, Window, component::WindowExt as _};
use serde_json::{Value, json};
use std::{
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::WAIT_TIMEOUT,
    System::{
        Registry::{
            REG_NOTIFY_CHANGE_LAST_SET, REG_NOTIFY_CHANGE_NAME, REG_NOTIFY_THREAD_AGNOSTIC,
            RegNotifyChangeKeyValue,
        },
        Threading::{CreateEventW, WaitForSingleObject},
    },
};
use winreg::{
    RegKey,
    enums::{HKEY_CURRENT_USER, KEY_NOTIFY, KEY_WOW64_64KEY},
};

struct RegistryWatch {
    // Drop the key first to cancel the outstanding notification.
    _key: RegKey,
    event: OwnedHandle,
}

impl RegistryWatch {
    fn open() -> Option<Self> {
        let key = RegKey::predef(HKEY_CURRENT_USER)
            .open_subkey_with_flags(
                r"Software\Microsoft\Windows\CurrentVersion\Lxss",
                KEY_NOTIFY | KEY_WOW64_64KEY,
            )
            .ok()?;
        // SAFETY: unnamed event with default security, owned until the key is closed.
        let raw = unsafe { CreateEventW(std::ptr::null(), 0, 0, std::ptr::null()) };
        if raw.is_null() {
            return None;
        }
        // SAFETY: CreateEventW just returned a new, valid handle.
        let event = unsafe { OwnedHandle::from_raw_handle(raw) };
        // SAFETY: both handles outlive the asynchronous, one-shot subscription.
        let error = unsafe {
            RegNotifyChangeKeyValue(
                key.raw_handle(),
                1,
                REG_NOTIFY_CHANGE_NAME | REG_NOTIFY_CHANGE_LAST_SET | REG_NOTIFY_THREAD_AGNOSTIC,
                raw,
                1,
            )
        };
        (error == 0).then_some(Self { _key: key, event })
    }

    fn signaled(&self) -> bool {
        // SAFETY: the handle stays open for the entire non-blocking check.
        unsafe { WaitForSingleObject(self.event.as_raw_handle(), 0) != WAIT_TIMEOUT }
    }
}

const COALESCE: Duration = Duration::from_millis(500);
const MIN_LIST: Duration = Duration::from_secs(2);
const FALLBACK: Duration = Duration::from_secs(15);
const RECONCILE: Duration = Duration::from_secs(120);
const DETAIL_AGE: Duration = Duration::from_secs(90);
const REFOCUS_AGE: Duration = Duration::from_secs(10);

#[derive(Default)]
struct Schedule {
    last_list: Option<Instant>,
    dirty: Option<Instant>,
    last_detail: Option<Instant>,
    detail_due: bool,
    page: Option<Page>,
    failures: u32,
}

impl Schedule {
    fn list_failed(&mut self, now: Instant) {
        self.last_list = Some(now);
        self.failures = self.failures.saturating_add(1);
    }

    fn enter(&mut self, page: Option<Page>, now: Instant) {
        if self.page != page && page.is_some() {
            if self
                .last_list
                .is_none_or(|at| now.duration_since(at) >= MIN_LIST)
            {
                self.dirty.get_or_insert(now);
            }
            if page == Some(Page::Environment)
                && self
                    .last_detail
                    .is_some_and(|at| now.duration_since(at) >= REFOCUS_AGE)
            {
                self.detail_due = true;
            }
        }
        self.page = page;
    }

    fn due(&self, now: Instant, watching: bool, selected: bool) -> Option<Kind> {
        self.page?;
        let list_age = self
            .last_list
            .map_or(Duration::MAX, |at| now.duration_since(at));
        let interval = if self.failures > 0 {
            Duration::from_secs(5 << (self.failures - 1).min(4))
        } else if self.dirty.is_some() {
            MIN_LIST
        } else if watching {
            RECONCILE
        } else {
            FALLBACK
        };
        if list_age >= interval
            && self
                .dirty
                .is_none_or(|at| now.duration_since(at) >= COALESCE)
        {
            return Some(Kind::List);
        }
        if selected
            && self.page == Some(Page::Environment)
            && self.dirty.is_none()
            && self.failures == 0
            && (self.detail_due
                || self
                    .last_detail
                    .is_some_and(|at| now.duration_since(at) >= DETAIL_AGE))
        {
            return Some(Kind::EnvironmentPeek);
        }
        None
    }
}

#[derive(Default)]
pub(super) struct Refresh {
    watch: Option<RegistryWatch>,
    schedule: Schedule,
    pending: Option<(Kind, u64)>,
    detail_generation: u64,
}

impl Refresh {
    pub(super) fn list_loaded(&mut self) {
        self.schedule.last_list = Some(Instant::now());
        self.schedule.dirty = None;
        self.schedule.failures = 0;
        if self.watch.is_none() {
            self.watch = RegistryWatch::open();
        }
    }

    pub(super) fn detail_requested(&mut self) {
        self.detail_generation += 1;
        self.schedule.last_detail = Some(Instant::now());
        self.schedule.detail_due = false;
    }

    pub(super) fn activity_changed(&mut self) {
        self.schedule.detail_due = true;
    }

    pub(super) fn list_stale(&self) -> bool {
        self.schedule.failures >= 2
    }
}

fn valid_list(value: &Value) -> bool {
    value.as_array().is_some_and(|rows| {
        rows.iter().all(|row| {
            ["id", "name", "base_path"]
                .iter()
                .all(|key| row[*key].as_str().is_some_and(|s| !s.is_empty()))
                && row["version"].is_u64()
        })
    })
}

fn matches_detail(value: &Value, id: Option<&str>, name: Option<&str>) -> bool {
    id.is_some()
        && name.is_some()
        && value["id"].as_str() == id
        && value["name"].as_str() == name
        && (value["deferred"] == true || value["features"].is_object())
}

impl Desktop {
    fn can_refresh_environments(&self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        self.status_valid
            && !self.exiting
            && !self.management_locked()
            && !self.target_ops.active()
            && self.environment_editor.is_none()
            && !self.vm.editing()
            && !self.unsaved.environment
            && !self.detail_requests.loading()
            && !self.residential_probe_checking
            && !window.has_active_dialog(cx)
    }

    pub(super) fn environment_refresh_tick(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let now = Instant::now();
        let page = (window.is_visible()
            && window.is_window_active()
            && matches!(self.page, Page::Environment | Page::Overview))
        .then_some(self.page);
        let refresh = &mut self.environment_refresh;
        refresh.schedule.enter(page, now);
        if page.is_none() || refresh.pending.is_some() {
            return;
        }
        if refresh.watch.as_ref().is_some_and(RegistryWatch::signaled) {
            // Coalesce imports that create a key and then populate its values.
            refresh.watch = None;
            refresh.schedule.dirty.get_or_insert(now);
        }
        let selected =
            !self.vm.selected && self.environment_selected.is_some() && self.selected.is_some();
        let Some(kind) = refresh.schedule.due(now, refresh.watch.is_some(), selected) else {
            return;
        };
        if !self.can_refresh_environments(window, cx) {
            return;
        }
        let refresh = &mut self.environment_refresh;
        let request = if kind == Kind::List {
            // Rearm before the snapshot. Changes during the request stay latched.
            if refresh.watch.is_none() {
                refresh.watch = RegistryWatch::open();
            }
            refresh.schedule.dirty = None;
            json!({"command":"list"})
        } else {
            refresh.schedule.detail_due = false;
            refresh.schedule.last_detail = Some(now);
            json!({"command":"environment_view","name":self.environment_selected,"wake":false})
        };
        // Use the ordinary worker pool without the foreground read lock, spinner
        // or notice. A busy pipe cannot accumulate a backlog of refresh jobs.
        if self
            .sender
            .send(Job {
                kind,
                epoch: self.epoch,
                request,
                create_residential: None,
            })
            .is_ok()
        {
            refresh.pending = Some((kind, refresh.detail_generation));
        } else if kind == Kind::List {
            refresh.schedule.list_failed(now);
        }
    }

    pub(super) fn accept_environment_refresh(
        &mut self,
        reply: Reply,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((kind, generation)) = self.environment_refresh.pending.take() else {
            return;
        };
        let current = reply.epoch == self.epoch
            && kind == reply.kind
            && generation == self.environment_refresh.detail_generation
            && self.can_refresh_environments(window, cx);
        if kind == Kind::List {
            let refresh = &mut self.environment_refresh;
            if !current {
                refresh.schedule.dirty.get_or_insert_with(Instant::now);
                return;
            }
            let stale = refresh.list_stale();
            let Some(Value::Array(rows)) = reply.result.ok().filter(valid_list) else {
                refresh.schedule.list_failed(Instant::now());
                if refresh.list_stale() != stale {
                    cx.notify();
                }
                return;
            };
            refresh.list_loaded();
            if rows != self.distributions {
                if let Some(id) = self.selected.as_deref() {
                    let selected = |row: &&Value| row["id"].as_str() == Some(id);
                    if rows.iter().find(selected) != self.distributions.iter().find(selected) {
                        refresh.schedule.detail_due = true;
                    }
                }
                self.distributions = rows;
                self.forget_missing_environment(window, cx);
                cx.notify();
            } else if stale {
                cx.notify();
            }
        } else if current
            && window.is_visible()
            && window.is_window_active()
            && self.page == Page::Environment
            && !self.vm.selected
            && let Ok(value) = reply.result
            && matches_detail(
                &value,
                self.selected.as_deref(),
                self.environment_selected.as_deref(),
            )
            && self.environment_detail.as_ref() != Some(&value)
        {
            self.accept_environment_detail(value, window, cx);
            cx.notify();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_registry_uses_only_the_safety_scan_and_changes_are_coalesced() {
        let start = Instant::now();
        let mut s = Schedule {
            last_list: Some(start),
            page: Some(Page::Environment),
            ..Default::default()
        };
        // Simulate two minutes of the desktop's 200 ms heartbeat.
        for tick in 1..600 {
            assert!(
                s.due(start + Duration::from_millis(tick * 200), true, false)
                    .is_none()
            );
        }
        assert_eq!(s.due(start + RECONCILE, true, false), Some(Kind::List));
        assert_eq!(s.due(start + FALLBACK, false, false), Some(Kind::List));
        s.dirty = Some(start);
        assert!(s.due(start + COALESCE, true, false).is_none());
        assert_eq!(s.due(start + MIN_LIST, true, false), Some(Kind::List));
        let change = start + Duration::from_secs(10);
        s.dirty = Some(change);
        assert!(s.due(change, true, false).is_none());
        assert_eq!(s.due(change + COALESCE, true, false), Some(Kind::List));
    }

    #[test]
    fn hidden_pages_and_unselected_environments_do_not_schedule_inspection() {
        let start = Instant::now();
        let mut s = Schedule {
            last_detail: Some(start),
            last_list: Some(start),
            ..Default::default()
        };
        let now = start + DETAIL_AGE;
        assert!(s.due(now, true, true).is_none());
        s.page = Some(Page::Overview);
        assert!(s.due(now, true, true).is_none());
        s.page = Some(Page::Environment);
        assert!(s.due(now, true, false).is_none());
        assert_eq!(s.due(now, true, true), Some(Kind::EnvironmentPeek));
        s.enter(None, now);
        s.enter(Some(Page::Environment), now);
        assert!(s.due(now, true, true).is_none());
        assert_eq!(s.due(now + COALESCE, true, true), Some(Kind::List));
    }

    #[test]
    fn failures_back_off_and_invalid_results_cannot_clear_or_replace_the_selection() {
        let now = Instant::now();
        let mut s = Schedule {
            page: Some(Page::Environment),
            detail_due: true,
            ..Default::default()
        };
        for delay in [5, 10, 20, 40, 80, 80] {
            s.list_failed(now);
            assert!(
                s.due(now + Duration::from_secs(delay - 1), true, true)
                    .is_none()
            );
            assert_eq!(
                s.due(now + Duration::from_secs(delay), true, true),
                Some(Kind::List)
            );
        }
        assert!(!valid_list(&Value::Null));
        assert!(!valid_list(&json!([{"name":"Test"}])));
        assert!(valid_list(&json!([])));
        let detail = json!({"id":"a", "name":"Test", "deferred":true});
        assert!(matches_detail(&detail, Some("a"), Some("Test")));
        assert!(!matches_detail(&detail, Some("b"), Some("Test")));
        assert!(!matches_detail(&detail, Some("a"), Some("Renamed")));
        assert!(!matches_detail(
            &json!({"id":"a", "name":"Test"}),
            Some("a"),
            Some("Test")
        ));
    }
}
