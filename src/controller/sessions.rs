//! Session state and command serialization are local to a distribution's
//! GUID. The registry lock only protects handle lookup and insertion.

use super::Session;
use crate::{kernel, plan::Plan, transition};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::net::SocketAddrV4;
use std::sync::{Arc, Mutex, MutexGuard, RwLock, TryLockError};

#[derive(Default)]
pub struct Controller {
    pub(crate) sessions: Sessions,
    pub(crate) commands: RwLock<()>,
    pub(crate) docker_start: Mutex<()>,
}

/// Never wait for a session while holding the registry mutex.
#[derive(Clone, Default)]
pub(crate) struct Sessions(Arc<Mutex<BTreeMap<String, SessionHandle>>>);

#[derive(Clone)]
pub(crate) struct SessionHandle {
    state: Arc<Mutex<Session>>,
    observation: Arc<Mutex<()>>,
    pub(crate) command: Arc<Mutex<()>>,
    previous: Arc<Mutex<Option<Value>>>,
}

impl SessionHandle {
    // A worker already scheduled before stop must never launch a stale
    // guest inspection after teardown. Serialize just this environment's
    // slow observation with stop, keeping ordinary status reads responsive.
    pub(crate) fn observation(&self) -> MutexGuard<'_, ()> {
        self.observation.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn stop(&self, shutdown: Option<super::lifecycle::Shutdown>) -> Result<(), String> {
        let _observation = self.observation();
        self.lock().stop(shutdown)
    }

    pub(crate) fn lock(&self) -> MutexGuard<'_, Session> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn try_lock(&self) -> Option<MutexGuard<'_, Session>> {
        match self.state.try_lock() {
            Ok(session) => Some(session),
            Err(TryLockError::WouldBlock) => None,
            Err(TryLockError::Poisoned(e)) => Some(e.into_inner()),
        }
    }
    fn report(&self, scope: &str, session: &Session) -> Result<Value, String> {
        let mut status = session.status()?;
        status["scope"] = json!(scope);
        *self.previous.lock().unwrap_or_else(|e| e.into_inner()) = Some(status.clone());
        Ok(status)
    }

    fn snapshot(&self, scope: &str) -> Result<Value, String> {
        if let Some(session) = self.try_lock() {
            let mut view = self.report(scope, &session)?;
            // The command can outlive the state change, e.g. wsl --terminate
            // after restoring direct networking. Never wait in reverse order.
            if matches!(self.command.try_lock(), Err(TryLockError::WouldBlock)) {
                view["operation_in_progress"] = true.into();
            }
            return Ok(view);
        }
        // Never inspect a half-written transition or report a busy scope as
        // idle. Clients keep the last confirmed generation until completion.
        let previous = self.previous.lock().unwrap_or_else(|e| e.into_inner());
        let mut view = previous.clone().unwrap_or_else(|| {
            json!({
                "scope":scope, "phase":"busy", "operation_generation":0
            })
        });
        view["operation_in_progress"] = true.into();
        if view["phase"] == "idle" {
            view["phase"] = "busy".into();
        }
        Ok(view)
    }
}

impl Sessions {
    pub(crate) fn snapshot(&self) -> BTreeMap<String, SessionHandle> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub(crate) fn session(&self, scope: &str) -> SessionHandle {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(scope.to_owned())
            .or_insert_with(|| SessionHandle {
                state: Arc::new(Mutex::new(Session::new(scope))),
                observation: Arc::default(),
                command: Arc::default(),
                previous: Arc::default(),
            })
            .clone()
    }

    fn live(&self, scope: &str) -> bool {
        let handle = self
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(scope)
            .cloned();
        handle.is_some_and(|h| h.lock().live.is_some())
    }
}

impl Session {
    pub(crate) fn new(scope: &str) -> Self {
        Self {
            scope: scope.to_owned(),
            ..Self::default()
        }
    }
}

impl Controller {
    /// The session of `scope`, created empty on first use.
    pub(crate) fn session(&self, scope: &str) -> SessionHandle {
        self.sessions.session(scope)
    }

    /// Every scope with a session in memory or records on disk.
    fn scopes(&self) -> Result<Vec<String>, String> {
        let mut scopes = transition::scopes()?;
        for scope in self.sessions.snapshot().keys() {
            if !scopes.contains(scope) {
                scopes.push(scope.clone());
            }
        }
        scopes.sort();
        Ok(scopes)
    }

    /// `{"sessions": [...]}`: each environment's status as one takeover used
    /// to report it, plus its `scope`. An absent scope is idle at generation
    /// zero. A busy scope can carry the last confirmed snapshot.
    pub fn status(&self) -> Result<Value, String> {
        let mut sessions = Vec::new();
        for scope in self.scopes()? {
            sessions.push(self.session(&scope).snapshot(&scope)?);
        }
        let mut status = json!({});
        status["sessions"] = Value::Array(sessions);
        Ok(status)
    }

    /// One environment's status, with its `scope`.
    pub fn session_status(&self, scope: &str) -> Result<Value, String> {
        let handle = self.session(scope);
        handle.report(scope, &handle.lock())
    }

    /// Whether any environment is not idle: a takeover live, recorded, or in
    /// the middle of an operation.
    pub fn any_owned(&self) -> Result<bool, String> {
        if self
            .sessions
            .snapshot()
            .values()
            .any(|session| session.lock().live.is_some())
        {
            return Ok(true);
        }
        for scope in transition::scopes()? {
            if super::journal::load(&scope)?.is_some()
                || transition::load(&scope)?.pending.is_some()
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Whether the environment `distro_id` is not idle.
    pub fn owned(&self, distro_id: &str) -> Result<bool, String> {
        let scope = transition::scope(distro_id)?;
        Ok(self.sessions.live(&scope)
            || super::journal::load(&scope)?.is_some()
            || transition::load(&scope)?.pending.is_some())
    }

    pub fn live_ingress(&self, scope: &str) -> Option<SocketAddrV4> {
        self.session(scope)
            .lock()
            .live
            .as_ref()
            .map(|(plan, _)| plan.ingress)
    }

    /// The scopes of the takeovers this process runs.
    pub fn live_scopes(&self) -> Vec<String> {
        self.sessions
            .snapshot()
            .iter()
            .filter(|(_, session)| session.lock().live.is_some())
            .map(|(scope, _)| scope.clone())
            .collect()
    }

    /// The scopes of every environment that is not idle, for a stop of all.
    pub fn owned_scopes(&self) -> Result<Vec<String>, String> {
        let mut owned = Vec::new();
        for scope in self.scopes()? {
            if self.sessions.live(&scope)
                || super::journal::load(&scope)?.is_some()
                || transition::load(&scope)?.pending.is_some()
            {
                owned.push(scope);
            }
        }
        Ok(owned)
    }

    /// The one environment that is not idle, for commands that name none.
    pub fn sole_owned(&self) -> Result<String, String> {
        let mut owned = self.owned_scopes()?;
        match owned.len() {
            1 => Ok(owned.remove(0)),
            0 => Err("no_takeover".into()),
            _ => Err("target_required: several environments are taken over".into()),
        }
    }

    /// The live takeovers other than `scope`'s, for clean-up from their
    /// distribution (decision 41).
    pub(crate) fn other_live(&self, scope: &str) -> Vec<Plan> {
        self.sessions
            .snapshot()
            .iter()
            .filter(|(key, _)| key.as_str() != scope)
            .filter_map(|(_, session)| session.lock().live.as_ref().map(|(plan, _)| plan.clone()))
            .collect()
    }

    /// Releases the takeover of `scope`, whose distribution was unregistered,
    /// then deletes its private tables from another environment that is
    /// still taken over (decision 41). With none, the tables stay until the
    /// next `wsl --shutdown`, which then cuts no other takeover.
    pub fn abandon(&self, scope: &str, expected: Option<u64>) -> Result<Value, String> {
        let (cookie, mut result) = {
            let handle = self.session(scope);
            let mut session = handle.lock();
            (session.recorded_cookie()?, session.abandon(expected)?)
        };
        let others = self.other_live(scope);
        let Some(cookie) = cookie else {
            return Ok(result);
        };
        if others.is_empty() {
            return Ok(result);
        }
        let mut errors = Vec::new();
        for other in &others {
            match kernel::drop_instance(other, cookie) {
                Ok(_) => {
                    result["next"] = json!("tables_removed");
                    return Ok(result);
                }
                Err(error) => errors.push(error),
            }
        }
        result["next"] = json!("tables_left");
        result["cleanup_error"] = json!(errors.join("; "));
        Ok(result)
    }

    /// The name of another live takeover that covers Docker networks, if any
    /// (decision 40: at most one environment taken over runs Docker).
    pub fn other_with_containers(&self, distro_id: &str, wait: bool) -> Option<String> {
        let scope = transition::scope(distro_id).ok()?;
        self.sessions
            .snapshot()
            .iter()
            .filter(|(key, _)| key.as_str() != scope)
            .find_map(|(_, session)| {
                if wait {
                    session.lock().container_target()
                } else {
                    session.try_lock()?.container_target()
                }
            })
    }

    /// The scope a request names by `distro_id`, or the only taken-over one.
    pub fn resolve(&self, distro_id: Option<&str>) -> Result<String, String> {
        match distro_id {
            Some(id) => transition::scope(id),
            None => self.sole_owned(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_of_a_busy_session_does_not_read_an_uncommitted_journal() {
        let controller = Controller::default();
        let handle = controller.session("fixture");
        let _held = handle.lock();
        let first = handle.snapshot("fixture").unwrap();
        assert_eq!(first["phase"], "busy");
        assert_eq!(first["operation_in_progress"], true);
        *handle.previous.lock().unwrap() = Some(json!({
            "scope":"fixture", "phase":"forwarding_managed", "operation_generation":42
        }));
        let last = handle.snapshot("fixture").unwrap();
        assert_eq!(last["operation_generation"], 42);
        assert_eq!(last["operation_in_progress"], true);
        assert!(
            handle
                .previous
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .get("operation_in_progress")
                .is_none()
        );
    }
}
