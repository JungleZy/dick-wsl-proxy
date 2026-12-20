//! Serialize changes under the Windows controller lock. A pending early guard
//! only authorizes cleanup of its exact system rules. Full activation and
//! cleanup use the independent owner journal.
use super::{Session, journal};
use crate::{
    host, kernel, lease,
    managed::Runtime,
    plan::Plan,
    transition::{self, Intent, Kind, Record, Stage},
};
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How long the recovery status reuses its look at a target. The desktop
/// asks for status every two seconds, and each look runs the guest
/// inspection; the protection round looks at most this often too.
const RECOVERY_LOOK_TTL: Duration = Duration::from_secs(30);

pub(crate) type Shutdown = fn(&str) -> Result<String, String>;

/// What the recovery status last saw of a target, and for which operation
/// generation and takeover.
pub(super) struct RecoveryLook {
    generation: u64,
    cookie: u32,
    target_id: String,
    at: Instant,
    evidence: Value,
    protected: bool,
}

/// Whether `p`'s target is running, found by its registry GUID: its name
/// may have changed since the takeover was recorded.
fn running(p: &Plan) -> Result<bool, String> {
    let current = host::distributions()?
        .into_iter()
        .find(|d| d.id.eq_ignore_ascii_case(&p.target.id))
        .ok_or("journal_distribution_no_longer_matches_registration")?;
    Ok(host::running_distributions()?
        .iter()
        .any(|name| name.eq_ignore_ascii_case(&current.name)))
}

fn registered(p: &Plan) -> Result<(), String> {
    // A WSL restart or storage move can refresh the display name/base path
    // while retaining the registry GUID. Guest-side stale-context checks still
    // decide whether any tagged rules are removable.
    if host::distributions()?
        .iter()
        .any(|d| d.id.eq_ignore_ascii_case(&p.target.id))
    {
        Ok(())
    } else {
        Err("journal_distribution_no_longer_matches_registration".into())
    }
}

/// Startup can only bind a fresh snapshot of the selected registration.
/// Recovery below still permits a rename or move of the original GUID.
fn check_start_target(scope: &str, p: &Plan) -> Result<(), String> {
    if transition::scope(&p.target.id)? != scope || !host::distributions()?.contains(&p.target) {
        return Err("startup_target_registration_changed".into());
    }
    Ok(())
}

pub(super) fn registration_present(p: &Plan) -> Result<bool, String> {
    Ok(host::distributions()?
        .iter()
        .any(|d| d.id.eq_ignore_ascii_case(&p.target.id)))
}

fn inspect(p: &Plan) -> Result<kernel::Ownership, String> {
    registered(p)?;
    kernel::inspect(p)
}

/// `old_restored` is written only after `retire` has verified the old plan is
/// gone. Rechecking an unregistered old distribution would turn that durable
/// proof into an unrecoverable stop failure.
fn verify_restored(p: &Plan) -> Result<(), String> {
    verify_restored_if(p, registration_present(p)?, verify_gone)
}

fn verify_restored_if(
    p: &Plan,
    registered: bool,
    verify: impl FnOnce(&Plan) -> Result<(), String>,
) -> Result<(), String> {
    if registered { verify(p) } else { Ok(()) }
}
pub(crate) fn verify_gone(p: &Plan) -> Result<(), String> {
    if !inspect(p)?.clean() || lease::alive(p)? {
        return Err("old_kernel_state_or_endpoint_still_owned".into());
    }
    Ok(())
}

/// Before activation a startup guard may be the only guest artifact. A
/// clean private table alone cannot prove its removal, and disarming alone
/// cannot prove a clean guest.
fn retire_prepared(
    scope: &str,
    p: &Plan,
    disarm: impl FnOnce(&Plan) -> Result<(), String>,
    verify: impl FnOnce(&Plan) -> Result<(), String>,
) -> Result<(), String> {
    if transition::scope(&p.target.id)? != scope {
        return Err("operation_owner_mismatch".into());
    }
    disarm(p)?;
    verify(p)
}

fn stage_owner(intent: &Intent) -> Option<&Plan> {
    match intent.stage {
        Stage::ReleasingOld => intent.old.as_ref(),
        Stage::OldRestored => None,
        Stage::EarlyOnly | Stage::StartingNew => intent.new.as_ref(),
    }
}

/// An early intent has no active journal, port lease or private tables.
/// Never apply its reduced cleanup path to a later takeover.
fn early_owner<'a>(
    scope: &str,
    record: &'a Record,
    has_owner: bool,
) -> Result<Option<&'a Plan>, String> {
    let Some(intent) = record
        .pending
        .as_ref()
        .filter(|i| i.stage == Stage::EarlyOnly)
    else {
        return Ok(None);
    };
    let p = intent.new.as_ref().ok_or("missing_new_owner")?;
    if has_owner || transition::scope(&p.target.id)? != scope {
        return Err("operation_owner_mismatch".into());
    }
    Ok(Some(p))
}

/// The scope's operation record, refused when `expected` names another
/// generation: each environment has its own (decision 40).
pub fn checked(scope: &str, expected: Option<u64>) -> Result<Record, String> {
    let current = transition::load(scope)?;
    if let Some(old) = expected
        && old != current.generation
    {
        return Err(format!(
            "stale_generation: expected {old}, current {}",
            current.generation
        ));
    }
    Ok(current)
}

impl Session {
    /// Run under the controller lock, before starting protection checks or
    /// accepting a new takeover. No guest calls, including for stopped distros.
    pub fn expire_previous_boot(&mut self, op: &Record) -> Result<Option<(String, u64)>, String> {
        if self.live.is_some() || op.active_boot.is_none() {
            return Ok(None);
        }
        let expired = transition::expire_previous_boot(&self.scope, op, |p| {
            Ok(registration_present(p)? && !lease::alive(p)?)
        })?;
        if let Some((name, _)) = &expired {
            self.last_target = Some(name.clone());
        }
        Ok(expired)
    }

    pub fn status(&self) -> Result<Value, String> {
        let op = transition::load(&self.scope)?;
        let owner = journal::load(&self.scope)?;
        let early = early_owner(&self.scope, &op, self.live.is_some() || owner.is_some())?;
        if self
            .live
            .as_ref()
            .is_some_and(|(l, _)| owner.as_ref() != Some(l))
        {
            return Err("journal_ownership_changed".into());
        }
        if let (Some(intent), Some(disk)) = (&op.pending, &owner)
            && stage_owner(intent) != Some(disk)
        {
            return Err("operation_owner_mismatch".into());
        }
        if op.pending.is_none() && (owner.is_none() || self.live.is_some()) {
            let mut s = self.settled_status()?;
            s["operation_generation"] = op.generation.into();
            return Ok(s);
        }
        // Read-only on process restart. Do not report `idle` for an interrupted gap,
        // take over a surviving worker, or silently finish an abandoned switch.
        let intent = op.pending.as_ref();
        let subject = owner
            .as_ref()
            .or_else(|| intent.and_then(stage_owner))
            .or_else(|| intent.and_then(|i| i.old.as_ref()));
        let mut protected_target = None;
        let target_registered = subject.and_then(|p| registration_present(p).ok());
        let evidence = subject.map(|p| {
            if early.is_some() {
                // Even a read-only guest probe can start PID 1. Until
                // promotion we have no proof of a working guest toolchain.
                return json!({"target":p.target.name,"unverified":"early_only"});
            }
            let (evidence, protected) = self.recovery_look(p, op.generation);
            if protected {
                protected_target = Some(&p.target.name);
            }
            evidence
        });
        Ok(
            json!({"phase":"recovery_required","operation_generation":op.generation,"active_target":protected_target,"recorded_target":subject.map(|p|&p.target.name),"config_generation":owner.as_ref().map(|p|p.cookie),"dns_managed":false,"pending":intent.map(|i|json!({"kind":i.kind,"stage":i.stage,"old":i.old.as_ref().map(|p|&p.target.name),"new":i.new.as_ref().map(|p|&p.target.name)})),"observation":evidence,"target_registered":target_registered,"issue":self.readiness.as_ref().and_then(|r|r.as_ref().err()),"protection_check":owner.as_ref().map(|p|self.recovery_block_view(p))}),
        )
    }
    /// The recovery status's look at `p`'s target, and whether its rules
    /// still stand. Reused for `RECOVERY_LOOK_TTL` while the operation
    /// generation and takeover stay the same. Like the protection round, it
    /// never starts a stopped target just to look inside it.
    fn recovery_look(&self, p: &Plan, generation: u64) -> (Value, bool) {
        let mut cached = self
            .recovery_look
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(look) = cached.as_ref()
            && look.generation == generation
            && look.cookie == p.cookie
            && look.target_id == p.target.id
            && look.at.elapsed() < RECOVERY_LOOK_TTL
        {
            return (look.evidence.clone(), look.protected);
        }
        let unverified =
            |error: String| (json!({"target":p.target.name,"unverified":error}), false);
        let (evidence, protected) = match running(p) {
            Ok(true) => match inspect(p).and_then(|k| Ok((k, lease::alive(p)?))) {
                Ok((k, custodian)) => {
                    let protected = k.identity_matches && k.rules_present;
                    (
                        json!({"target":p.target.name,"kernel":k,"custodian":custodian}),
                        protected,
                    )
                }
                Err(error) => unverified(error),
            },
            Ok(false) => unverified("target_not_running".into()),
            Err(error) => unverified(error),
        };
        *cached = Some(RecoveryLook {
            generation,
            cookie: p.cookie,
            target_id: p.target.id.clone(),
            at: Instant::now(),
            evidence: evidence.clone(),
            protected,
        });
        (evidence, protected)
    }

    pub fn switch_source(&self, expected: u64) -> Result<(&Plan, &Runtime), String> {
        let current = checked(&self.scope, Some(expected))?;
        if current.pending.is_some() {
            return Err("operation_pending: explicit recovery required".into());
        }
        let (p, ingress) = self.live.as_ref().ok_or("requires_live_managed_owner")?;
        let runtime = self
            .runtime
            .as_deref()
            .ok_or("requires_live_managed_owner")?;
        if journal::load(&self.scope)?.as_ref() != Some(p)
            || !self.readiness.as_ref().is_some_and(Result::is_ok)
        {
            return Err("active_owner_unverified".into());
        }
        ingress.health()?;
        if !lease::alive(p)? || !inspect(p)?.rules_complete {
            return Err("active_kernel_or_listener_unverified".into());
        }
        Ok((p, runtime))
    }
    /// Persist the authority to disarm a startup guard before touching the
    /// guest. No active journal or install grant spans the timezone restart.
    pub(crate) fn begin_prepared(&self, p: &Plan, expected: Option<u64>) -> Result<Record, String> {
        let current = checked(&self.scope, expected)?;
        if current.pending.is_some()
            || current.active_boot.is_some()
            || self.live.is_some()
            || journal::load(&self.scope)?.is_some()
        {
            return Err("recover_or_stop_existing_target_first".into());
        }
        if p.system_dns.is_none() {
            return Err("policy_mode_mismatch".into());
        }
        check_start_target(&self.scope, p)?;
        transition::begin_early(&self.scope, &current, p)
    }

    pub(crate) fn start_prepared(
        &mut self,
        p: Plan,
        runtime: Arc<Runtime>,
        record: &Record,
    ) -> Result<(), String> {
        if self.live.is_some() || journal::load(&self.scope)?.is_some() {
            return Err("recover_or_stop_existing_target_first".into());
        }
        check_start_target(&self.scope, &p)?;
        let refreshed = transition::refresh_start(&self.scope, record, &p)?;
        // A failed precheck or bind can still leave the startup guard in
        // place. Only explicit recovery may retire that pending intent.
        let window = kernel::precheck(&p)?;
        self.activate(p, Some(runtime), window)?;
        transition::commit_start(&self.scope, &refreshed)?;
        Ok(())
    }

    /// Explicit operator release of a takeover whose target distribution is no
    /// longer registered, so no guest exists to restore or inspect. Frees this
    /// instance's Windows ports and recovery records only. Rules it installed
    /// may remain inside a still-running WSL VM until the next `wsl --shutdown`.
    pub fn abandon(&mut self, expected: Option<u64>) -> Result<Value, String> {
        let record = checked(&self.scope, expected)?;
        let owner = journal::load(&self.scope)?;
        let early = early_owner(&self.scope, &record, self.live.is_some() || owner.is_some())?;
        let Some(plan) = owner
            .clone()
            .or_else(|| record.pending.as_ref().and_then(stage_owner).cloned())
        else {
            return Err("abandon_nothing_recorded: use stop".into());
        };
        // Only a successful registry read without this GUID proves it gone;
        // an unreadable registry is no evidence and refuses.
        if registration_present(&plan)? {
            return Err("abandon_requires_unregistered_target: use stop".into());
        }
        if let Some((live, ingress)) = &mut self.live {
            if *live != plan {
                return Err("journal_ownership_changed".into());
            }
            // An earlier forwarding failure is no reason to keep the ports.
            self.watch.stop_links();
            let _ = ingress.stop();
        }
        if early.is_none() {
            lease::release(&plan)?;
        }
        if owner.is_some() {
            journal::forget(&plan)?;
        }
        if record.pending.is_some() || record.active_boot.is_some() {
            transition::abandon(&self.scope, &record)?;
        }
        self.live = None;
        self.readiness = None;
        self.runtime = None;
        self.recent_exit = None;
        self.watch = super::Watch::default();
        Ok(json!({"abandoned":plan.target.name,"next":"run wsl --shutdown before the next start"}))
    }

    /// The cookie of the takeover this environment's records name, if any.
    pub(crate) fn recorded_cookie(&self) -> Result<Option<u32>, String> {
        let record = transition::load(&self.scope)?;
        let owner = journal::load(&self.scope)?;
        if early_owner(&self.scope, &record, self.live.is_some() || owner.is_some())?.is_some() {
            // An unregistered early-only target has no private tables to
            // delete from a sibling distribution.
            return Ok(None);
        }
        Ok(owner
            .or_else(|| record.pending.as_ref().and_then(stage_owner).cloned())
            .map(|plan| plan.cookie))
    }

    pub fn stop(&mut self, shutdown: Option<Shutdown>) -> Result<(), String> {
        let mut record = checked(&self.scope, None)?;
        let retry = record.pending.is_some();
        if record.pending.is_none() {
            let Some(p) = journal::load(&self.scope)? else {
                return if self.live.is_none() {
                    Ok(())
                } else {
                    Err("missing_active_journal".into())
                };
            };
            record = transition::begin(&self.scope, &record, Kind::Stop, Some(&p), None)?;
        }
        let pending = record.pending.as_ref().ok_or("missing_operation")?;
        if pending.stage == Stage::EarlyOnly {
            let has_owner = self.live.is_some() || journal::load(&self.scope)?.is_some();
            let p = early_owner(&self.scope, &record, has_owner)?.ok_or("missing_new_owner")?;
            // Installation may have failed because a match is unavailable.
            // No guest cleanup is required. Terminate under whatever rules
            // were installed instead of requiring the failed match again.
            if let Some(shutdown) = shutdown {
                shutdown(&self.scope).map_err(|e| format!("early_termination_failed: {e}"))?;
            }
            kernel::early::disarm(p)?;
            transition::finish(&self.scope, &record)?;
            return Ok(());
        }
        // Persist the operation before touching either network family. Keep
        // the workload blocked across guest teardown, verification and WSL
        // termination. On a retry OldRestored can still own this seal.
        let owner = stage_owner(pending).or(pending.old.as_ref());
        let seal = if let Some(p) = owner
            && p.system_dns.is_some()
            && (shutdown.is_some() || retry)
            && registration_present(p)?
        {
            if transition::scope(&p.target.id)? != self.scope {
                return Err("operation_owner_mismatch".into());
            }
            Some(kernel::early::StopGuard::arm(p)?)
        } else {
            None
        };
        match pending.stage {
            Stage::EarlyOnly => unreachable!("handled before arming the stop guard"),
            Stage::ReleasingOld => {
                self.retire(pending.old.as_ref().ok_or("missing_old_owner")?)?;
                record = transition::advance(&self.scope, &record, Stage::OldRestored)?;
            }
            Stage::OldRestored => {
                if self.live.is_some() || journal::load(&self.scope)?.is_some() {
                    return Err("unexpected_owner_in_restored_gap".into());
                }
                verify_restored(pending.old.as_ref().ok_or("missing_old_owner")?)?;
            }
            Stage::StartingNew => {
                if let Some(old) = &pending.old {
                    verify_restored(old)?;
                }
                let p = pending.new.as_ref().ok_or("missing_new_owner")?;
                if pending.kind == Kind::Start
                    && p.system_dns.is_some()
                    && self.live.is_none()
                    && journal::load(&self.scope)?.is_none()
                {
                    registered(p)?;
                    retire_prepared(&self.scope, p, kernel::disarm_startup, verify_gone)?;
                } else {
                    self.retire(p)?;
                }
            }
        }
        if let Some(seal) = seal {
            if let Some(shutdown) = shutdown {
                shutdown(&self.scope).map_err(|e| format!("stop_guard_termination_failed: {e}"))?;
            }
            seal.disarm()?;
        }
        transition::finish(&self.scope, &record)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, SocketAddrV4};

    fn plan() -> Plan {
        Plan {
            target: host::Distro {
                id: "{01234567-89ab-cdef-0123-456789abcdef}".into(),
                name: "old".into(),
                base_path: "C:\\old".into(),
                version: 2,
            },
            cgroup_ns: "cgroup:[1]".into(),
            cgroup_root: "1:1".into(),
            boot_id: "01234567-89ab-cdef-0123-456789abcdef".into(),
            guest: Ipv4Addr::new(172, 28, 1, 2),
            ingress: SocketAddrV4::new(Ipv4Addr::new(172, 28, 1, 1), 43531),
            origins: Vec::new(),
            cookie: 1,
            system_dns: Some(Ipv4Addr::new(10, 0, 0, 1)),
            ipv6: None,
        }
    }

    #[test]
    fn early_cleanup_is_limited_to_its_own_pending_stage_and_scope() {
        let p = plan();
        let scope = transition::scope(&p.target.id).unwrap();
        let mut record = Record {
            generation: 1,
            pending: Some(Intent {
                kind: Kind::Start,
                stage: Stage::EarlyOnly,
                old: None,
                new: Some(p.clone()),
            }),
            active_boot: None,
        };
        assert_eq!(early_owner(&scope, &record, false).unwrap(), Some(&p));
        assert!(early_owner("other", &record, false).is_err());
        assert!(early_owner(&scope, &record, true).is_err());
        record.pending.as_mut().unwrap().stage = Stage::StartingNew;
        assert!(early_owner(&scope, &record, false).unwrap().is_none());
        assert!(early_owner(&scope, &record, true).unwrap().is_none());
    }

    #[test]
    fn pending_start_requires_both_guard_removal_and_proof_of_cleanup() {
        let p = plan();
        let scope = transition::scope(&p.target.id).unwrap();
        let unexpected = |_: &Plan| -> Result<(), String> { panic!("unexpected guest call") };
        assert_eq!(
            retire_prepared("other", &p, unexpected, unexpected).unwrap_err(),
            "operation_owner_mismatch"
        );
        assert_eq!(
            retire_prepared(&scope, &p, |_| Err("guard".into()), unexpected).unwrap_err(),
            "guard"
        );
        assert_eq!(
            retire_prepared(&scope, &p, |_| Ok(()), |_| Err("lease".into())).unwrap_err(),
            "lease"
        );
        retire_prepared(&scope, &p, |_| Ok(()), |_| Ok(())).unwrap();
    }

    #[test]
    fn the_recovery_status_reuses_its_look_until_it_expires_or_the_takeover_changes() {
        let session = Session::default();
        let plan = plan();
        let seeded = json!({"seeded":true});
        let seed = |generation, at| {
            *session.recovery_look.lock().unwrap() = Some(RecoveryLook {
                generation,
                cookie: plan.cookie,
                target_id: plan.target.id.clone(),
                at,
                evidence: seeded.clone(),
                protected: true,
            });
        };
        seed(7, Instant::now());
        assert_eq!(session.recovery_look(&plan, 7), (seeded.clone(), true));
        // Another generation, takeover or an expired look looks again; the
        // fixture's target is not registered, so that look is unverified.
        assert_ne!(session.recovery_look(&plan, 8).0, seeded);
        seed(7, Instant::now());
        let mut other = plan.clone();
        other.cookie = 2;
        assert_ne!(session.recovery_look(&other, 7).0, seeded);
        if let Some(old) = Instant::now().checked_sub(RECOVERY_LOOK_TTL) {
            seed(7, old);
            let (evidence, protected) = session.recovery_look(&plan, 7);
            assert_ne!(evidence, seeded);
            assert!(!protected);
        }
    }

    #[test]
    fn restored_old_plan_does_not_require_a_deleted_registration() {
        let mut called = false;
        let result = verify_restored_if(&plan(), false, |_| {
            called = true;
            Err("should not inspect an unregistered old target".into())
        });
        assert!(result.is_ok());
        assert!(!called);
    }
}
