// Transition state-machine tests.
use super::*;
use crate::host::Distro;
use std::net::{Ipv4Addr, SocketAddrV4};

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "wsl-proxy-transition-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn journal(&self) -> PathBuf {
        self.0.join(format!(
            "{FILE_PREFIX}00000000-0000-0000-0000-000000000001.json"
        ))
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn plan(cookie: u32) -> Plan {
    Plan {
        target: Distro {
            id: format!("{{00000000-0000-0000-0000-{cookie:012x}}}"),
            name: "TransitionFixture".into(),
            base_path: r"D:\WSL\TransitionFixture".into(),
            version: 2,
        },
        cgroup_ns: "cgroup:[100]".into(),
        cgroup_root: "1:2".into(),
        boot_id: "00000000-0000-0000-0000-000000000001".into(),
        guest: Ipv4Addr::new(172, 20, 0, 2),
        ingress: SocketAddrV4::new(Ipv4Addr::new(172, 20, 0, 1), 1080),
        origins: vec![SocketAddrV4::new(Ipv4Addr::new(172, 20, 0, 2), 18080)],
        cookie,
        system_dns: None,
        ipv6: None,
    }
}

fn start(path: &Path) -> Record {
    begin_at(
        path,
        &load_at(path).unwrap(),
        Kind::Start,
        None,
        Some(&plan(1)),
    )
    .unwrap()
}

const TARGET: &str = "00000000-0000-0000-0000-000000000001";

fn save_owner(dir: &TempDir, owner: &Plan) {
    let scope = scope(&owner.target.id).unwrap();
    let path = dir.0.join(format!("m1-active-{scope}.json"));
    fs::write(path, serde_json::to_vec(owner).unwrap()).unwrap();
}

#[test]
fn a_windows_reboot_preserves_the_persistent_managed_guard_owner() {
    let dir = TempDir::new();
    let path = dir.journal();
    let mut p = plan(1);
    p.origins.clear();
    p.system_dns = Some("10.0.0.1".parse().unwrap());
    let pending = begin_at(&path, &load_at(&path).unwrap(), Kind::Start, None, Some(&p)).unwrap();
    save_owner(&dir, &p);
    let active = commit_start_at(&path, &pending, NonZeroU32::new(41)).unwrap();
    assert_eq!(
        expire_in(&dir.0, TARGET, &active, NonZeroU32::new(42), |_| Ok(true)).unwrap(),
        None
    );
    assert_eq!(
        crate::controller::journal::load_in(&dir.0, TARGET).unwrap(),
        Some(p)
    );
    assert_eq!(load_at(&path).unwrap(), active);
}

#[test]
fn a_later_windows_boot_retires_only_the_completed_takeover_and_allows_restart() {
    use crate::controller::journal::load_in;
    let dir = TempDir::new();
    let path = dir.journal();
    let pending = start(&path);
    save_owner(&dir, &plan(1));
    save_owner(&dir, &plan(2));
    let boot = NonZeroU32::new(41);
    let later = NonZeroU32::new(42);
    let active = commit_start_at(&path, &pending, boot).unwrap();
    assert_eq!(load_at(&path).unwrap(), active);
    assert_eq!(commit_start_at(&path, &pending, boot).unwrap(), active);

    let expired = expire_in(&dir.0, TARGET, &active, later, |_| Ok(true)).unwrap();
    assert_eq!(expired, Some((plan(1).target.name, 2)));
    assert_eq!(load_in(&dir.0, TARGET).unwrap(), None);
    let other = scope(&plan(2).target.id).unwrap();
    assert_eq!(load_in(&dir.0, &other).unwrap(), Some(plan(2)));
    let idle = load_at(&path).unwrap();
    assert_eq!(
        idle,
        Record {
            generation: 2,
            ..Record::default()
        }
    );
    assert_eq!(
        expire_in(&dir.0, TARGET, &idle, later, |_| panic!("idle")).unwrap(),
        None
    );
    assert_eq!(start(&path).generation, 3);
}

#[test]
fn uncertain_boot_or_ownership_preserves_the_recovery_records() {
    let dir = TempDir::new();
    let path = dir.journal();
    let pending = start(&path);
    save_owner(&dir, &plan(1));
    let boot = NonZeroU32::new(41);
    let later = NonZeroU32::new(42);
    let active = commit_start_at(&path, &pending, boot).unwrap();
    let legacy: Record = serde_json::from_str(r#"{"generation":1,"pending":null}"#).unwrap();
    let unchanged = |record, current| {
        assert_eq!(
            expire_in(&dir.0, TARGET, record, current, |_| panic!(
                "no boot evidence"
            ))
            .unwrap(),
            None
        );
        assert_eq!(load_at(&path).unwrap(), active);
    };
    unchanged(&pending, later);
    unchanged(&legacy, later);
    unchanged(&active, None);
    unchanged(&active, boot);
    unchanged(&active, NonZeroU32::new(40));
    for evidence in [Ok(false), Err("lease_open_event".to_owned())] {
        assert_eq!(
            expire_in(&dir.0, TARGET, &active, later, |_| evidence.clone()),
            evidence.map(|_| None)
        );
        assert_eq!(load_at(&path).unwrap(), active);
    }
    let other = Plan {
        cookie: 2,
        ..plan(1)
    };
    save_owner(&dir, &other);
    unchanged(&active, later);
    assert_eq!(
        crate::controller::journal::load_in(&dir.0, TARGET).unwrap(),
        Some(other)
    );
}

#[test]
fn failed_reboot_cleanup_keeps_the_changed_journal_and_rejects_a_stale_retry() {
    let dir = TempDir::new();
    let path = dir.journal();
    save_owner(&dir, &plan(1));
    let active = commit_start_at(&path, &start(&path), NonZeroU32::new(1)).unwrap();
    let boot = NonZeroU32::new(2);
    let changed = Plan {
        cgroup_root: "1:3".into(),
        ..plan(1)
    };
    let attempt = || {
        expire_in(&dir.0, TARGET, &active, boot, |_| {
            save_owner(&dir, &changed);
            Ok(true)
        })
    };
    assert_eq!(attempt().unwrap_err(), "journal_ownership_changed");
    let interrupted = load_at(&path).unwrap();
    assert_eq!(
        interrupted.pending.as_ref().unwrap().stage,
        Stage::ReleasingOld
    );
    assert_eq!(interrupted.active_boot, None);
    assert_eq!(attempt().unwrap_err(), "transition_stale_record");
    assert_eq!(load_at(&path).unwrap(), interrupted);
    assert_eq!(
        crate::controller::journal::load_in(&dir.0, TARGET).unwrap(),
        Some(changed)
    );
}

#[test]
fn recovery_rules_in_a_new_or_unknown_boot_cannot_be_forgotten_on_retry() {
    for current in [None, NonZeroU32::new(42)] {
        let dir = TempDir::new();
        let path = dir.journal();
        save_owner(&dir, &plan(1));
        let boot = NonZeroU32::new(41);
        let active = commit_start_at(&path, &start(&path), boot).unwrap();
        before_recovery_block_at(&path, boot).unwrap();
        assert_eq!(load_at(&path).unwrap(), active);
        before_recovery_block_at(&path, current).unwrap();
        let record = load_at(&path).unwrap();
        assert_eq!(record.generation, active.generation);
        assert_eq!(record.active_boot, None);
        assert_eq!(
            expire_in(&dir.0, TARGET, &record, NonZeroU32::new(42), |_| Ok(true)).unwrap(),
            None
        );
    }
}

#[test]
fn legacy_absence_and_bootstrap_are_durable_idle_then_pending() {
    let dir = TempDir::new();
    let path = dir.0.join("new-state-directory").join(format!(
        "{FILE_PREFIX}00000000-0000-0000-0000-000000000001.json"
    ));
    assert_eq!(load_at(&path).unwrap(), Record::default());
    assert_eq!(
        finish_at(&path, &Record::default()).unwrap(),
        Record::default()
    );
    assert!(!path.exists());
    let next = start(&path);
    assert_eq!(next.generation, 1);
    assert_eq!(load_at(&path).unwrap(), next);
    assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);
}

#[test]
fn stale_generation_and_pending_intent_cannot_be_overwritten() {
    let dir = TempDir::new();
    let path = dir.journal();
    let initial = load_at(&path).unwrap();
    let pending = start(&path);
    assert_eq!(
        begin_at(&path, &initial, Kind::Start, None, Some(&plan(2))).unwrap_err(),
        "transition_stale_record"
    );
    let same_generation_idle = Record {
        generation: pending.generation,
        active_boot: None,
        pending: None,
    };
    assert_eq!(
        begin_at(
            &path,
            &same_generation_idle,
            Kind::Start,
            None,
            Some(&plan(2))
        )
        .unwrap_err(),
        "transition_stale_record"
    );
    assert_eq!(
        begin_at(&path, &pending, Kind::Start, None, Some(&plan(2))).unwrap_err(),
        "transition_pending_intent"
    );
    let idle = finish_at(&path, &pending).unwrap();
    let newer = begin_at(&path, &idle, Kind::Start, None, Some(&plan(2))).unwrap();
    assert_eq!(
        finish_at(&path, &pending).unwrap_err(),
        "transition_stale_record"
    );
    assert_eq!(load_at(&path).unwrap(), newer);
}

#[test]
fn switch_preserves_the_old_restored_gap_and_rejects_duplicate_stages() {
    let dir = TempDir::new();
    let path = dir.journal();
    let releasing = begin_at(
        &path,
        &Record::default(),
        Kind::Switch,
        Some(&plan(1)),
        Some(&plan(2)),
    )
    .unwrap();
    assert!(advance_at(&path, &releasing, Stage::StartingNew).is_err());
    assert_eq!(
        finish_at(&path, &releasing).unwrap_err(),
        "transition_old_not_restored"
    );
    let gap = advance_at(&path, &releasing, Stage::OldRestored).unwrap();
    assert_eq!(load_at(&path).unwrap(), gap);
    assert_eq!(gap.pending.as_ref().unwrap().old, Some(plan(1)));
    assert_eq!(gap.pending.as_ref().unwrap().new, Some(plan(2)));
    assert_eq!(
        advance_at(&path, &releasing, Stage::OldRestored).unwrap_err(),
        "transition_stale_record"
    );
    assert!(advance_at(&path, &gap, Stage::OldRestored).is_err());
    let starting = advance_at(&path, &gap, Stage::StartingNew).unwrap();
    assert!(advance_at(&path, &starting, Stage::OldRestored).is_err());
    assert_eq!(load_at(&path).unwrap(), starting);
    assert_eq!(
        finish_at(&path, &gap).unwrap_err(),
        "transition_stale_record"
    );
    assert_eq!(finish_at(&path, &starting).unwrap().generation, 1);
}

#[test]
fn stop_and_cancelled_switch_finish_only_after_old_restored() {
    for kind in [Kind::Stop, Kind::Switch] {
        let dir = TempDir::new();
        let path = dir.journal();
        let new = plan(2);
        let releasing = begin_at(
            &path,
            &Record::default(),
            kind,
            Some(&plan(1)),
            (kind == Kind::Switch).then_some(&new),
        )
        .unwrap();
        let restored = advance_at(&path, &releasing, Stage::OldRestored).unwrap();
        if kind == Kind::Stop {
            assert!(advance_at(&path, &restored, Stage::StartingNew).is_err());
        }
        assert!(finish_at(&path, &restored).unwrap().pending.is_none());
    }
}

#[test]
fn finish_is_idempotent_and_generation_increments_only_at_begin() {
    let dir = TempDir::new();
    let path = dir.journal();
    let pending = start(&path);
    let idle = finish_at(&path, &pending).unwrap();
    assert_eq!(finish_at(&path, &pending).unwrap(), idle);
    assert_eq!(finish_at(&path, &idle).unwrap(), idle);
    let next = begin_at(&path, &idle, Kind::Start, None, Some(&plan(2))).unwrap();
    assert_eq!(next.generation, 2);
    assert_eq!(
        begin_at(&path, &idle, Kind::Start, None, Some(&plan(2))).unwrap_err(),
        "transition_stale_record"
    );
    assert_eq!(load_at(&path).unwrap(), next);
}

#[test]
fn generation_overflow_does_not_change_disk() {
    let dir = TempDir::new();
    let path = dir.journal();
    let exhausted = Record {
        generation: u64::MAX,
        active_boot: None,
        pending: None,
    };
    fs::write(&path, serde_json::to_vec(&exhausted).unwrap()).unwrap();
    assert_eq!(
        begin_at(&path, &exhausted, Kind::Start, None, Some(&plan(1))).unwrap_err(),
        "transition_generation_exhausted"
    );
    assert_eq!(load_at(&path).unwrap(), exhausted);
}

#[test]
fn corrupt_incomplete_and_invalid_states_are_refused() {
    let dir = TempDir::new();
    let path = dir.journal();
    for bytes in [
        "",
        "{",
        "{}",
        r#"{"generation":1}"#,
        r#"{"pending":null}"#,
        r#"{"generation":1,"pending":null,"extra":true}"#,
        r#"{"generation":1,"pending":null} trailing"#,
        r#"{"generation":1,"pending":{"kind":"stop","stage":"releasing_old","old":null}}"#,
    ] {
        fs::write(&path, bytes).unwrap();
        assert!(load_at(&path).is_err(), "accepted {bytes:?}");
        assert!(begin_at(&path, &Record::default(), Kind::Start, None, Some(&plan(1))).is_err());
        assert_eq!(fs::read(&path).unwrap(), bytes.as_bytes());
    }
    for (generation, kind, stage, old, new) in [
        (0, Kind::Start, Stage::StartingNew, None, Some(plan(1))),
        (1, Kind::Start, Stage::ReleasingOld, None, Some(plan(1))),
        (1, Kind::Stop, Stage::StartingNew, Some(plan(1)), None),
        (1, Kind::Switch, Stage::OldRestored, Some(plan(1)), None),
        (1, Kind::Start, Stage::StartingNew, None, Some(plan(0))),
    ] {
        let record = Record {
            generation,
            active_boot: None,
            pending: Some(Intent {
                kind,
                stage,
                old,
                new,
            }),
        };
        fs::write(&path, serde_json::to_vec(&record).unwrap()).unwrap();
        assert!(load_at(&path).is_err());
    }
}

#[test]
fn missing_nullable_intent_fields_are_not_treated_as_null() {
    let dir = TempDir::new();
    let path = dir.journal();
    for (kind, field) in [(Kind::Start, "old"), (Kind::Stop, "new")] {
        let record = Record {
            generation: 1,
            active_boot: None,
            pending: Some(Intent {
                kind,
                stage: if kind == Kind::Start {
                    Stage::StartingNew
                } else {
                    Stage::ReleasingOld
                },
                old: (kind == Kind::Stop).then(|| plan(1)),
                new: (kind == Kind::Start).then(|| plan(1)),
            }),
        };
        let mut value = serde_json::to_value(record).unwrap();
        value["pending"].as_object_mut().unwrap().remove(field);
        fs::write(&path, serde_json::to_vec(&value).unwrap()).unwrap();
        assert!(load_at(&path).is_err(), "missing {field} accepted");
    }
}

#[test]
fn oversized_state_and_oversized_new_intent_do_not_publish() {
    let dir = TempDir::new();
    let path = dir.journal();
    fs::write(&path, vec![b' '; MAX_BYTES + 1]).unwrap();
    assert!(load_at(&path).is_err());
    fs::remove_file(&path).unwrap();
    let mut oversized_old = plan(1);
    oversized_old.target.base_path = "x".repeat(32768);
    let mut oversized_new = plan(2);
    oversized_new.target.base_path = "x".repeat(32768);
    let error = begin_at(
        &path,
        &Record::default(),
        Kind::Switch,
        Some(&oversized_old),
        Some(&oversized_new),
    )
    .unwrap_err();
    assert!(error.contains("transition_too_large"));
    assert!(!path.exists());
    assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 0);
}

#[test]
fn same_generation_changed_plan_cannot_finish_current_intent() {
    let dir = TempDir::new();
    let path = dir.journal();
    let pending = start(&path);
    let mut stale = pending.clone();
    stale.pending.as_mut().unwrap().new = Some(plan(2));
    assert_eq!(
        finish_at(&path, &stale).unwrap_err(),
        "transition_stale_record"
    );
    assert_eq!(load_at(&path).unwrap(), pending);
}

#[test]
fn failed_atomic_bootstrap_does_not_publish_or_consume_generation() {
    let dir = TempDir::new();
    let path = dir.journal();
    let idle = Record::default();
    let pending = Record {
        generation: 1,
        active_boot: None,
        pending: Some(Intent {
            kind: Kind::Start,
            stage: Stage::StartingNew,
            old: None,
            new: Some(plan(1)),
        }),
    };
    let error = persist_with(&path, &idle, &pending, |_, _| {
        Err(io::Error::other("injected_bootstrap_failure"))
    })
    .unwrap_err();
    assert!(error.starts_with("transition_commit_ambiguous_reload_required:"));
    assert_eq!(load_at(&path).unwrap(), idle);
    assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 0);
    assert_eq!(start(&path).generation, 1);
}

#[test]
fn atomic_failure_preserves_prior_state_and_cleans_temporary() {
    let dir = TempDir::new();
    let path = dir.journal();
    let pending = start(&path);
    let idle = Record {
        generation: pending.generation,
        active_boot: None,
        pending: None,
    };
    let error = persist_with(&path, &pending, &idle, |_, _| {
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "injected_before_replace",
        ))
    })
    .unwrap_err();
    assert!(error.starts_with("transition_commit_ambiguous_reload_required:"));
    assert_eq!(load_at(&path).unwrap(), pending);
    assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 1);
}

#[test]
fn ambiguous_commit_requires_reload_and_never_replays_stale_expected() {
    let dir = TempDir::new();
    let path = dir.journal();
    let idle = Record::default();
    let pending = Record {
        generation: 1,
        active_boot: None,
        pending: Some(Intent {
            kind: Kind::Start,
            stage: Stage::StartingNew,
            old: None,
            new: Some(plan(1)),
        }),
    };
    let error = persist_with(&path, &idle, &pending, |temporary, destination| {
        atomic_replace(temporary, destination)?;
        Err(io::Error::other("injected_after_replace"))
    })
    .unwrap_err();
    assert!(error.starts_with("transition_commit_ambiguous_reload_required:"));
    assert_eq!(load_at(&path).unwrap(), pending);
    assert_eq!(
        begin_at(&path, &idle, Kind::Start, None, Some(&plan(2))).unwrap_err(),
        "transition_stale_record"
    );
    assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 1);
}

#[test]
fn directory_or_journal_non_regular_state_is_refused() {
    let dir = TempDir::new();
    let path = dir.journal();
    fs::create_dir(&path).unwrap();
    assert!(load_at(&path).is_err());
    assert!(begin_at(&path, &Record::default(), Kind::Start, None, Some(&plan(1))).is_err());
    let file_parent = dir.0.join("file-parent");
    fs::write(&file_parent, b"not a directory").unwrap();
    assert!(
        load_at(&file_parent.join(format!(
            "{FILE_PREFIX}00000000-0000-0000-0000-000000000001.json"
        )))
        .is_err()
    );
}

#[cfg(unix)]
#[test]
fn symlink_journal_and_directory_are_refused_without_following() {
    use std::os::unix::fs::symlink;
    let dir = TempDir::new();
    let target = dir.0.join("target.json");
    fs::write(&target, br#"{"generation":7,"pending":null}"#).unwrap();
    let path = dir.journal();
    symlink(&target, &path).unwrap();
    assert!(load_at(&path).is_err());
    assert!(begin_at(&path, &Record::default(), Kind::Start, None, Some(&plan(1))).is_err());
    assert_eq!(
        fs::read(&target).unwrap(),
        br#"{"generation":7,"pending":null}"#
    );
    let directory_link = dir.0.join("directory-link");
    symlink(&dir.0, &directory_link).unwrap();
    assert!(
        load_at(&directory_link.join(format!(
            "{FILE_PREFIX}00000000-0000-0000-0000-000000000001.json"
        )))
        .is_err()
    );
}

#[test]
fn abandon_clears_an_intent_at_any_stage_but_never_a_stale_one() {
    let directory = TempDir::new();
    let path = directory.journal();
    let idle = load_at(&path).unwrap();
    let releasing = begin_at(&path, &idle, Kind::Stop, Some(&plan(1)), None).unwrap();
    // A normal finish refuses to skip the old owner's release ...
    assert_eq!(
        finish_at(&path, &releasing).unwrap_err(),
        "transition_old_not_restored"
    );
    // ... the explicit abandon of an unregistered target does not.
    let cleared = abandon_at(&path, &releasing).unwrap();
    assert_eq!(cleared.pending, None);
    assert_eq!(cleared.generation, releasing.generation);
    assert_eq!(load_at(&path).unwrap(), cleared);
    // Repeating it is harmless; an outdated record is refused.
    assert_eq!(abandon_at(&path, &releasing).unwrap(), cleared);
    let next = begin_at(&path, &cleared, Kind::Stop, Some(&plan(2)), None).unwrap();
    assert_eq!(
        abandon_at(&path, &releasing).unwrap_err(),
        "transition_stale_record"
    );
    assert_eq!(load_at(&path).unwrap(), next);
}

#[test]
fn a_scope_is_a_lower_case_guid_without_braces() {
    assert_eq!(
        scope("{05312BC5-8849-43BC-83BD-A7FEDA8D165F}").unwrap(),
        "05312bc5-8849-43bc-83bd-a7feda8d165f"
    );
    assert_eq!(
        scope("05312bc5-8849-43bc-83bd-a7feda8d165f").unwrap(),
        "05312bc5-8849-43bc-83bd-a7feda8d165f"
    );
    for bad in [
        "",
        "..",
        "Target",
        "{05312bc5-8849-43bc-83bd-a7feda8d165}",
        "05312bc5_8849_43bc_83bd_a7feda8d165f",
        "../../05312bc5-8849-43bc-83bd-a7feda8d",
    ] {
        assert!(scope(bad).is_err(), "{bad}");
    }
}

#[test]
fn legacy_records_move_to_the_environment_they_name() {
    let scope_of = |plan: &Plan| scope(&plan.target.id).unwrap();
    // A pending start: the record goes to the new plan's environment.
    let dir = TempDir::new();
    let legacy = dir.0.join(LEGACY_FILE_NAME);
    let pending = begin_at(
        &legacy,
        &Record::default(),
        Kind::Start,
        None,
        Some(&plan(7)),
    )
    .unwrap();
    migrate_legacy_in(&dir.0).unwrap();
    assert!(!legacy.exists());
    let moved = dir
        .0
        .join(format!("{FILE_PREFIX}{}.json", scope_of(&plan(7))));
    assert_eq!(load_at(&moved).unwrap(), pending);
    // Running it again changes nothing.
    migrate_legacy_in(&dir.0).unwrap();
    assert_eq!(load_at(&moved).unwrap(), pending);

    // A live takeover: the owner journal and the settled record follow its target.
    let dir = TempDir::new();
    let legacy = dir.0.join(LEGACY_FILE_NAME);
    let started = begin_at(
        &legacy,
        &Record::default(),
        Kind::Start,
        None,
        Some(&plan(9)),
    )
    .unwrap();
    let settled = finish_at(&legacy, &started).unwrap();
    fs::write(
        dir.0.join("m1-active.json"),
        serde_json::to_vec(&plan(9)).unwrap(),
    )
    .unwrap();
    migrate_legacy_in(&dir.0).unwrap();
    let scope = scope_of(&plan(9));
    assert_eq!(
        load_at(&dir.0.join(format!("{FILE_PREFIX}{scope}.json"))).unwrap(),
        settled
    );
    assert!(dir.0.join(format!("m1-active-{scope}.json")).exists());
    assert!(!dir.0.join("m1-active.json").exists());

    // Nothing in flight and no journal: the record belongs to nobody.
    let dir = TempDir::new();
    let legacy = dir.0.join(LEGACY_FILE_NAME);
    let started = begin_at(
        &legacy,
        &Record::default(),
        Kind::Start,
        None,
        Some(&plan(3)),
    )
    .unwrap();
    finish_at(&legacy, &started).unwrap();
    migrate_legacy_in(&dir.0).unwrap();
    assert!(!legacy.exists());
    assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 0);
}
